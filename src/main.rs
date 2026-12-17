//! Zero-quota upstream version planner for a winget-pkgs clone.
//!
//! Stages: `version-cmp` -> `index` -> `sweep` -> `plan` -> `apply`.

mod applyrun;
mod assets;
mod candidate;
mod config;
mod debugcsv;
mod extra_sources;
mod filecheck;
mod fetch;
mod filelist;
mod index;
mod komac;
mod manifest;
mod prcheck;
mod releases;
mod state;
mod tagpick;
mod vanity;
mod version;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use rayon::prelude::*;
use state::{Emission, State};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use version::is_newer;

pub fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Run a command and stop it after `timeout`. A stalled or private repo
/// used to hang `git ls-remote` for ever, because `.output()` has no
/// time limit. On timeout the child tree is killed and it returns fast.
/// Output is read on helper threads so a full pipe cannot block the child.
/// On Windows the child starts in its own process group so the kill can
/// reach git's helper processes (credential helpers, remote helpers).
pub fn run_with_timeout(
    command: &mut std::process::Command,
    timeout: std::time::Duration,
) -> std::io::Result<std::process::Output> {
    use std::io::Read;
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NEW_PROCESS_GROUP = 0x00000200
        command.creation_flags(0x0000_0200);
    }
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = command.spawn()?;
    let mut stdout_pipe = child.stdout.take();
    let stdout_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = &mut stdout_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let mut stderr_pipe = child.stderr.take();
    let stderr_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = &mut stderr_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    kill_child_tree(&child);
                    let _ = child.kill();
                    let _ = child.wait();
                    // Do not join: a surviving grandchild can hold a pipe
                    // open. The detached readers end when it closes.
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("timed out after {}s", timeout.as_secs()),
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(error) => {
                kill_child_tree(&child);
                let _ = child.kill();
                return Err(error);
            }
        }
    };
    let stdout = stdout_thread.join().unwrap_or_default();
    let stderr = stderr_thread.join().unwrap_or_default();
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

/// Kill a child and all processes it started, on Windows. Fails silent:
/// the timeout return path must stay fast.
#[cfg(windows)]
fn kill_child_tree(child: &std::process::Child) {
    let _ = std::process::Command::new("taskkill")
        .args(["/PID", &child.id().to_string(), "/T", "/F"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// Kill a child on other systems. The child itself is killed by the
/// caller; this only covers a process group when set up.
#[cfg(not(windows))]
fn kill_child_tree(_child: &std::process::Child) {}

#[derive(Parser)]
#[command(
    name = "winget-tool",
    version,
    about = "Zero-quota upstream fetcher for winget-pkgs"
)]
struct Cli {
    /// Settings file. Default: winget-tool.toml in the current folder, if present
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Do not look for uncommitted manifests in winget-pkgs (faster; the
    /// default under CI=true, where the clone is always fresh)
    #[arg(long, global = true)]
    no_untracked: bool,
    #[command(subcommand)]
    command: Command,
}

static CONFIG: std::sync::OnceLock<config::Config> = std::sync::OnceLock::new();

/// Loaded settings (built-in defaults before `main` loads the file).
fn settings() -> &'static config::Config {
    CONFIG.get_or_init(config::Config::default)
}

fn root(value: Option<PathBuf>) -> PathBuf {
    value.unwrap_or_else(|| settings().repo_root.clone())
}

fn db_path(value: Option<PathBuf>) -> PathBuf {
    value.unwrap_or_else(|| settings().db.clone())
}

#[derive(Subcommand)]
enum Command {
    /// Compare two versions using WinGet's ordering
    VersionCmp { left: String, right: String },

    /// Diagnose the feed and git sources for one repository
    Probe { repo: String },

    /// Build or refresh the package index
    Index {
        /// winget-pkgs clone. Default: `repo_root` in the config file, else ../winget-pkgs
        #[arg(long)]
        repo_root: Option<PathBuf>,
        /// State database. Default: `db` in the config file, else data/upstream_state.db
        #[arg(long)]
        db: Option<PathBuf>,
        #[arg(long)]
        rebuild: bool,
    },

    /// Sweep upstream versions and emit packages that are behind
    Sweep {
        /// winget-pkgs clone. Default: `repo_root` in the config file, else ../winget-pkgs
        #[arg(long)]
        repo_root: Option<PathBuf>,
        /// State database. Default: `db` in the config file, else data/upstream_state.db
        #[arg(long)]
        db: Option<PathBuf>,
        /// Legacy output folder: writes UpstreamNewer.csv and .jsonl there.
        /// No folder is used when neither --out nor --output is given.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Write one output file only. Use .csv for CSV or .jsonl for JSONL.
        /// With no --output (and no --out), no file is written; counts only.
        /// --output wins over --out when both are given.
        #[arg(long)]
        output: Option<PathBuf>,
        /// Read the VanityUrl flag from this CSV instead of scanning. By
        /// default the flag comes from the database (same winget-pkgs
        /// commit) or a fresh scan (about 5s), never from an old file.
        #[arg(long)]
        vanity_csv: Option<PathBuf>,
        /// Do not compute the VanityUrl flag
        #[arg(long)]
        no_vanity: bool,
        /// Write only rows with VanityUrl=true
        #[arg(long)]
        vanity_only: bool,
        /// Comma-separated package identifiers
        #[arg(long)]
        packages: Option<String>,
        /// Comma-separated owner/repo values
        #[arg(long)]
        repos: Option<String>,
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long, default_value_t = 8)]
        workers: usize,
        #[arg(long, default_value_t = 12.0)]
        ttl_hours: f64,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        tags_only: bool,
        /// Rebuild the index even when the winget-pkgs commit is unchanged
        #[arg(long)]
        rebuild_index: bool,
        /// Check extra sources (GitLab/SourceForge/latest.yml) even inside the time limit
        #[arg(long)]
        force_extra: bool,
    },
    Plan {
        #[arg(long, default_value = "data/UpstreamNewer.csv")]
        csv: PathBuf,
        #[arg(long, default_value = "data")]
        out: PathBuf,
        /// winget-pkgs clone. Default: `repo_root` in the config file, else ../winget-pkgs
        #[arg(long)]
        repo_root: Option<PathBuf>,
        /// Resolve installer URLs from the GitHub API (spends quota)
        #[arg(long)]
        urls: bool,
        #[arg(long)]
        limit: Option<usize>,
        /// Include packages flagged for a vanity URL
        #[arg(long)]
        allow_vanity: bool,
        /// Do not compare new URLs with the current URLs
        #[arg(long)]
        no_current_check: bool,
        /// Environment variable with the GitHub token. Default: `token_env`
        /// in the config file, else GITHUB_TOKEN
        #[arg(long)]
        token_env: Option<String>,
        /// Allow releases GitHub marks as prerelease
        #[arg(long)]
        allow_prerelease: bool,
        /// Do not search winget-pkgs for an existing PR with this version
        #[arg(long)]
        no_pr_check: bool,
        /// State database, for saved plan results. Default: `db` in the config file
        #[arg(long)]
        db: Option<PathBuf>,
        /// Check at most N candidates over the network; the rest wait for the next run
        #[arg(long)]
        max_checks: Option<usize>,
        /// Skip releases younger than this (overrides plan.min_release_age_hours)
        #[arg(long)]
        min_release_age_hours: Option<f64>,
        /// Ignore saved plan results and check every candidate again
        #[arg(long)]
        force: bool,
    },

    /// Find duplicate installer URLs with different hashes across versions
    Vanity {
        /// winget-pkgs clone. Default: `repo_root` in the config file, else ../winget-pkgs
        #[arg(long)]
        repo_root: Option<PathBuf>,
        /// With --removal-plan: download each shared file and keep only rows
        /// where the live file matches the newest version. Held rows go to
        /// <plan>.held.csv with the reason.
        #[arg(long)]
        verify_live: bool,
        /// With --verify-live: check at most N rows (the rest are held)
        #[arg(long)]
        live_limit: Option<usize>,
        /// Legacy CSV file path. No file is written when neither --out nor
        /// --output is given. --output wins over --out when both are given.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Write the duplicate-URL CSV to this file only.
        #[arg(long)]
        output: Option<PathBuf>,
        /// State database. Default: `db` in the config file, else data/upstream_state.db
        #[arg(long)]
        db: Option<PathBuf>,
        /// Write only the removal plan (plus the --output CSV if given)
        #[arg(long)]
        removal_plan: Option<PathBuf>,
        /// Write the same URL in more than one package
        #[arg(long)]
        cross_package: Option<PathBuf>,
        /// Write one-version packages with a risky URL
        #[arg(long)]
        unversioned: Option<PathBuf>,
        /// Check GitHub for an existing removal PR per folder
        #[arg(long)]
        pr_check: Option<PathBuf>,
        /// Limit the PR check to the first N removal rows
        #[arg(long)]
        pr_check_limit: Option<usize>,
        /// Read removal rows from this CSV instead of scanning
        #[arg(long)]
        pr_check_csv: Option<PathBuf>,
        /// Scan again even when the winget-pkgs commit is unchanged
        #[arg(long)]
        force_scan: bool,
        /// Reuse saved GitHub search results from the database
        #[arg(long)]
        pr_cache: bool,
        /// Ignore saved GitHub search results and fetch again
        #[arg(long)]
        pr_force: bool,
        /// Refresh saved PR results older than this many hours
        #[arg(long)]
        pr_max_age_hours: Option<f64>,
    },
    /// Run komac for each checked plan item (dry run unless --yes)
    Apply {
        #[arg(long, default_value = "data/komac_plan.json")]
        plan: PathBuf,
        /// Really submit pull requests
        #[arg(long)]
        yes: bool,
        /// State database for the run log. Default: `db` in the config file
        #[arg(long)]
        db: Option<PathBuf>,
        /// Try every item again, even ones already submitted
        #[arg(long)]
        fresh: bool,
        /// Print the saved run log and exit
        #[arg(long)]
        log: bool,
        /// Fetch the current state of every submitted PR (merged, closed,
        /// waiting on you, validation failed) and exit
        #[arg(long)]
        status: bool,
        /// Run only the items whose last result was `failed`
        #[arg(long)]
        only_failed: bool,
        /// Run komac for at most N items
        #[arg(long)]
        limit: Option<usize>,
        /// Write this run's results to a CSV (package, version, status, detail)
        #[arg(long)]
        report: Option<PathBuf>,
    },

    /// One CSV row per WinGet package with every stage's result (no network;
    /// run `sweep` first). Rows are never dropped; `Stage`/`Reason` explain.
    DebugCsv {
        #[arg(long)]
        repo_root: Option<PathBuf>,
        #[arg(long)]
        db: Option<PathBuf>,
        #[arg(long, default_value = "data/debug_all_packages.csv")]
        output: PathBuf,
        /// Folder with komac_plan.json / komac_skipped.csv to merge, if present
        #[arg(long, default_value = "data")]
        plan_dir: PathBuf,
    },

    /// Check database, repo path and cache stamps before a long run
    Health {
        /// winget-pkgs clone. Default: `repo_root` in the config file, else ../winget-pkgs
        #[arg(long)]
        repo_root: Option<PathBuf>,
        /// State database. Default: `db` in the config file, else data/upstream_state.db
        #[arg(long)]
        db: Option<PathBuf>,
    },

    /// Re-check a removal plan against the current tree and GitHub
    RecheckPlan {
        #[arg(long)]
        plan: PathBuf,
        /// winget-pkgs clone. Default: `repo_root` in the config file, else ../winget-pkgs
        #[arg(long)]
        repo_root: Option<PathBuf>,
        /// State database. Default: `db` in the config file, else data/upstream_state.db
        #[arg(long)]
        db: Option<PathBuf>,
        #[arg(long)]
        output: Option<PathBuf>,
        /// Reuse saved GitHub search results from the database
        #[arg(long)]
        pr_cache: bool,
        /// Ignore saved GitHub search results and fetch again
        #[arg(long)]
        pr_force: bool,
        /// Refresh saved PR results older than this many hours
        #[arg(long)]
        pr_max_age_hours: Option<f64>,
    },

    /// Dry-run removal script: local commands only, nothing runs
    RemovalScript {
        #[arg(long)]
        plan: PathBuf,
        #[arg(long, default_value = "data/removal_commands.txt")]
        output: PathBuf,
        /// winget-pkgs clone. Default: `repo_root` in the config file, else ../winget-pkgs
        #[arg(long)]
        repo_root: Option<PathBuf>,
    },
}

// One output file for sweep/vanity. None means: write no file, counts only.
// Legacy --out: sweep writes two files in that folder; vanity writes that file.
// --output wins: the file extension picks CSV or JSONL for sweep.
#[derive(Debug, Clone, PartialEq)]
enum FileOutput {
    None,
    LegacyDir(PathBuf),
    Single(PathBuf),
}

fn is_jsonl(path: &Path) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("jsonl"))
        .unwrap_or(false)
}

fn sweep_file_output(out: &Option<PathBuf>, output: &Option<PathBuf>) -> FileOutput {
    if let Some(path) = output {
        return FileOutput::Single(path.clone());
    }
    match out {
        Some(path) => FileOutput::LegacyDir(path.clone()),
        None => FileOutput::None,
    }
}

fn vanity_file_output(out: &Option<PathBuf>, output: &Option<PathBuf>) -> Option<PathBuf> {
    output.clone().or_else(|| out.clone())
}

fn ensure_parent(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    Ok(())
}

/// Write via a temp file in the same folder, then rename. A stop during
/// the write cannot leave a half-written file at the real path.
fn write_via_temp<F>(path: &PathBuf, write: F) -> Result<()>
where
    F: FnOnce(&PathBuf) -> Result<()>,
{
    ensure_parent(path)?;
    let tmp_path = {
        let mut text = path.as_os_str().to_os_string();
        text.push(".tmp");
        PathBuf::from(text)
    };
    write(&tmp_path)?;
    std::fs::rename(&tmp_path, path)?;
    Ok(())
}

/// Proof note next to an output file: `<path>.prov.json` with commit,
/// time, counts and tool version. Failures are silent; the file is extra.
fn write_proof_note(path: &Path, extra: serde_json::Value) {
    let mut data = serde_json::json!({
        "tool": concat!("winget-tool/", env!("CARGO_PKG_VERSION")),
        "generated_at": now_iso(),
        "output": path.display().to_string(),
    });
    if let serde_json::Value::Object(map) = extra {
        if let serde_json::Value::Object(target) = &mut data {
            target.extend(map);
        }
    }
    let note_path = {
        let mut text = path.as_os_str().to_os_string();
        text.push(".prov.json");
        PathBuf::from(text)
    };
    if let Ok(body) = serde_json::to_string_pretty(&data) {
        let _ = write_via_temp(&note_path, |tmp| {
            std::fs::write(tmp, body)?;
            Ok(())
        });
    }
}

fn write_removal_csv(path: &Path, rows: &[vanity::RemovalRow]) -> Result<()> {
    let mut writer = csv::Writer::from_path(path)?;
    writer.write_record([
        "PackageIdentifier",
        "Version",
        "Folder",
        "NewestVersion",
        "InstallerUrls",
        "Reason",
    ])?;
    for row in rows {
        writer.write_record([
            row.package_id.as_str(),
            row.version.as_str(),
            row.folder.as_str(),
            row.newest_version.as_str(),
            row.urls.join(";").as_str(),
            row.reason.as_str(),
        ])?;
    }
    writer.flush()?;
    Ok(())
}

fn read_removal_rows(path: &PathBuf) -> Result<Vec<vanity::RemovalRow>> {
    let text = std::fs::read_to_string(path)?;
    let mut reader = csv::Reader::from_reader(text.as_bytes());
    let mut rows = Vec::new();
    for record in reader.records() {
        let record = record?;
        let get = |i: usize| record.get(i).unwrap_or("").trim().to_string();
        rows.push(vanity::RemovalRow {
            package_id: get(0),
            version: get(1),
            folder: get(2),
            newest_version: get(3),
            urls: get(4)
                .split(';')
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .collect(),
            reason: get(5),
        });
    }
    Ok(rows)
}

fn write_pr_check(path: &PathBuf, rows: &[prcheck::PrCheckRow]) -> Result<()> {
    write_via_temp(path, |tmp| {
        let mut writer = csv::Writer::from_path(tmp)?;
        writer.write_record([
            "PackageIdentifier",
            "Version",
            "Folder",
            "Status",
            "PrNumbers",
            "PrUrls",
            "Error",
            "CacheAgeHours",
        ])?;
        for row in rows {
            let age = row
                .cache_age_hours
                .map(|value| format!("{value:.1}"))
                .unwrap_or_default();
            writer.write_record([
                row.package_id.as_str(),
                row.version.as_str(),
                row.folder.as_str(),
                row.status.as_str(),
                row.pr_numbers
                    .iter()
                    .map(|value| value.to_string())
                    .collect::<Vec<_>>()
                    .join(";")
                    .as_str(),
                row.pr_urls.join(";").as_str(),
                row.error.as_str(),
                age.as_str(),
            ])?;
        }
        writer.flush()?;
        Ok(())
    })
}

/// Cache stamp format is "<schema>:<commit>". Bump the schema when index or
/// vanity meaning changes; old stamps then miss and rebuild once.
const CACHE_SCHEMA: &str = "2";

/// Current HEAD commit of the winget-pkgs clone, if git works there.
/// Returns None for a non-git copy; callers then always rescan.
fn repo_commit(repo_root: &PathBuf) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

fn cache_hit(state: &State, key: &str, commit: &Option<String>) -> bool {
    match (commit, state.get_meta(key).ok().flatten()) {
        (Some(commit), Some(stored)) => stored == format!("{CACHE_SCHEMA}:{commit}"),
        _ => false,
    }
}

fn stamp_cache(state: &State, key: &str, commit: &Option<String>) {
    if let Some(commit) = commit {
        let _ = state.set_meta(key, &format!("{CACHE_SCHEMA}:{commit}"));
    }
}

/// One warning per command, printed only when a cache was reused.
fn warn_cache_reuse() {
    eprintln!("warning: using a cache keyed by commit only; it cannot see uncommitted edits under manifests/. Use --force-scan / --rebuild / --rebuild-index to rescan. New files not in git are found on a rescan.");
}

/// Real counts from the last vanity scan, stored as one JSON value so a
/// skipped run prints the true different-hash count, not the package count.
fn save_vanity_counts(state: &State, stats: &vanity::VanityStats) {
    let value = serde_json::json!({
        "files": stats.files,
        "entries": stats.entries,
        "groups": stats.groups,
        "different_hash": stats.different_hash,
        "packages": stats.packages,
        "old_versions": stats.old_versions,
    });
    let _ = state.set_meta("vanity_scan_counts", &value.to_string());
}

fn stored_vanity_counts(state: &State) -> Option<serde_json::Value> {
    let text = state.get_meta("vanity_scan_counts").ok().flatten()?;
    serde_json::from_str(&text).ok()
}

fn load_index(
    state: &State,
    repo_root: &Path,
    rebuild: bool,
    commit: &Option<String>,
) -> Result<(Vec<index::PackageRef>, bool)> {
    if !rebuild {
        let cached = state.cached_index()?;
        // Older caches have no `latestyml` sources; rebuild once so the new
        // rule applies without a manual --rebuild-index.
        let has_latest_yml = cached
            .iter()
            .any(|package| package.extra_source.starts_with("latestyml:"));
        // One-time migration so newer extra-source rules (SourceHut,
        // self-hosted GitLab) apply to caches built before them.
        let sourcehut_migrated = state
            .get_meta("index_sources_v2")
            .ok()
            .flatten()
            .is_some();
        if !cached.is_empty()
            && cache_hit(state, "index_commit", commit)
            && has_latest_yml
            && sourcehut_migrated
        {
            eprintln!(
                "index: {} packages from cache (commit unchanged)",
                cached.len()
            );
            return Ok((cached, true));
        }
        if !cached.is_empty() && cache_hit(state, "index_commit", commit) {
            eprintln!("index: cache has no latest.yml sources; rebuilding once");
        }
        if !cached.is_empty() {
            eprintln!("index: cache not reused; rebuilding");
        }
    }
    let packages = index::scan(&repo_root.join("manifests"))?;
    let (removed_packages, removed_repos) = state.save_index(&packages)?;
    if removed_packages + removed_repos > 0 {
        eprintln!(
            "index: removed {removed_packages} package(s) no longer in winget-pkgs and {removed_repos} unused cached repo(s)"
        );
    }
    stamp_cache(state, "index_commit", commit);
    let _ = state.set_meta("index_sources_v2", "1");
    Ok((packages, false))
}

/// Newest manifest version and installer entries for each candidate,
/// keyed by lower-case package identifier.
fn current_manifests_for(
    candidates: &[komac::Candidate],
    repo_root: &Path,
) -> HashMap<String, komac::CurrentManifest> {
    let wanted: std::collections::HashSet<String> = candidates
        .iter()
        .map(|candidate| candidate.package_id.to_ascii_lowercase())
        .collect();
    let mut newest: HashMap<String, (String, PathBuf)> = HashMap::new();
    for (package_id, version, path) in vanity::list_files(&repo_root.join("manifests")) {
        let lower = package_id.to_ascii_lowercase();
        if !wanted.contains(&lower) {
            continue;
        }
        let keep = match newest.get(&lower) {
            Some((current, _)) => {
                version::compare_versions(&version, current) == std::cmp::Ordering::Greater
            }
            None => true,
        };
        if keep {
            newest.insert(lower, (version, path));
        }
    }
    newest
        .into_iter()
        .map(|(lower, (version, path))| {
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            (lower, (version, assets::parse_current(&text)))
        })
        .collect()
}

fn split_list(value: &Option<String>) -> Vec<String> {
    value
        .as_deref()
        .unwrap_or("")
        .split(',')
        .map(|item| item.trim().to_ascii_lowercase())
        .filter(|item| !item.is_empty())
        .collect()
}

fn write_sweep_csv(path: &PathBuf, rows: &[fetch::SweepRow]) -> Result<()> {
    write_via_temp(path, |tmp| {
        let mut writer = csv::Writer::from_path(tmp)?;
        writer.write_record([
            "PackageIdentifier",
            "GitHubRepo",
            "WinGetVersion",
            "UpstreamVersion",
            "UpstreamTag",
            "DetectionSource",
            "CheckedAt",
            "VanityUrl",
        ])?;
        for row in rows {
            writer.write_record([
                row.package_id.as_str(),
                row.repo.as_str(),
                row.winget_version.as_str(),
                row.upstream_version.as_str(),
                row.upstream_tag.as_str(),
                row.detection.as_str(),
                row.checked_at.as_str(),
                if row.vanity_url { "true" } else { "false" },
            ])?;
        }
        writer.flush()?;
        Ok(())
    })
}

fn write_sweep_jsonl(path: &PathBuf, rows: &[fetch::SweepRow]) -> Result<()> {
    write_via_temp(path, |tmp| {
        let mut body = String::new();
        for row in rows {
            body.push_str(
                &serde_json::json!({
                    "PackageIdentifier": row.package_id,
                    "GitHubRepo": row.repo,
                    "WinGetVersion": row.winget_version,
                    "UpstreamVersion": row.upstream_version,
                    "UpstreamTag": row.upstream_tag,
                    "DetectionSource": row.detection,
                    "CheckedAt": row.checked_at,
                    "VanityUrl": row.vanity_url,
                })
                .to_string(),
            );
            body.push('\n');
        }
        std::fs::write(tmp, body)?;
        Ok(())
    })
}

fn explain_behind(source: &str) -> &'static str {
    match source {
        "atom" => "GitHub release feed is newer",
        "atom-cached" => "GitHub release feed unchanged, still newer",
        "tags" => "Git tags are newer",
        "extra-source" => "Extra source (GitLab/Codeberg/Gitea/Forgejo/Bitbucket/SourceForge/latest.yml) is newer",
        "swept" => "Checked this run; upstream is newer",
        "cached" => "From cache; upstream is newer",
        _ => "upstream is newer",
    }
}

fn cmd_health(repo_root: PathBuf, db: PathBuf) -> Result<()> {
    println!("health check");
    let manifests = repo_root.join("manifests");
    println!(
        "  repo root               : {} ({})",
        repo_root.display(),
        if manifests.is_dir() { "manifests folder found" } else { "manifests folder NOT found" }
    );
    println!("  repo commit             : {}", repo_commit(&repo_root).as_deref().unwrap_or("none (not a git copy)"));
    println!("  database                : {} ({})", db.display(), if db.exists() { "exists" } else { "missing (a run will create it)" });
    let lock_path = state::lock_path_for(&db);
    println!("  database lock           : {} ({})", lock_path.display(), if lock_path.exists() { "present: another run may be active" } else { "not present" });
    match State::open(&db) {
        Ok(state) => {
            println!("  index packages cached   : {}", state.cached_index().map(|v| v.len()).unwrap_or(0));
            println!("  vanity packages cached  : {}", state.vanity_packages().map(|v| v.len()).unwrap_or(0));
            println!("  per-file cache rows     : {}", state.file_cache_count());
            for key in ["index_commit", "vanity_commit", "vanity_built_at", "index_built_at"] {
                match state.get_meta(key) {
                    Ok(Some(value)) => println!("  stamp {key:<18}: {value}"),
                    _ => println!("  stamp {key:<18}: not set"),
                }
            }
            match stored_vanity_counts(&state) {
                Some(counts) => println!(
                    "  last vanity scan        : files {} entries {} different-hash {}",
                    counts.get("files").and_then(|v| v.as_u64()).unwrap_or(0),
                    counts.get("entries").and_then(|v| v.as_u64()).unwrap_or(0),
                    counts.get("different_hash").and_then(|v| v.as_u64()).unwrap_or(0)
                ),
                None => println!("  last vanity scan        : not stored"),
            }
        }
        Err(error) => {
            println!("  database open           : FAILED ({error})");
        }
    }
    Ok(())
}

struct RecheckRow {
    package_id: String,
    version: String,
    folder: String,
    plan_newest: String,
    now_newest: String,
    folder_exists: bool,
    status: String,
    pr_numbers: Vec<u64>,
    pr_urls: Vec<String>,
    error: String,
    cache_age_hours: Option<f64>,
    verdict: String,
}

fn cmd_recheck_plan(
    plan: PathBuf,
    repo_root: PathBuf,
    db: PathBuf,
    output: Option<PathBuf>,
    pr_cache: bool,
    pr_force: bool,
    pr_max_age_hours: Option<f64>,
) -> Result<()> {
    let rows = read_removal_rows(&plan)?;
    let state = State::open(&db)?;
    let commit = repo_commit(&repo_root);
    let mut newest: HashMap<String, String> = HashMap::new();
    for (package_id, version, _path) in vanity::list_files(&repo_root.join("manifests")) {
        let lower = package_id.to_ascii_lowercase();
        let keep = match newest.get(&lower) {
            Some(current) => version::compare_versions(&version, current) == std::cmp::Ordering::Greater,
            None => true,
        };
        if keep {
            newest.insert(lower, version);
        }
    }
    let mut plan_newest: HashMap<(String, String), String> = HashMap::new();
    for row in &rows {
        plan_newest.insert(
            (row.package_id.to_ascii_lowercase(), row.version.clone()),
            row.newest_version.clone(),
        );
    }
    let token = settings().token();
    let checked = prcheck::check_rows_cached(
        &rows,
        &settings().target_repo,
        token.as_deref(),
        None,
        Some(&state),
        pr_cache,
        pr_force,
        pr_max_age_hours,
    );
    let mut out: Vec<RecheckRow> = Vec::new();
    for row in checked {
        let lower = row.package_id.to_ascii_lowercase();
        let now_newest = newest.get(&lower).cloned().unwrap_or_default();
        let planned = plan_newest
            .get(&(lower.clone(), row.version.clone()))
            .cloned()
            .unwrap_or_default();
        let folder_exists = repo_root.join(&row.folder).exists();
        let verdict = if !folder_exists {
            "folder-gone"
        } else if now_newest != planned {
            "newest-changed"
        } else if row.status == "open" {
            "duplicate-pr-open"
        } else if row.status == "merged" {
            "duplicate-pr-merged"
        } else if row.status == "error" {
            "pr-check-error"
        } else {
            "ready"
        }
        .to_string();
        out.push(RecheckRow {
            package_id: row.package_id,
            version: row.version,
            folder: row.folder,
            plan_newest: planned,
            now_newest,
            folder_exists,
            status: row.status,
            pr_numbers: row.pr_numbers,
            pr_urls: row.pr_urls,
            error: row.error,
            cache_age_hours: row.cache_age_hours,
            verdict,
        });
    }
    let ready = out.iter().filter(|r| r.verdict == "ready").count();
    println!();
    println!("Recheck plan {}", plan.display());
    println!("  rows                    : {}", out.len());
    println!("  ready                   : {ready}");
    for row in out.iter().filter(|r| r.verdict != "ready").take(20) {
        println!(
            "  not ready: {} {} [{}] plan newest {} now newest {} status {}",
            row.package_id, row.version, row.verdict, row.plan_newest, row.now_newest, row.status
        );
    }
    if let Some(path) = &output {
        write_via_temp(path, |tmp| {
            let mut writer = csv::Writer::from_path(tmp)?;
            writer.write_record([
                "PackageIdentifier", "Version", "Folder", "PlanNewestVersion",
                "CurrentNewestVersion", "FolderExists", "PrStatus", "Verdict",
                "PrNumbers", "PrUrls", "Error", "CacheAgeHours",
            ])?;
            for row in &out {
                let age = row.cache_age_hours.map(|v| format!("{v:.1}")).unwrap_or_default();
                writer.write_record([
                    row.package_id.as_str(),
                    row.version.as_str(),
                    row.folder.as_str(),
                    row.plan_newest.as_str(),
                    row.now_newest.as_str(),
                    if row.folder_exists { "true" } else { "false" },
                    row.status.as_str(),
                    row.verdict.as_str(),
                    row.pr_numbers.iter().map(|v| v.to_string()).collect::<Vec<_>>().join(";").as_str(),
                    row.pr_urls.join(";").as_str(),
                    row.error.as_str(),
                    age.as_str(),
                ])?;
            }
            writer.flush()?;
            Ok(())
        })?;
        write_proof_note(
            path,
            serde_json::json!({"commit": commit, "rows": out.len(), "ready": ready}),
        );
        println!("  written                 : {}", path.display());
    } else {
        println!("  written                 : none (counts only)");
    }
    Ok(())
}

fn slugify(value: &str) -> String {
    let slug: String = value
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
        .filter(|c| *c != '-')
        .collect();
    slug.replace('-', "")
}

fn cmd_removal_script(plan: PathBuf, output: PathBuf, repo_root: PathBuf) -> Result<()> {
    let rows = read_removal_rows(&plan)?;
    let mut body = String::new();
    body.push_str("# Dry run only. Nothing has run. Review every line before you use it.\n");
    body.push_str(&format!("# Plan: {}\n", plan.display()));
    body.push_str(&format!("# Repo root: {}\n", repo_root.display()));
    body.push_str("# Rule: keep the newest version. Never remove the newest or only version.\n");
    body.push_str("# One PR per folder. Check for an existing removal PR before you push.\n\n");
    let root = repo_root.display().to_string();
    for row in &rows {
        let branch = format!("remove-{}-{}", slugify(&row.package_id), slugify(&row.version));
        body.push_str(&format!("# {} version {} (keep newest {})\n", row.package_id, row.version, row.newest_version));
        body.push_str(&format!("git -C \"{root}\" checkout -b {branch}\n"));
        body.push_str(&format!("git -C \"{root}\" rm -r \"{}\"\n", row.folder));
        body.push_str(&format!("git -C \"{root}\" commit -m \"Remove version: {} version {}\"\n\n", row.package_id, row.version));
    }
    write_via_temp(&output, |tmp| {
        std::fs::write(tmp, &body)?;
        Ok(())
    })?;
    write_proof_note(
        &output,
        serde_json::json!({"commit": repo_commit(&repo_root), "folders": rows.len(), "dry_run": true}),
    );
    println!("removal script (dry run, nothing executed): {} folders -> {}", rows.len(), output.display());
    println!("  review the file, then run the lines by hand. No PR was opened.");
    Ok(())
}

/// Everything `sweep` needs, as given on the command line.
struct SweepArgs {
    repo_root: PathBuf,
    db: PathBuf,
    file_output: FileOutput,
    vanity_csv: Option<PathBuf>,
    no_vanity: bool,
    vanity_only: bool,
    packages: Option<String>,
    repos: Option<String>,
    limit: Option<usize>,
    workers: usize,
    ttl_hours: f64,
    force: bool,
    tags_only: bool,
    rebuild_index: bool,
    force_extra: bool,
}

fn cmd_sweep(args: SweepArgs) -> Result<()> {
    let SweepArgs {
        repo_root,
        db,
        file_output,
        vanity_csv,
        no_vanity,
        vanity_only,
        packages,
        repos,
        limit,
        workers,
        ttl_hours,
        force,
        tags_only,
        rebuild_index,
        force_extra,
    } = args;
    let started = std::time::Instant::now();
    let state = State::open(&db)?;
    let commit = repo_commit(&repo_root);
    let (all, mut cache_reused) = load_index(&state, &repo_root, rebuild_index, &commit)?;
    let index_seconds = started.elapsed().as_secs_f64();

    let package_filter = split_list(&packages);
    let repo_filter = split_list(&repos);

    let selected: Vec<index::PackageRef> = all
        .iter()
        .filter(|package| {
            (package_filter.is_empty()
                || package_filter.contains(&package.package_id.to_ascii_lowercase()))
                && (repo_filter.is_empty() || repo_filter.contains(&package.github_repo))
        })
        .cloned()
        .collect();

    let grouped = index::group_by_repo(&selected);
    let cached = state.repo_state()?;
    let now = now_epoch();

    let mut due: Vec<(String, Option<String>)> = Vec::new();
    // Extra sources that had nothing are asked again weekly, not every run.
    const EMPTY_SOURCE_RECHECK_SECONDS: f64 = 7.0 * 24.0 * 3600.0;
    // Gone or empty repositories are checked again weekly, not every run.
    const PERMANENT_RECHECK_SECONDS: f64 = 7.0 * 24.0 * 3600.0;
    let mut known_gone = 0usize;
    for repo in grouped.keys() {
        let entry = cached.get(repo);
        if let Some(value) = entry {
            if fetch::is_permanent(&value.source)
                && now - value.checked_epoch < PERMANENT_RECHECK_SECONDS
                && !force
            {
                known_gone += 1;
                continue;
            }
        }
        // Recently released repos every TTL, quiet ones less often, each
        // with a fixed offset so rechecks spread over runs.
        let fresh = entry
            .map(|value| {
                now - value.checked_epoch
                    < fetch::recheck_seconds(repo, value.latest_epoch, ttl_hours, now)
            })
            .unwrap_or(false);
        let has_upstream = entry.and_then(|value| value.upstream.as_ref()).is_some();
        // Rows saved before tag lists were kept have no list. Fetch them
        // once without the ETag, else the feed answers 304 with no body.
        let has_tags = entry.map(|value| !value.versions.is_empty()).unwrap_or(false);
        if fresh && has_upstream && has_tags && !force {
            continue;
        }
        // Without a tag list or a release date on record, fetch the full
        // feed once (a 304 answer has no body to read them from).
        let has_date = entry.map(|value| value.latest_epoch.is_some()).unwrap_or(false);
        let feed_repo = entry
            .map(|value| value.source.starts_with("atom"))
            .unwrap_or(false);
        let etag = if has_tags && (has_date || !feed_repo) {
            entry.and_then(|value| value.etag.clone())
        } else {
            None
        };
        due.push((repo.clone(), etag));
    }
    due.sort();
    if let Some(limit) = limit {
        due.truncate(limit);
    }
    let due_set: std::collections::HashSet<&str> =
        due.iter().map(|(repo, _)| repo.as_str()).collect();

    eprintln!(
        "sweep: {} repositories ({} skipped inside {:.1}h TTL, {known_gone} known gone or empty, rechecked weekly)",
        due.len(),
        grouped.len() - due.len() - known_gone,
        ttl_hours
    );

    let (outcomes, stats) = fetch::sweep_chunked(
        &due,
        &cached,
        &fetch::SweepInput {
            workers,
            prefer_atom: !tags_only,
        },
        |chunk| {
            for outcome in chunk {
                if let Err(error) = state.record(outcome) {
                    eprintln!("warning: could not save {}: {error}", outcome.repo);
                }
            }
        },
    );

    // Tag lists per repository: this run's fetch when it returned tags,
    // else the stored list, else the single stored upstream value (rows
    // saved before tag lists were kept).
    let mut repo_tags: HashMap<String, Vec<String>> = HashMap::new();
    for (repo, entry) in &cached {
        let tags = if !entry.versions.is_empty() {
            entry.versions.clone()
        } else {
            entry.upstream.iter().cloned().collect()
        };
        repo_tags.insert(repo.clone(), tags);
    }
    for outcome in &outcomes {
        if !outcome.versions.is_empty() {
            repo_tags.insert(outcome.repo.clone(), outcome.versions.clone());
        } else if let Some(upstream) = &outcome.upstream {
            repo_tags
                .entry(outcome.repo.clone())
                .or_insert_with(|| vec![upstream.clone()]);
        }
    }

    let mut vanity_packages = std::collections::HashSet::new();
    if !no_vanity {
        // Fast path: database vanity set from the same commit. No scan, no CSV read.
        let stored: std::collections::HashSet<String> = state
            .vanity_packages()
            .unwrap_or_default()
            .into_iter()
            .collect();
        if !stored.is_empty() && cache_hit(&state, "vanity_commit", &commit) {
            eprintln!(
                "sweep: {} vanity-url packages from database cache (commit unchanged)",
                stored.len()
            );
            cache_reused = true;
            vanity_packages = stored.clone();
        } else if let Some(path) = &vanity_csv {
            // Asked for explicitly; it is not checked against the commit.
            eprintln!(
                "sweep: VanityUrl from {} as asked (not checked against the winget-pkgs commit)",
                path.display()
            );
            match vanity::load_package_set(path) {
                Ok(set) => vanity_packages = set,
                Err(error) => {
                    eprintln!("warning: vanity URL read failed: {error}; VanityUrl=false")
                }
            }
        } else {
            let started = std::time::Instant::now();
            match vanity::scan_package_set(&repo_root.join("manifests")) {
                Ok(set) => {
                    eprintln!(
                        "sweep: {} vanity-url packages from a fresh scan in {:.2}s",
                        set.len(),
                        started.elapsed().as_secs_f64()
                    );
                    vanity_packages = set;
                }
                Err(error) => {
                    eprintln!("warning: vanity URL scan failed: {error}; VanityUrl=false");
                }
            }
        }
        if let Err(error) =
            state.save_vanity_packages(&vanity_packages.iter().cloned().collect::<Vec<_>>())
        {
            eprintln!("warning: could not save vanity packages: {error}");
        }
    }

    if cache_reused {
        warn_cache_reuse();
    }

    let mut rows: Vec<crate::fetch::SweepRow> = Vec::new();
    let mut rejected_by_filter = 0usize;
    let mut skip_listed = 0usize;
    for (repo, packages) in &grouped {
        let Some(tags) = repo_tags.get(repo).filter(|tags| !tags.is_empty()) else {
            continue;
        };
        // Packages that share a repository but sit on different majors
        // (one per major line) each stay on their own line.
        let majors: std::collections::HashSet<String> = packages
            .iter()
            .filter_map(|package| tagpick::major_of(&package.winget_version))
            .collect();
        let siblings_differ = majors.len() > 1;
        for package in packages {
            let raw_best = version::max_version(tags.iter().map(String::as_str));
            let picked = tagpick::pick(
                tags,
                &package.package_id,
                &package.winget_version,
                siblings_differ,
            );
            let Some(picked) = picked else {
                if raw_best.is_some_and(|best| is_newer(&best, &package.winget_version)) {
                    rejected_by_filter += 1;
                }
                continue;
            };
            if settings().skip_reason(&package.package_id).is_some() {
                skip_listed += 1;
                continue;
            }
            rows.push(crate::fetch::SweepRow {
                package_id: package.package_id.clone(),
                repo: repo.clone(),
                winget_version: package.winget_version.clone(),
                // Padded to WinGet's style when that is safe (`1.2.3` ->
                // `1.2.3.0`); a style that does not fit is caught in plan.
                upstream_version: tagpick::fit_style(&picked.version, &package.winget_version)
                    .unwrap_or(picked.version),
                upstream_tag: picked.tag,
                detection: if due_set.contains(repo.as_str()) {
                    "swept".to_string()
                } else {
                    "cached".to_string()
                },
                checked_at: now_iso(),
                vanity_url: vanity_packages.contains(&package.package_id.to_ascii_lowercase()),
            });
        }
    }
    // Extra sources: GitLab, Codeberg/Gitea/Forgejo, Bitbucket, and
    // SourceForge packages that have no GitHub repo. Results are cached
    // in the database under the ttl_hours limit. Probes run in parallel
    // because each one waits on a network round trip.
    {
        let mut extra_rows = Vec::new();
        let extra_ttl = ttl_hours * 3600.0;
        let extra_packages: Vec<&index::PackageRef> = selected
            .iter()
            .filter(|package| {
                package.github_repo.is_empty() && !package.extra_source.is_empty()
            })
            .collect();
        let count = extra_packages.len();
        let mut cache_keys: Vec<String> = Vec::with_capacity(count);
        let mut fresh_flags: Vec<bool> = Vec::with_capacity(count);
        let mut cached_upstreams: Vec<Option<String>> = Vec::with_capacity(count);
        for package in &extra_packages {
            let cache_key = format!(
                "extra:{}:{}",
                package.package_id.to_ascii_lowercase(),
                package.extra_source
            );
            cache_keys.push(cache_key.clone());
            let cached_at: Option<f64> = state
                .get_meta(&format!("{cache_key}:at"))
                .ok()
                .flatten()
                .and_then(|value| value.parse().ok());
            // A source that had nothing last time (most latest.yml probes)
            // is asked again weekly; one that answered, every TTL.
            let had_answer = state
                .get_meta(&cache_key)
                .ok()
                .flatten()
                .map(|value| !value.is_empty())
                .unwrap_or(false);
            let ttl = if had_answer { extra_ttl } else { EMPTY_SOURCE_RECHECK_SECONDS };
            let fresh = cached_at
                .map(|time| now - time < ttl)
                .unwrap_or(false)
                && !force_extra
                && !force;
            fresh_flags.push(fresh);
            if fresh {
                let upstream = state
                    .get_meta(&cache_key)
                    .ok()
                    .flatten()
                    .filter(|value| !value.is_empty());
                cached_upstreams.push(upstream);
            } else {
                cached_upstreams.push(None);
            }
        }
        let due_indices: Vec<usize> = (0..count)
            .filter(|&index| !fresh_flags[index])
            .collect();
        eprintln!(
            "sweep: extra sources: {} to probe, {} from cache (sources with no answer are asked weekly)",
            due_indices.len(),
            count - due_indices.len()
        );
        let mut probed: Vec<Option<String>> = vec![None; count];
        if !due_indices.is_empty() {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(workers.max(32))
                .build()
                .expect("thread pool");
            let results: Vec<(usize, Option<String>)> = pool.install(|| {
                due_indices
                    .par_iter()
                    .map(|&index| {
                        let package = extra_packages[index];
                        // Saved whether newer or not, so the next run knows
                        // the source answers; the tag filter decides "newer".
                        let found = extra_sources::found_for(&package.extra_source);
                        (index, found)
                    })
                    .collect()
            });
            for (index, found) in results {
                probed[index] = found;
            }
            // Write cache after all probes finish, one package at a time.
            for &index in &due_indices {
                let cache_key = &cache_keys[index];
                let found = &probed[index];
                let _ = state.set_meta(cache_key, found.as_deref().unwrap_or(""));
                let _ = state.set_meta(&format!("{cache_key}:at"), &format!("{now}"));
            }
        }
        for (index, package) in extra_packages.iter().enumerate() {
            let upstream = if fresh_flags[index] {
                cached_upstreams[index].clone()
            } else {
                probed[index].clone()
            };
            if let Some(upstream) = upstream {
                let judged = tagpick::judge(
                    &upstream,
                    &package.package_id,
                    &package.winget_version,
                    false,
                );
                if settings().skip_reason(&package.package_id).is_some() {
                    skip_listed += 1;
                } else if let Ok(clean) = judged {
                    let (repo, _url) =
                        package.extra_source.split_once(':').unwrap_or(("", ""));
                    extra_rows.push(crate::fetch::SweepRow {
                        package_id: package.package_id.clone(),
                        repo: repo.to_string(),
                        winget_version: package.winget_version.clone(),
                        upstream_version: tagpick::fit_style(&clean, &package.winget_version)
                            .unwrap_or(clean),
                        upstream_tag: upstream,
                        detection: "extra-source".to_string(),
                        checked_at: now_iso(),
                        vanity_url: vanity_packages
                            .contains(&package.package_id.to_ascii_lowercase()),
                    });
                }
            }
        }
        rows.extend(extra_rows);
    }

    rows.sort_by(|left, right| {
        (&left.repo, &left.package_id).cmp(&(&right.repo, &right.package_id))
    });
    if vanity_only {
        rows.retain(|row| row.vanity_url);
    }

    // File output happens only with --output or legacy --out.
    // Database work above and below always runs.
    let mut written: Vec<PathBuf> = Vec::new();
    match &file_output {
        FileOutput::None => {}
        FileOutput::LegacyDir(folder) => {
            std::fs::create_dir_all(folder)?;
            let csv_path = folder.join("UpstreamNewer.csv");
            let jsonl_path = folder.join("UpstreamNewer.jsonl");
            write_sweep_csv(&csv_path, &rows)?;
            written.push(csv_path);
            write_sweep_jsonl(&jsonl_path, &rows)?;
            written.push(jsonl_path);
        }
        FileOutput::Single(path) => {
            ensure_parent(path)?;
            if is_jsonl(path) {
                write_sweep_jsonl(path, &rows)?;
            } else {
                write_sweep_csv(path, &rows)?;
            }
            written.push(path.clone());
        }
    }

    let emissions: Vec<Emission> = rows
        .iter()
        .map(|row| Emission {
            package_id: row.package_id.clone(),
            repo: row.repo.clone(),
            winget_version: row.winget_version.clone(),
            upstream_version: row.upstream_version.clone(),
        })
        .collect();
    let new_rows = state.record_emissions(&emissions)?;

    println!();
    println!("Zero-quota upstream sweep (rust)");
    println!("  packages in index         : {}", all.len());
    println!("  packages selected         : {}", selected.len());
    println!("  repositories selected     : {}", grouped.len());
    println!(
        "  fetched this run          : {}",
        stats.atom + stats.atom_cached + stats.tags
    );
    println!("    atom                    : {}", stats.atom);
    println!("    atom (304, unchanged)   : {}", stats.atom_cached);
    println!("    git ls-remote tags      : {}", stats.tags);
    // Lasting states (repository gone, no releases or tags) are reported
    // apart from failures that may pass, such as network errors.
    let mut failed_repos: Vec<(String, String)> = Vec::new();
    let mut gone = 0usize;
    let mut empty = 0usize;
    let mut failed_no_cache = 0usize;
    for outcome in &outcomes {
        let Some(error) = &outcome.error else { continue };
        match outcome.source.as_str() {
            "missing" => gone += 1,
            "empty" => empty += 1,
            _ => {
                failed_repos.push((outcome.repo.clone(), error.clone()));
                let has_old = cached
                    .get(&outcome.repo)
                    .and_then(|entry| entry.upstream.as_ref())
                    .is_some();
                if !has_old {
                    failed_no_cache += 1;
                }
            }
        }
    }
    println!("  repository gone (deleted/renamed): {gone} (checked again weekly)");
    println!("  no releases or tags       : {empty} (checked again weekly)");
    if !failed_repos.is_empty() {
        println!("  failed (kept old value if any) : {}", failed_repos.len());
        for (repo, error) in failed_repos.iter().take(10) {
            println!("    failed: {repo}: {error}");
        }
    }
    println!("    unresolved              : {}", stats.unresolved);
    println!(
        "  packages behind upstream  : {}",
        rows.len()
    );
    println!("  skipped by tag filter     : {rejected_by_filter} (prerelease, other component, other major line, other numbering)");
    println!("  on the skip list          : {skip_listed}");
    for row in rows.iter().take(3) {
        println!(
            "    {}: {} -> {} [{}] ({})",
            row.package_id,
            row.winget_version,
            row.upstream_version,
            row.detection,
            explain_behind(&row.detection)
        );
    }
    println!(
        "  with vanity URL         : {}",
        rows.iter().filter(|row| row.vanity_url).count()
    );
    println!("  new since previous run    : {new_rows}");
    println!("  API quota consumed        : 0");
    println!("  index                     : {index_seconds:.2}s");
    println!(
        "  fetch                     : {:.2}s",
        stats.elapsed_ms as f64 / 1000.0
    );
    println!(
        "  elapsed                   : {:.2}s",
        started.elapsed().as_secs_f64()
    );
    println!(
        "  written                   : {}",
        if written.is_empty() {
            "none (counts only)".to_string()
        } else {
            written
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        }
    );
    for path in &written {
        write_proof_note(
            path,
            serde_json::json!({
                "commit": commit,
                "rows": rows.len(),
                "behind": rows.len(),
                "vanity": rows.iter().filter(|r| r.vanity_url).count(),
                "failed": stats.failed,
                "failed_no_cache": failed_no_cache,
                "gone": gone,
                "empty": empty,
            }),
        );
    }
    for row in rows.iter().take(10) {
        // Rows were explained above; do not repeat all explain text here.
        let _ = row;
    }
    // A few failures are normal (one slow host); many mean an outage, and
    // then the run must fail visibly instead of planning from stale data.
    let outage_limit = 20usize.max(due.len() / 20);
    if failed_no_cache > outage_limit {
        anyhow::bail!("{failed_no_cache} repositories failed with no cached upstream value (limit {outage_limit}): likely a network or GitHub outage");
    }
    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let loaded = config::Config::load(cli.config.as_deref())?;
    let _ = CONFIG.set(loaded);
    filelist::set_skip_untracked(cli.no_untracked);
    match cli.command {
        Command::VersionCmp { left, right } => {
            let ordering = version::compare_versions(&left, &right);
            println!("{:?}", ordering);
            Ok(())
        }
        Command::Probe { repo } => {
            // Full URL or host/owner/repo: Codeberg/Gitea/Forgejo check,
            // or Bitbucket tag check on bitbucket.org.
            let probe_url = if repo.contains("://") {
                Some(repo.clone())
            } else if repo.contains('/') && repo.split('/').count() >= 3 {
                Some(format!("https://{repo}"))
            } else {
                None
            };
            if let Some(url) = probe_url {
                println!(
                    "latest.yml/latest.json={:?} urls={:?}",
                    extra_sources::latest_yml(&url),
                    extra_sources::version_file_urls(&url)
                );
                if let Some((workspace, slug)) = extra_sources::bitbucket_repo(&url) {
                    let api = extra_sources::bitbucket_latest_from_api(&workspace, &slug);
                    println!("bitbucket: workspace={workspace} slug={slug}");
                    println!("bitbucket: refs/tags (best)={api:?}");
                    println!("bitbucket: latest (API, else git tags)={:?}", extra_sources::bitbucket_latest(&url));
                    return Ok(());
                }
                if extra_sources::sourcehut_project(&url).is_some() {
                    println!(
                        "sourcehut: repo={:?}",
                        extra_sources::sourcehut_project(&url)
                    );
                    println!(
                        "sourcehut: latest (git tags)={:?}",
                        extra_sources::sourcehut_latest(&url)
                    );
                    return Ok(());
                }
                match extra_sources::forge_repo(&url) {
                    Some((host, owner, name)) => {
                        let latest = extra_sources::forge_latest_release(&host, &owner, &name);
                        println!("forge: host={host} repo={owner}/{name}");
                        println!("forge: releases/latest={latest:?}");
                        println!("forge: latest (release, else tags)={:?}", extra_sources::forge_latest(&url));
                    }
                    None => println!("forge: not a Codeberg/Gitea/Forgejo repo URL: {url}"),
                }
                return Ok(());
            }
            let (status, versions, etag) = fetch::probe_atom(&repo);
            println!(
                "atom: status={status:?} entries={} etag={etag:?}",
                versions.len()
            );
            println!(
                "atom: max={:?}",
                version::max_version(versions.iter().map(String::as_str))
            );
            let (tags, error) = fetch::fetch_tags(&repo);
            println!("git : tags={} error={error:?}", tags.len());
            println!(
                "git : max={:?}",
                version::max_version(tags.iter().map(String::as_str))
            );
            Ok(())
        }
        Command::Index {
            repo_root,
            db,
            rebuild,
        } => {
            let (repo_root, db) = (root(repo_root), db_path(db));
            let state = State::open(&db)?;
            let started = std::time::Instant::now();
            let commit = repo_commit(&repo_root);
            let (packages, reused) = load_index(&state, &repo_root, rebuild, &commit)?;
            if reused {
                warn_cache_reuse();
            }
            let with_repo = packages
                .iter()
                .filter(|package| !package.github_repo.is_empty())
                .count();
            println!(
                "index: {} packages ({} with a GitHub repo) in {:.2}s",
                packages.len(),
                with_repo,
                started.elapsed().as_secs_f64()
            );
            Ok(())
        }
        Command::Sweep {
            repo_root,
            db,
            out,
            output,
            vanity_csv,
            no_vanity,
            vanity_only,
            packages,
            repos,
            limit,
            workers,
            ttl_hours,
            force,
            tags_only,
            rebuild_index,
            force_extra,
        } => cmd_sweep(SweepArgs {
            repo_root: root(repo_root),
            db: db_path(db),
            file_output: sweep_file_output(&out, &output),
            vanity_csv,
            no_vanity,
            vanity_only,
            packages,
            repos,
            limit,
            workers,
            ttl_hours,
            force,
            tags_only,
            rebuild_index,
            force_extra,
        }),
        Command::Plan {
            csv,
            out,
            repo_root,
            urls,
            limit,
            allow_vanity,
            no_current_check,
            token_env,
            allow_prerelease,
            no_pr_check,
            db,
            max_checks,
            min_release_age_hours,
            force,
        } => {
            let repo_root = root(repo_root);
            let config = settings();
            let token_env = token_env.unwrap_or_else(|| config.token_env.clone());
            let candidates = komac::read_candidates(&csv)?;
            let token = std::env::var(&token_env)
                .ok()
                .filter(|value| !value.trim().is_empty());
            if urls && token.is_none() {
                eprintln!(
                    "warning: {token_env} is not set; GitHub API calls will be unauthenticated"
                );
            }
            if !urls {
                eprintln!(
                    "warning: without --urls the commands have no installer URLs; komac update needs --urls, so apply will skip them"
                );
            }
            // Saved results only matter when URLs are resolved.
            let cache = if urls { Some(State::open(&db_path(db))?) } else { None };
            let current = match &cache {
                // The index already knows each package's newest manifest.
                Some(state) => {
                    let wanted: std::collections::HashSet<String> = candidates
                        .iter()
                        .map(|candidate| candidate.package_id.to_ascii_lowercase())
                        .collect();
                    let from_index: HashMap<String, komac::CurrentManifest> = state
                        .cached_index()?
                        .into_iter()
                        .filter(|package| wanted.contains(&package.package_id.to_ascii_lowercase()))
                        .filter_map(|package| {
                            let text = std::fs::read_to_string(&package.manifest_path).ok()?;
                            Some((
                                package.package_id.to_ascii_lowercase(),
                                (package.winget_version, assets::parse_current(&text)),
                            ))
                        })
                        .collect();
                    if from_index.is_empty() {
                        current_manifests_for(&candidates, &repo_root)
                    } else {
                        from_index
                    }
                }
                None => HashMap::new(),
            };
            // Non-GitHub sources come from the index (`gitlab:<url>` etc.).
            let extra_sources: HashMap<String, String> = match &cache {
                Some(state) => state
                    .cached_index()?
                    .into_iter()
                    .filter(|package| !package.extra_source.is_empty())
                    .map(|package| (package.package_id.to_ascii_lowercase(), package.extra_source))
                    .collect(),
                None => HashMap::new(),
            };
            // All open PRs once per run, for local duplicate checks.
            let open_prs = match (&token, urls && config.plan.pr_check && !no_pr_check) {
                (Some(token), true) => {
                    let started = std::time::Instant::now();
                    match prcheck::open_prs(&config.target_repo, token) {
                        Ok(list) => {
                            eprintln!(
                                "plan: {} open PRs in {} fetched in {:.1}s",
                                list.len(),
                                config.target_repo,
                                started.elapsed().as_secs_f64()
                            );
                            Some(list)
                        }
                        Err(error) => {
                            eprintln!("warning: open PR list failed ({error}); searching per package");
                            None
                        }
                    }
                }
                _ => None,
            };
            let mut plan_settings = config.plan.clone();
            plan_settings.allow_prerelease |= allow_prerelease;
            plan_settings.pr_check &= !no_pr_check;
            if let Some(hours) = min_release_age_hours {
                plan_settings.min_release_age_hours = hours;
            }
            let (items, skipped, new_items) = komac::build_plan_with_options(
                &candidates,
                token.as_deref(),
                komac::PlanOptions {
                    resolve_urls: urls,
                    limit,
                    allow_vanity,
                    check_current_urls: !no_current_check,
                    current,
                    settings: plan_settings,
                    target_repo: config.target_repo.clone(),
                    max_checks,
                    force,
                    extra_sources,
                    my_login: config.my_login(),
                    fixed_releases: HashMap::new(),
                    open_prs,
                    pacer: Default::default(),
                },
                cache.as_ref(),
            );
            let (json_path, text_path) = komac::write_plan(&items, &out)?;
            let skipped_path = komac::write_skipped(&skipped, &out)?;
            let new_path = komac::write_new(&new_items, &out)?;
            println!(
                "plan: {} candidates -> {} planned, {} skipped",
                candidates.len(),
                items.len(),
                skipped.len()
            );
            println!("      plan    : {}", json_path.display());
            println!("      commands: {}", text_path.display());
            println!("      skipped : {} (reason per package)", skipped_path.display());
            println!(
                "      new     : {} ({} new since the last run)",
                new_path.display(),
                new_items.len()
            );
            Ok(())
        }
        Command::Vanity {
            repo_root,
            verify_live,
            live_limit,
            out,
            output,
            db,
            removal_plan,
            cross_package,
            unversioned,
            pr_check,
            pr_check_limit,
            pr_check_csv,
            force_scan,
            pr_cache,
            pr_force,
            pr_max_age_hours,
        } => {
            let (repo_root, db) = (root(repo_root), db_path(db));
            let started = std::time::Instant::now();
            if let (Some(path), Some(csv_path)) = (&pr_check, &pr_check_csv) {
                let rows = read_removal_rows(csv_path)?;
                let token = settings().token();
                let prdb = State::open(&db)?;
                let checked = prcheck::check_rows_cached(
                    &rows,
                    &settings().target_repo,
                    token.as_deref(),
                    pr_check_limit,
                    Some(&prdb),
                    pr_cache,
                    pr_force,
                    pr_max_age_hours,
                );
                write_pr_check(path, &checked)?;
                write_proof_note(path, serde_json::json!({"rows": checked.len()}));
                let open = checked.iter().filter(|row| row.status == "open").count();
                let merged = checked.iter().filter(|row| row.status == "merged").count();
                let none = checked.iter().filter(|row| row.status == "none").count();
                let errors = checked.iter().filter(|row| row.status == "error").count();
                println!(
                    "  PR check rows          : {} (open {} merged {} none {} error {}) ({})",
                    checked.len(),
                    open,
                    merged,
                    none,
                    errors,
                    path.display()
                );
                return Ok(());
            }
            let output_path = vanity_file_output(&out, &output);
            // Fast path: same commit and clean tree, and no extra file needs a
            // fresh read. Reuse counts from the database set. A CSV write from
            // cache is not possible (rows are not stored), so --output forces a scan.
            let needs_entries = removal_plan.is_some()
                || cross_package.is_some()
                || unversioned.is_some()
                || pr_check.is_some();
            let state = State::open(&db)?;
            let cached_packages: Vec<String> = state.vanity_packages().unwrap_or_default();
            let commit = repo_commit(&repo_root);
            let can_skip = !force_scan
                && output_path.is_none()
                && !needs_entries
                && !cached_packages.is_empty()
                && cache_hit(&state, "vanity_commit", &commit);
            if can_skip {
                eprintln!(
                    "vanity: {} packages from database cache (commit unchanged, scan skipped)",
                    cached_packages.len()
                );
                warn_cache_reuse();
                println!();
                println!("Duplicate URL scan");
                match stored_vanity_counts(&state) {
                    Some(counts) => {
                        println!(
                            "  files scanned           : {} (stored from last scan)",
                            counts.get("files").and_then(|v| v.as_u64()).unwrap_or(0)
                        );
                        println!(
                            "  installer entries       : {} (stored from last scan)",
                            counts.get("entries").and_then(|v| v.as_u64()).unwrap_or(0)
                        );
                        println!(
                            "  package+URL groups      : {} (stored from last scan)",
                            counts.get("groups").and_then(|v| v.as_u64()).unwrap_or(0)
                        );
                        println!(
                            "  different-hash cases    : {} (stored from last scan)",
                            counts
                                .get("different_hash")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0)
                        );
                        println!(
                            "  packages affected       : {} (stored from last scan)",
                            counts.get("packages").and_then(|v| v.as_u64()).unwrap_or(0)
                        );
                        println!(
                            "  distinct old versions   : {} (stored from last scan)",
                            counts
                                .get("old_versions")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0)
                        );
                    }
                    None => {
                        // Old cache with no stored counts: print only the package count.
                        println!("  files scanned           : 0 (cache)");
                        println!("  installer entries       : 0 (cache)");
                        println!("  package+URL groups      : 0 (cache)");
                        println!(
                            "  packages affected       : {} (from database cache)",
                            cached_packages.len()
                        );
                        println!("  different-hash cases    : not stored (run --force-scan to restore counts)");
                        println!("  distinct old versions   : not stored (run --force-scan to restore counts)");
                    }
                }
                println!(
                    "  elapsed                 : {:.2}s",
                    started.elapsed().as_secs_f64()
                );
                println!("  written                 : none (counts only)");
                return Ok(());
            }
            let stats = vanity::scan_with_state(&repo_root.join("manifests"), Some(&state))?;
            // Database work always runs. The CSV file is written only
            // when --output or legacy --out is given.
            {
                let values: Vec<String> = stats
                    .rows
                    .iter()
                    .map(|row| row.package_id.to_ascii_lowercase())
                    .collect::<std::collections::HashSet<_>>()
                    .into_iter()
                    .collect();
                state.save_vanity_packages(&values)?;
                save_vanity_counts(&state, &stats);
                stamp_cache(&state, "vanity_commit", &commit);
            }
            if let Some(path) = &output_path {
                vanity::write_scan_csv(&stats.rows, path)?;
                write_proof_note(
                    path,
                    serde_json::json!({
                        "commit": commit,
                        "different_hash": stats.different_hash,
                        "packages": stats.packages,
                        "old_versions": stats.old_versions,
                        "unreadable": stats.unreadable.len(),
                    }),
                );
            }
            if removal_plan.is_some()
                || cross_package.is_some()
                || unversioned.is_some()
                || pr_check.is_some()
            {
                let entries = vanity::read_full_entries(&repo_root);
                if let Some(path) = &removal_plan {
                    ensure_parent(path)?;
                    let mut rows = vanity::removal_plan(entries.clone());
                    if verify_live {
                        let (safe, held) = vanity::verify_live(rows, &entries, live_limit);
                        let held_path = path.with_extension("held.csv");
                        write_removal_csv(&held_path, &held)?;
                        println!(
                            "  live check: {} safe to remove, {} held ({})",
                            safe.len(),
                            held.len(),
                            held_path.display()
                        );
                        rows = safe;
                    }
                    write_removal_csv(path, &rows)?;
                    println!(
                        "  removal plan folders   : {} ({})",
                        rows.len(),
                        path.display()
                    );
                }
                if let Some(path) = &cross_package {
                    ensure_parent(path)?;
                    let rows = vanity::cross_package_rows(&entries);
                    let mut writer = csv::Writer::from_path(path)?;
                    writer.write_record(["InstallerUrl", "PackageCount", "PackageIdentifiers"])?;
                    for row in &rows {
                        writer.write_record([
                            row.url.as_str(),
                            row.count.to_string().as_str(),
                            row.packages.join(";").as_str(),
                        ])?;
                    }
                    writer.flush()?;
                    println!(
                        "  cross-package URLs     : {} ({})",
                        rows.len(),
                        path.display()
                    );
                }
                if let Some(path) = &unversioned {
                    ensure_parent(path)?;
                    let rows = vanity::unversioned_packages(&entries);
                    let mut writer = csv::Writer::from_path(path)?;
                    writer.write_record([
                        "PackageIdentifier",
                        "Version",
                        "InstallerUrls",
                        "Reason",
                    ])?;
                    for (package_id, version, urls) in &rows {
                        writer.write_record([
                            package_id.as_str(),
                            version.as_str(),
                            urls.join(";").as_str(),
                            "URL has latest/current/stable/newest or no digit",
                        ])?;
                    }
                    writer.flush()?;
                    println!(
                        "  unversioned packages   : {} ({})",
                        rows.len(),
                        path.display()
                    );
                }
                if let Some(path) = &pr_check {
                    let plan_rows = vanity::removal_plan(entries.clone());
                    let token = settings().token();
                    let rows = prcheck::check_rows_cached(
                        &plan_rows,
                        &settings().target_repo,
                        token.as_deref(),
                        pr_check_limit,
                        Some(&state),
                        pr_cache,
                        pr_force,
                        pr_max_age_hours,
                    );
                    write_pr_check(path, &rows)?;
                    write_proof_note(path, serde_json::json!({"rows": rows.len()}));
                    let open = rows.iter().filter(|row| row.status == "open").count();
                    let merged = rows.iter().filter(|row| row.status == "merged").count();
                    let none = rows.iter().filter(|row| row.status == "none").count();
                    let errors = rows.iter().filter(|row| row.status == "error").count();
                    println!(
                        "  PR check rows          : {} (open {} merged {} none {} error {}) ({})",
                        rows.len(),
                        open,
                        merged,
                        none,
                        errors,
                        path.display()
                    );
                }
            }
            println!();
            println!("Duplicate URL scan");
            println!("  files scanned           : {}", stats.files);
            println!("  installer entries       : {}", stats.entries);
            println!("  package+URL groups      : {}", stats.groups);
            println!("  different-hash cases    : {}", stats.different_hash);
            println!("  packages affected       : {}", stats.packages);
            println!("  distinct old versions   : {}", stats.old_versions);
            println!("  unreadable files        : {}", stats.unreadable.len());
            for (path, reason) in stats.unreadable.iter().take(10) {
                eprintln!("  unreadable: {path} ({reason})");
            }
            if stats.unreadable.len() > 10 {
                eprintln!("  unreadable: {} more not shown", stats.unreadable.len() - 10);
            }
            println!(
                "  elapsed                 : {:.2}s",
                started.elapsed().as_secs_f64()
            );
            println!(
                "  written                 : {}",
                match &output_path {
                    Some(path) => path.display().to_string(),
                    None => "none (counts only)".to_string(),
                }
            );
            Ok(())
        }
        Command::DebugCsv { repo_root, db, output, plan_dir } => {
            let (repo_root, db) = (root(repo_root), db_path(db));
            let state = State::open(&db)?;
            let commit = repo_commit(&repo_root);
            let (packages, _reused) = load_index(&state, &repo_root, false, &commit)?;
            let (rows, stages) = debugcsv::write(&state, &packages, &plan_dir, &output)?;
            println!("debug-csv: {rows} packages -> {}", output.display());
            for (stage, count) in stages {
                println!("  {stage:<13} {count}");
            }
            Ok(())
        }
        Command::Health { repo_root, db } => cmd_health(root(repo_root), db_path(db)),
        Command::RecheckPlan { plan, repo_root, db, output, pr_cache, pr_force, pr_max_age_hours } => {
            cmd_recheck_plan(plan, root(repo_root), db_path(db), output, pr_cache, pr_force, pr_max_age_hours)
        }
        Command::RemovalScript { plan, output, repo_root } => {
            cmd_removal_script(plan, output, root(repo_root))
        }
        Command::Apply { plan, yes, db, fresh, log, status, only_failed, limit, report } => {
            let state = State::open(&db_path(db))?;
            if status {
                return applyrun::refresh_status(&state, settings().token().as_deref());
            }
            if log {
                let rows = state.apply_results()?;
                println!("apply log: {} item(s)", rows.len());
                for [package_id, version, status, detail, pr_url, at] in rows {
                    println!("  {at}  {status:<9} {package_id} {version} {pr_url} {detail}");
                }
                return Ok(());
            }
            let body = std::fs::read_to_string(&plan)
                .with_context(|| format!("reading {}", plan.display()))?;
            let items: Vec<komac::PlanItem> = serde_json::from_str(&body)?;
            let config = settings();
            let token = config.token();
            if !yes {
                eprintln!("apply: dry run (komac --dry-run); pass --yes to submit");
            }
            let label = plan.display().to_string();
            let summary = applyrun::apply(
                &items,
                &state,
                &applyrun::ApplyOptions {
                    dry_run: !yes,
                    pause_seconds: config.apply.pause_seconds,
                    fresh,
                    only_failed,
                    limit,
                    retries: config.apply.retries,
                    retry_wait_seconds: config.apply.retry_wait_seconds,
                    token: token.as_deref(),
                    settings: &config.plan,
                    target_repo: &config.target_repo,
                    plan_label: &label,
                },
            )?;
            if let Some(path) = &report {
                applyrun::write_report(&summary, path)?;
            }
            println!(
                "apply: {} submitted, {} dry-run, {} failed, {} skipped, {} already submitted (run log: apply --log)",
                summary.submitted, summary.dry_run, summary.failed, summary.skipped, summary.already_done
            );
            Ok(())
        }
    }
}

#[cfg(test)]
mod pipeline_tests;

#[cfg(test)]
mod timeout_tests {
    use super::run_with_timeout;
    use std::time::{Duration, Instant};

    #[test]
    fn run_with_timeout_kills_a_stalled_child() {
        let mut command = std::process::Command::new("git");
        // A URL that cannot answer: git waits for it. The timeout must
        // stop it fast, not hang the sweep.
        command.args([
            "-c", "credential.interactive=false",
            "ls-remote", "--tags", "--refs",
            "https://192.0.2.1/never/answers.git",
        ]);
        let started = Instant::now();
        let result = run_with_timeout(&mut command, Duration::from_secs(2));
        assert!(result.is_err(), "stalled ls-remote must time out");
        assert!(started.elapsed() < Duration::from_secs(10), "took {:?}", started.elapsed());
    }

    #[test]
    fn run_with_timeout_returns_fast_output() {
        let mut command = std::process::Command::new("git");
        command.arg("--version");
        let output = run_with_timeout(&mut command, Duration::from_secs(5))
            .expect("git --version must finish fast");
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("git version"));
    }
}

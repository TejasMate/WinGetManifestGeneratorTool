//! Zero-quota upstream version planner for a winget-pkgs clone.
//!
//! Stages: `version-cmp` -> `index` -> `sweep` -> `plan` -> `apply`.

mod alltags;
mod applyrun;
mod assets;
mod candidate;
mod commands;
mod config;
mod coverage;
mod deadurl;
mod debugcsv;
mod engine;
mod extra_sources;
mod fetch;
mod filecheck;
mod filelist;
mod http;
mod index;
mod manifest;
mod patterns;
mod planner;
mod prcheck;
mod releases;
mod repoinfo;
mod ruleimport;
mod rules;
mod shape;
mod state;
mod tagpick;
mod updatecheck;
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
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Own process group, so a timeout can kill the whole tree.
        command.process_group(0);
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

/// Kill the child's whole process group (it leads its own group, see
/// `run_with_timeout`). The caller still kills the child itself.
#[cfg(unix)]
fn kill_child_tree(child: &std::process::Child) {
    let _ = std::process::Command::new("kill")
        .args(["-KILL", "--", &format!("-{}", child.id())])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

#[cfg(not(any(windows, unix)))]
fn kill_child_tree(_child: &std::process::Child) {}

const TOP_LEVEL_GROUPED_COMMANDS: &str = "\
Package & Manifest Commands:
  new             Create a new package from scratch
  update          Add a version to a pre-existing package
  remove          Remove a version from the upstream repository
  submit          Submit local manifest files to the upstream repository
  show            Output the manifests for a given package and version
  list            Lists all versions for a given package [alias: list-versions]
  analyze         Analyzes a file and outputs information about it [alias: analyse]
  sync            Merges upstream changes into your fork [aliases: sync-fork, merge-upstream]
  cleanup         Delete merged or closed PR branches from your fork [alias: clean]
  token           Manage the stored GitHub access token
  complete        Outputs an autocompletion script for the given shell [alias: autocomplete]

Automated Update Pipeline:
  index           Build or refresh the local winget-pkgs package index
  sweep           Sweep upstream versions and emit packages that are behind
  plan            Check sweep results and write update commands (never submits)
  apply           Generate manifests and submit PRs for checked plan items (dry run unless --yes)
  dead-urls       Track dead installer URLs and optionally remove dead versions (--apply)
  coverage        Classify packages by who updates them from merged PR history

Diagnostics, Rules & Maintenance:
  doctor          Preflight before a batch run: git, clone, database, token, fork
  health          Check database, repo path and cache stamps before a long run
  stats           Counts and timings of recent sweep and plan runs
  probe           Diagnose the feed and git sources for one repository
  config          Inspect the settings in effect (config show)
  rules-check     Test source rules and report found versions and URL reachability
  vanity          Find duplicate installer URLs with different hashes across versions
  help            Print this message or the help of the given subcommand(s)

Maintainer commands (hidden here; `pkgscout help <name>` shows each):
  version-cmp, import-rules, tags, debug-csv, recheck-plan, removal-script";

#[derive(Parser)]
#[command(
    name = "pkgscout",
    version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("PKGSCOUT_GIT_HASH"), ")"),
    about = "Zero-quota upstream fetcher and manifest engine for winget-pkgs",
    before_help = TOP_LEVEL_GROUPED_COMMANDS,
    help_template = "{about-with-newline}\n{usage-heading} {usage}\n\n{before-help}\n\nOptions:\n{options}{after-help}"
)]
pub(crate) struct Cli {
    /// Settings file. Default: pkgscout.toml in the current folder, if present
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Do not look for uncommitted manifests in winget-pkgs (faster; the
    /// default under CI=true, where the clone is always fresh)
    #[arg(long, global = true)]
    no_untracked: bool,
    /// Upstream GitHub repository to read manifests from and open PRs against
    #[arg(
        long,
        global = true,
        env = "PKGSCOUT_REPOSITORY",
        value_name = "OWNER/NAME"
    )]
    repository: Option<engine::github::Repository>,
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
enum ConfigAction {
    /// Print the settings in effect: the file read, the target repository,
    /// whether a token is set (never the token), and every value
    Show,
    /// Write a starter settings file (every key commented), refusing to
    /// replace one that exists unless --force is given
    Init {
        /// Where to write it
        #[arg(long, default_value = config::DEFAULT_FILE)]
        path: PathBuf,
        /// Replace the file if it exists
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum Command {
    /// Compare two versions using WinGet's ordering
    #[command(hide = true)]
    VersionCmp { left: String, right: String },

    /// Inspect the settings in effect
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },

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

    /// Check sweep results and write update commands (never submits)
    Plan(commands::plan::PlanArgs),

    /// Find duplicate installer URLs with different hashes across versions
    Vanity(commands::vanity::VanityArgs),
    /// Generate manifests and submit PRs for checked plan items (dry run unless --yes)
    Apply(commands::apply::ApplyArgs),

    /// Convert package definitions (TypeScript `defineShard({...})` or
    /// JSON files) into source rules for packages on ordinary websites
    #[command(hide = true)]
    ImportRules {
        /// Folders of definitions (searched recursively). For a package
        /// found in several, the later folder wins.
        #[arg(required = true)]
        dirs: Vec<PathBuf>,
        /// Optional label stored in each rule's `from` field
        #[arg(long)]
        label: Option<String>,
        /// Output file. Default: <rules_dir>/imported.toml
        #[arg(long)]
        out: Option<PathBuf>,
    },

    /// Who keeps each package updated (automated accounts, people, or
    /// nobody), from the target repository's merged PRs; the plan checks
    /// packages nobody updates first
    Coverage {
        #[arg(long)]
        db: Option<PathBuf>,
        /// Only report from the stored PRs; fetch nothing
        #[arg(long)]
        offline: bool,
        #[arg(long, default_value = "data/coverage.csv")]
        out: PathBuf,
    },

    /// Ask every source rule once and report which work: version found,
    /// installer URLs reachable, and how it compares with WinGet
    RulesCheck {
        /// Only rules whose id matches (comma-separated, `*` wildcards)
        #[arg(long)]
        only: Option<String>,
        /// Also send a HEAD request to every installer URL
        #[arg(long)]
        files: bool,
        /// State database (for the WinGet versions)
        #[arg(long)]
        db: Option<PathBuf>,
        #[arg(long, default_value = "data/rules_check.csv")]
        out: PathBuf,
    },

    /// Check installer URLs of all winget-pkgs manifests over time; list
    /// versions whose files have failed for a month (never submits)
    DeadUrls(commands::deadurls::DeadUrlArgs),

    /// Fetch every tag of every GitHub repository (git ls-remote, no API
    /// quota) for learning tag patterns. Oldest first, within a time budget,
    /// so a full pull is spread over several runs.
    #[command(hide = true)]
    Tags {
        #[arg(long)]
        db: Option<PathBuf>,
        /// Refresh a repository's tags after this many days
        #[arg(long, default_value_t = 7.0)]
        max_age_days: f64,
        /// Stop starting new fetches after this many minutes
        #[arg(long, default_value_t = 10.0)]
        budget_minutes: f64,
        /// Repositories fetched at the same time
        #[arg(long, default_value_t = 16)]
        parallel: usize,
    },

    /// Counts and timings of the last runs, oldest first
    Stats {
        #[arg(long)]
        db: Option<PathBuf>,
        /// How many runs to show
        #[arg(long, default_value_t = 8)]
        last: usize,
        /// Emit structured JSON to stdout
        #[arg(long)]
        json: bool,
    },

    /// One CSV row per WinGet package with every stage's result (no network;
    /// run `sweep` first). Rows are never dropped; `Stage`/`Reason` explain.
    #[command(hide = true)]
    DebugCsv {
        #[arg(long)]
        repo_root: Option<PathBuf>,
        #[arg(long)]
        db: Option<PathBuf>,
        #[arg(long, default_value = "data/debug_all_packages.csv")]
        output: PathBuf,
        /// Folder with plan.json / skipped.csv to merge, if present
        #[arg(long, default_value = "data")]
        plan_dir: PathBuf,
        /// Also write a searchable HTML page of the same rows
        #[arg(long)]
        html: Option<PathBuf>,
    },

    /// Preflight before a batch run: git, the winget-pkgs clone, the
    /// database, the GitHub token and its scopes, and the fork
    Doctor {
        /// winget-pkgs clone. Default: `repo_root` in the config file, else ../winget-pkgs
        #[arg(long)]
        repo_root: Option<PathBuf>,
        /// State database. Default: `db` in the config file, else data/upstream_state.db
        #[arg(long)]
        db: Option<PathBuf>,
        /// Emit structured JSON to stdout
        #[arg(long)]
        json: bool,
    },

    /// Check database, repo path and cache stamps before a long run
    Health {
        /// winget-pkgs clone. Default: `repo_root` in the config file, else ../winget-pkgs
        #[arg(long)]
        repo_root: Option<PathBuf>,
        /// State database. Default: `db` in the config file, else data/upstream_state.db
        #[arg(long)]
        db: Option<PathBuf>,
        /// Emit structured JSON to stdout
        #[arg(long)]
        json: bool,
    },

    /// Re-check a removal plan against the current tree and GitHub
    #[command(hide = true)]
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
    #[command(hide = true)]
    RemovalScript {
        #[arg(long)]
        plan: PathBuf,
        #[arg(long, default_value = "data/removal_commands.txt")]
        output: PathBuf,
        /// winget-pkgs clone. Default: `repo_root` in the config file, else ../winget-pkgs
        #[arg(long)]
        repo_root: Option<PathBuf>,
    },

    #[command(flatten)]
    Engine(Box<engine::commands::Commands>),
}

fn vanity_file_output(out: &Option<PathBuf>, output: &Option<PathBuf>) -> Option<PathBuf> {
    output.clone().or_else(|| out.clone())
}

fn ensure_parent(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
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
    let tmp_path = tmp_sibling(path);
    write(&tmp_path)?;
    std::fs::rename(&tmp_path, path)?;
    Ok(())
}

/// `<path>.tmp`: where a file is written before it replaces `path`.
pub(crate) fn tmp_sibling(path: &Path) -> PathBuf {
    let mut text = path.as_os_str().to_os_string();
    text.push(".tmp");
    PathBuf::from(text)
}

/// Write a file so a crash never leaves it half written: write
/// `<path>.tmp`, then rename it over `path`.
pub(crate) fn write_file_atomic(path: &Path, contents: impl AsRef<[u8]>) -> Result<()> {
    ensure_parent(path)?;
    let tmp = tmp_sibling(path);
    std::fs::write(&tmp, contents)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Finish a file written to [`tmp_sibling`]: move it over `path`.
pub(crate) fn commit_tmp(path: &Path) -> Result<()> {
    std::fs::rename(tmp_sibling(path), path)?;
    Ok(())
}

/// Proof note next to an output file: `<path>.prov.json` with commit,
/// time, counts and tool version. Failures are silent; the file is extra.
fn write_proof_note(path: &Path, extra: serde_json::Value) {
    let mut data = serde_json::json!({
        "tool": concat!("pkgscout/", env!("CARGO_PKG_VERSION")),
        "generated_at": now_iso(),
        "output": path.display().to_string(),
    });
    if let serde_json::Value::Object(map) = extra
        && let serde_json::Value::Object(target) = &mut data
    {
        target.extend(map);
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
    ensure_parent(path)?;
    let mut writer = csv::Writer::from_path(tmp_sibling(path))?;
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
    drop(writer);
    commit_tmp(path)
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
    if text.is_empty() { None } else { Some(text) }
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
    eprintln!(
        "warning: using a cache keyed by commit only; it cannot see uncommitted edits under manifests/. Use --force-scan / --rebuild / --rebuild-index to rescan. New files not in git are found on a rescan."
    );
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
        let sourcehut_migrated = state.get_meta("index_sources_v3").ok().flatten().is_some();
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
    let _ = state.set_meta("index_sources_v3", "1");
    Ok((packages, false))
}

/// Newest manifest version and installer entries for each candidate,
/// keyed by lower-case package identifier.
fn current_manifests_for(
    candidates: &[planner::Candidate],
    repo_root: &Path,
) -> HashMap<String, planner::CurrentManifest> {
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

fn setup_logging() {
    use tracing::metadata::LevelFilter;
    use tracing_subscriber::{filter, layer::SubscriberExt, util::SubscriberInitExt};

    let targets = filter::Targets::new()
        .with_default(LevelFilter::WARN)
        .with_target("pkgscout::engine", LevelFilter::INFO);
    let _ = tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_target(cfg!(debug_assertions))
                .without_time(),
        )
        .with(targets)
        .try_init();
}

fn install_broken_pipe_panic_guard() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let msg = info.to_string();
        if msg.contains("Broken pipe") || msg.contains("os error 32") {
            std::process::exit(0);
        }
        prev(info);
    }));
}

fn is_broken_pipe(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io_err| io_err.kind() == std::io::ErrorKind::BrokenPipe)
    })
}

fn main() -> std::process::ExitCode {
    let _ = color_eyre::config::HookBuilder::default()
        .display_env_section(false)
        .install();
    install_broken_pipe_panic_guard();
    engine::limits::register();
    setup_logging();

    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => {
            let _ = err.print();
            let code = u8::try_from(err.exit_code()).unwrap_or(1);
            return std::process::ExitCode::from(code);
        }
    };

    let outcome = run_cli(cli);
    engine::token::TokenManager::unset_default_store();
    match outcome {
        Ok(code) => std::process::ExitCode::from(code),
        Err(err) if is_broken_pipe(&err) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            let line = err
                .chain()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(": ");
            eprintln!("Error: {line}");
            std::process::ExitCode::from(1)
        }
    }
}

fn run_cli(cli: Cli) -> Result<u8> {
    let loaded = config::Config::load(cli.config.as_deref())?;
    let repository_text = cli.repository.as_ref().map(ToString::to_string);
    let upstream_repo = cli.repository.unwrap_or_else(|| {
        loaded
            .target_repo
            .parse::<engine::github::Repository>()
            .unwrap_or(engine::github::Repository::WINGET_PKGS)
    });
    engine::github::set_upstream(upstream_repo);
    if let Command::Config {
        action: ConfigAction::Init { path, force },
    } = &cli.command
    {
        config::init_file(path, *force)?;
        println!("wrote {}", path.display());
        return Ok(0);
    }
    if let Command::Config {
        action: ConfigAction::Show,
    } = &cli.command
    {
        let file = config::Config::locate(cli.config.as_deref());
        let token_from_env = std::env::var(&loaded.token_env).ok();
        let env_set = token_from_env
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty());
        let repository = repository_text;
        let context = config::ShowContext {
            file: file.as_deref(),
            repository_override: repository.as_deref(),
            token_from_env: token_from_env.as_deref(),
            token_in_store: !env_set && engine::token::TokenManager::stored_token().is_some(),
        };
        print!("{}", loaded.show(&context)?);
        return Ok(0);
    }
    let _ = CONFIG.set(loaded);
    filelist::set_skip_untracked(cli.no_untracked);
    let mut exit_code = 0u8;
    let update_notice = updatecheck::start();
    let result = dispatch_command(cli.command, &mut exit_code);
    if result.is_ok() {
        updatecheck::finish(update_notice);
    }
    result?;
    Ok(exit_code)
}

fn dispatch_command(command: Command, exit_code: &mut u8) -> Result<()> {
    match command {
        Command::Config { .. } => Ok(()), // handled in run_cli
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
                    println!(
                        "bitbucket: latest (API, else git tags)={:?}",
                        extra_sources::bitbucket_latest(&url)
                    );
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
                        println!(
                            "forge: latest (release, else tags)={:?}",
                            extra_sources::forge_latest(&url)
                        );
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
        } => commands::sweep::cmd_sweep(commands::sweep::SweepArgs {
            repo_root: root(repo_root),
            db: db_path(db),
            file_output: commands::sweep::sweep_file_output(&out, &output),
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
        Command::Plan(args) => commands::plan::run(args),
        Command::Vanity(args) => commands::vanity::run(args),
        Command::Tags {
            db,
            max_age_days,
            budget_minutes,
            parallel,
        } => {
            let state = State::open(&db_path(db))?;
            let done = alltags::refresh(
                &state,
                max_age_days,
                std::time::Duration::from_secs_f64(budget_minutes.max(0.0) * 60.0),
                parallel,
            )?;
            println!(
                "tags: {} repositories refreshed, {} failed, {} still due, {:.0}s ({} stored)",
                done.fetched,
                done.failed,
                done.left,
                done.seconds,
                state.all_tags().len()
            );
            Ok(())
        }
        Command::Stats { db, last, json } => {
            let state = State::open(&db_path(db))?;
            if json {
                let sweep_runs: Vec<serde_json::Value> = state
                    .recent_runs("sweep", last)
                    .into_iter()
                    .map(|(at, stats)| serde_json::json!({ "run_at": at, "stats": stats }))
                    .collect();
                let plan_runs: Vec<serde_json::Value> = state
                    .recent_runs("plan", last)
                    .into_iter()
                    .map(|(at, stats)| serde_json::json!({ "run_at": at, "stats": stats }))
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "sweep": sweep_runs,
                        "plan": plan_runs,
                    }))?
                );
                return Ok(());
            }
            for (kind, columns) in [
                (
                    "sweep",
                    [
                        "repos",
                        "fetched",
                        "behind",
                        "new",
                        "filtered",
                        "pattern_review",
                        "failed",
                        "seconds",
                    ]
                    .as_slice(),
                ),
                (
                    "plan",
                    [
                        "candidates",
                        "planned",
                        "new",
                        "skipped",
                        "deferred",
                        "seconds",
                    ]
                    .as_slice(),
                ),
            ] {
                let runs = state.recent_runs(kind, last);
                println!("{kind} (last {}):", runs.len());
                let width = |name: &str| name.len().max(8) + 1;
                println!(
                    "  {:<20}{}",
                    "run",
                    columns
                        .iter()
                        .map(|c| format!("{c:>w$}", w = width(c)))
                        .collect::<String>()
                );
                for (at, stats) in runs {
                    let cells: String = columns
                        .iter()
                        .map(|c| {
                            let value = stats.get(*c).map(|v| v.to_string()).unwrap_or_default();
                            format!("{value:>w$}", w = width(c))
                        })
                        .collect();
                    println!(
                        "  {:<20}{cells}",
                        at.replace('T', " ").trim_end_matches('Z')
                    );
                }
            }
            Ok(())
        }
        Command::DebugCsv {
            repo_root,
            db,
            output,
            plan_dir,
            html,
        } => {
            let (repo_root, db) = (root(repo_root), db_path(db));
            let state = State::open(&db)?;
            let commit = repo_commit(&repo_root);
            let (packages, _reused) = load_index(&state, &repo_root, false, &commit)?;
            let (rows, stages) = debugcsv::write(&state, &packages, &plan_dir, &output)?;
            if let Some(path) = &html {
                debugcsv::write_html(&output, path)?;
                println!("debug-csv: page -> {}", path.display());
            }
            println!("debug-csv: {rows} packages -> {}", output.display());
            for (stage, count) in stages {
                println!("  {stage:<13} {count}");
            }
            Ok(())
        }
        Command::Doctor {
            repo_root,
            db,
            json,
        } => {
            let token = settings().token();
            let ready = commands::doctor::run(
                &root(repo_root),
                &db_path(db),
                &settings().target_repo,
                token.as_deref(),
                json,
            );
            if !ready {
                *exit_code = 1;
            }
            Ok(())
        }
        Command::Health {
            repo_root,
            db,
            json,
        } => commands::checks::cmd_health(root(repo_root), db_path(db), json),
        Command::RecheckPlan {
            plan,
            repo_root,
            db,
            output,
            pr_cache,
            pr_force,
            pr_max_age_hours,
        } => commands::checks::cmd_recheck_plan(
            plan,
            root(repo_root),
            db_path(db),
            output,
            pr_cache,
            pr_force,
            pr_max_age_hours,
        ),
        Command::RemovalScript {
            plan,
            output,
            repo_root,
        } => commands::checks::cmd_removal_script(plan, output, root(repo_root)),
        Command::Apply(args) => {
            *exit_code = commands::apply::run(args)?;
            Ok(())
        }
        Command::DeadUrls(args) => {
            *exit_code = commands::deadurls::run(args)?;
            Ok(())
        }
        Command::Coverage { db, offline, out } => {
            let config = settings();
            let state = State::open(&db_path(db))?;
            if !offline {
                let token = config
                    .token()
                    .context("coverage needs a GitHub token (GITHUB_TOKEN)")?;
                let started = std::time::Instant::now();
                let added =
                    coverage::refresh(&state, &config.target_repo, config.coverage.days, &token)?;
                eprintln!(
                    "coverage: {added} new merged PRs fetched in {:.0}s",
                    started.elapsed().as_secs_f64()
                );
            }
            let my_login = config.my_login();
            let rules = coverage::Rules {
                automated_prs: config.coverage.automated_prs,
                automated_packages: config.coverage.automated_packages,
                my_login: my_login.as_deref(),
            };
            let map = coverage::load(&state, &rules);
            let index = state.cached_index()?;
            ensure_parent(&out)?;
            let mut writer = csv::Writer::from_path(tmp_sibling(&out))?;
            writer.write_record(["package_id", "winget_version", "coverage", "source"])?;
            let mut counts: std::collections::BTreeMap<(&str, String), usize> = Default::default();
            for package in &index {
                let class = map
                    .get(&package.package_id.to_ascii_lowercase())
                    .copied()
                    .unwrap_or(coverage::Coverage::None);
                let source = if !package.github_repo.is_empty() {
                    "github".to_string()
                } else if rules::for_package(&package.package_id).is_some() {
                    "rule".to_string()
                } else {
                    match package.extra_source.split(':').next().unwrap_or("") {
                        // latest.yml is only a guess for any website.
                        "" | "latestyml" => "website (no source)".to_string(),
                        other => other.to_string(),
                    }
                };
                *counts.entry((class.as_str(), source.clone())).or_default() += 1;
                writer.write_record([
                    &package.package_id,
                    &package.winget_version,
                    class.as_str(),
                    &source,
                ])?;
            }
            writer.flush()?;
            drop(writer);
            commit_tmp(&out)?;
            println!(
                "coverage: {} packages, {} merged PRs in the last {} days (written to {})",
                index.len(),
                state.merged_prs().len(),
                config.coverage.days,
                out.display()
            );
            for class in ["none", "people", "automated"] {
                let total: usize = counts
                    .iter()
                    .filter(|((c, _), _)| *c == class)
                    .map(|(_, n)| n)
                    .sum();
                let parts: Vec<String> = counts
                    .iter()
                    .filter(|((c, _), _)| *c == class)
                    .map(|((_, source), n)| format!("{source} {n}"))
                    .collect();
                println!("  {total:6}  {class:<9} ({})", parts.join(", "));
            }
            Ok(())
        }
        Command::RulesCheck {
            only,
            files,
            db,
            out,
        } => {
            let patterns: Vec<String> = only
                .as_deref()
                .unwrap_or("")
                .split(',')
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(str::to_string)
                .collect();
            let mut list: Vec<&rules::Rule> = rules::all()
                .values()
                .filter(|rule| {
                    patterns.is_empty()
                        || patterns.iter().any(|p| config::glob_matches(p, &rule.id))
                })
                .collect();
            list.sort_by_key(|rule| rule.id.to_ascii_lowercase());
            let winget: HashMap<String, String> = State::open(&db_path(db))
                .ok()
                .and_then(|state| state.cached_index().ok())
                .unwrap_or_default()
                .into_iter()
                .map(|package| {
                    (
                        package.package_id.to_ascii_lowercase(),
                        package.winget_version,
                    )
                })
                .collect();
            eprintln!(
                "rules-check: {} rules, {} WinGet packages known",
                list.len(),
                winget.len()
            );
            let pool = rayon::ThreadPoolBuilder::new().num_threads(16).build()?;
            let started = std::time::Instant::now();
            let results: Vec<(String, String, String, String, String, String, String)> = pool
                .install(|| {
                    list.par_iter()
                        .map(|rule| {
                            let current = winget
                                .get(&rule.id.to_ascii_lowercase())
                                .cloned()
                                .unwrap_or_default();
                            let (status, version, detail) = match rules::found(rule) {
                                Err(error) => ("failed".to_string(), String::new(), error),
                                Ok(found) => {
                                    let missing: Vec<&String> = if files {
                                        found
                                            .urls
                                            .iter()
                                            .filter(|url| filecheck::remote_size(url).is_err())
                                            .collect()
                                    } else {
                                        Vec::new()
                                    };
                                    let status = if found.urls.is_empty() {
                                        "no-urls"
                                    } else if !missing.is_empty() {
                                        "file-missing"
                                    } else if current.is_empty() {
                                        "not-in-winget"
                                    } else if version::is_newer(&found.version, &current) {
                                        "newer"
                                    } else if found.version == current {
                                        "same"
                                    } else {
                                        "older-or-other"
                                    };
                                    let detail = if missing.is_empty() {
                                        found.urls.join(" ")
                                    } else {
                                        format!(
                                            "missing: {}",
                                            missing
                                                .iter()
                                                .map(|u| u.as_str())
                                                .collect::<Vec<_>>()
                                                .join(" ")
                                        )
                                    };
                                    (status.to_string(), found.version, detail)
                                }
                            };
                            (
                                rule.id.clone(),
                                rule.kind.clone(),
                                rule.from.clone().unwrap_or_default(),
                                status,
                                version,
                                current,
                                detail.chars().take(400).collect(),
                            )
                        })
                        .collect()
                });
            ensure_parent(&out)?;
            let mut writer = csv::Writer::from_path(tmp_sibling(&out))?;
            writer.write_record([
                "package_id",
                "kind",
                "from",
                "status",
                "found",
                "winget",
                "detail",
            ])?;
            let mut by_status: std::collections::BTreeMap<(String, String), usize> =
                Default::default();
            for row in &results {
                writer.write_record([&row.0, &row.1, &row.2, &row.3, &row.4, &row.5, &row.6])?;
                *by_status.entry((row.3.clone(), row.1.clone())).or_default() += 1;
            }
            writer.flush()?;
            drop(writer);
            commit_tmp(&out)?;
            println!(
                "rules-check: {} rules in {:.0}s, written to {}",
                results.len(),
                started.elapsed().as_secs_f64(),
                out.display()
            );
            let mut totals: std::collections::BTreeMap<String, usize> = Default::default();
            for ((status, _), count) in &by_status {
                *totals.entry(status.clone()).or_default() += count;
            }
            for (status, count) in &totals {
                let kinds: Vec<String> = by_status
                    .iter()
                    .filter(|((s, _), _)| s == status)
                    .map(|((_, kind), n)| format!("{kind} {n}"))
                    .collect();
                println!("  {count:5}  {status:<15} ({})", kinds.join(", "));
            }
            Ok(())
        }
        Command::ImportRules { dirs, label, out } => {
            let mut by_id: std::collections::BTreeMap<String, rules::Rule> = Default::default();
            let mut skipped = Vec::new();
            for dir in &dirs {
                let (found, mut left_out) = ruleimport::import_dir(dir, label.as_deref());
                for rule in found {
                    by_id.insert(rule.id.to_ascii_lowercase(), rule);
                }
                skipped.append(&mut left_out);
            }
            let rules: Vec<rules::Rule> = by_id.into_values().collect();
            let out = out.unwrap_or_else(|| settings().rules_dir.join("imported.toml"));
            ensure_parent(&out)?;
            let header = "Written by `pkgscout import-rules`; regenerated on each import.\n\
                          Put your own rules in another file: files later by name win\n\
                          (for example manual.toml).";
            write_file_atomic(&out, ruleimport::to_toml(&rules, header))?;
            let mut reasons: HashMap<String, usize> = HashMap::new();
            for (_, why) in &skipped {
                let key = why.split(':').next().unwrap_or(why).to_string();
                *reasons.entry(key).or_default() += 1;
            }
            let mut reasons: Vec<(String, usize)> = reasons.into_iter().collect();
            reasons.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
            println!(
                "import-rules: {} rules written to {}, {} shards skipped",
                rules.len(),
                out.display(),
                skipped.len()
            );
            for (why, count) in reasons.iter().take(12) {
                println!("  {count:5}  {why}");
            }
            Ok(())
        }
        Command::Engine(command) => {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .context("starting async runtime for manifest engine command")?;
            let result = runtime.block_on(command.run());
            // One readable line: the cause chain, without the report's
            // coloured multi-line layout.
            result.map_err(|err| {
                let line = err
                    .chain()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(": ");
                anyhow::anyhow!(line)
            })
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
            "-c",
            "credential.interactive=false",
            "ls-remote",
            "--tags",
            "--refs",
            "https://192.0.2.1/never/answers.git",
        ]);
        let started = Instant::now();
        let result = run_with_timeout(&mut command, Duration::from_secs(2));
        assert!(result.is_err(), "stalled ls-remote must time out");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "took {:?}",
            started.elapsed()
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_with_timeout_kills_grandchildren() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let script = format!("sleep 60 & echo $! > '{}'; wait", pid_file.display());
        let mut command = std::process::Command::new("sh");
        command.args(["-c", &script]);
        let result = run_with_timeout(&mut command, Duration::from_secs(1));
        assert!(result.is_err());
        let pid = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .to_string();
        std::thread::sleep(Duration::from_millis(300));
        let alive = std::process::Command::new("kill")
            .args(["-0", &pid])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success();
        assert!(!alive, "grandchild {pid} survived the timeout");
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

#[cfg(test)]
mod cli_tests {
    use clap::CommandFactory;

    use super::Cli;

    #[test]
    fn github_token_env_values_are_hidden_in_help() {
        fn assert_github_token_env_is_hidden(command: &clap::Command) {
            for arg in command.get_arguments() {
                if arg
                    .get_env()
                    .and_then(|env| env.to_str())
                    .is_some_and(|env| env.to_ascii_lowercase().contains("token"))
                {
                    assert!(
                        arg.is_hide_env_values_set(),
                        "command {:?} arg {:?} exposes token values in help",
                        command.get_name(),
                        arg.get_id()
                    );
                }
            }

            for subcommand in command.get_subcommands() {
                assert_github_token_env_is_hidden(subcommand);
            }
        }

        let command = Cli::command();
        assert_github_token_env_is_hidden(&command);
    }

    #[test]
    fn integrated_engine_subcommands_are_top_level() {
        let command = Cli::command();
        let names: std::collections::HashSet<&str> =
            command.get_subcommands().map(|c| c.get_name()).collect();
        for expected in [
            "apply",
            "plan",
            "update",
            "new",
            "submit",
            "remove",
            "cleanup",
            "token",
            "list",
            "show",
            "sync",
            "complete",
            "analyze",
            "remove-dead-versions",
        ] {
            assert!(names.contains(expected), "missing subcommand {expected}");
        }
    }

    #[test]
    fn grouped_help_lists_every_visible_subcommand() {
        let mut cmd = Cli::command();
        let help = cmd.render_help().to_string();
        assert!(help.contains("Package & Manifest Commands:"));
        assert!(help.contains("Automated Update Pipeline:"));
        assert!(help.contains("Diagnostics, Rules & Maintenance:"));
        for sub in cmd.get_subcommands() {
            if !sub.is_hide_set() {
                let needle = format!("  {} ", sub.get_name());
                assert!(
                    help.contains(&needle),
                    "visible subcommand {:?} missing from grouped help output",
                    sub.get_name()
                );
            }
        }
    }
}

//! List installer manifests.
//!
//! In a git clone: tracked files from `git ls-files --cached` (reads the
//! git index, fast) plus uncommitted new files from `git ls-files
//! --others`, so a scan sees files that are not committed or staged yet.
//! In a plain folder copy git fails and we walk the tree with jwalk.
//!
//! The `--others` call must scan the disk, so on a 200k-file clone it is
//! much slower than `--cached` (measured about 23s against 0.6s). It runs
//! only on a real scan; the commit-keyed cache still skips listing.

use std::path::{Path, PathBuf};

const SUFFIX: &str = ".installer.yaml";

/// (package identifier, version folder, path of the installer manifest).
pub type FileRow = (String, String, PathBuf);

fn parse_rel(rel: &str) -> Option<(String, String)> {
    let rel = rel.trim_start_matches("./");
    let name = rel.rsplit('/').next()?;
    let package_id = name.strip_suffix(SUFFIX)?;
    let parent = rel.rsplit_once('/')?.0;
    let version = parent.rsplit('/').next()?;
    if version.is_empty() || package_id.is_empty() {
        return None;
    }
    Some((package_id.to_string(), version.to_string()))
}

/// Parse one `git ls-files -z` output into (package, version, path) rows.
fn collect(text: &str, manifests_root: &Path) -> Vec<FileRow> {
    let mut files = Vec::new();
    for rel in text.split('\0') {
        if rel.is_empty() || !rel.ends_with(SUFFIX) {
            continue;
        }
        let clean = rel.strip_prefix("manifests/").unwrap_or(rel);
        let Some((package_id, version)) = parse_rel(clean) else {
            continue;
        };
        let full = manifests_root.join(clean.replace('/', std::path::MAIN_SEPARATOR_STR));
        files.push((package_id, version, full));
    }
    files
}

fn run_ls_files(manifests_root: &Path, others: bool) -> Option<Vec<FileRow>> {
    let mut command = std::process::Command::new("git");
    command.arg("-C").arg(manifests_root).args(["ls-files"]);
    if others {
        command.args(["--others", "--exclude-standard"]);
    } else {
        command.arg("--cached");
    }
    let out = command.args(["-z", "--", "."]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(collect(
        &String::from_utf8_lossy(&out.stdout),
        manifests_root,
    ))
}

static SKIP_UNTRACKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Skip the uncommitted-file scan (`--no-untracked`). It is also skipped
/// when `CI=true`: a fresh clone has no uncommitted manifests, and the scan
/// is the slowest part of listing (about 23s of 24s).
pub fn set_skip_untracked(skip: bool) {
    SKIP_UNTRACKED.store(skip, std::sync::atomic::Ordering::Relaxed);
}

fn skip_untracked() -> bool {
    SKIP_UNTRACKED.load(std::sync::atomic::Ordering::Relaxed)
        || std::env::var("CI")
            .map(|value| value == "true")
            .unwrap_or(false)
}

/// Tracked files plus uncommitted new files, with the new-file count.
fn git_files(manifests_root: &Path, label: &str) -> Option<(Vec<FileRow>, usize)> {
    let mut files = run_ls_files(manifests_root, false)?;
    let untracked = if skip_untracked() {
        eprintln!("{label}: skipping the uncommitted-file scan (--no-untracked or CI)");
        Vec::new()
    } else {
        eprintln!("{label}: checking for uncommitted new files...");
        run_ls_files(manifests_root, true).unwrap_or_default()
    };
    let new_count = untracked.len();
    files.extend(untracked);
    files.sort();
    files.dedup();
    if files.is_empty() {
        return None;
    }
    Some((files, new_count))
}

fn walk_files(manifests_root: &Path) -> Vec<FileRow> {
    jwalk::WalkDir::new(manifests_root)
        .skip_hidden(false)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            let package_id = name.strip_suffix(SUFFIX)?.to_string();
            let version = entry
                .path()
                .parent()?
                .file_name()?
                .to_string_lossy()
                .to_string();
            if version.is_empty() {
                return None;
            }
            Some((package_id, version, entry.path()))
        })
        .collect()
}

/// List installer manifests. Tries git first (fast), falls back to walk.
/// Prints one timing line. `label` is "index" or "vanity".
pub fn list_files(manifests_root: &Path, label: &str) -> Vec<FileRow> {
    let started = std::time::Instant::now();
    if let Some((mut files, new_count)) = git_files(manifests_root, label) {
        // Guard: if most sampled git paths are missing on disk, the list
        // does not match this tree; walk instead of scanning nothing.
        let sampled = files.len().min(200);
        let missing = files
            .iter()
            .take(sampled)
            .filter(|(_, _, path)| !path.exists())
            .count();
        if missing * 2 <= sampled {
            files.sort();
            eprintln!(
                "{label}: listed {} manifests via git in {:.2}s ({} not yet in git)",
                files.len(),
                started.elapsed().as_secs_f64(),
                new_count
            );
            return files;
        }
        eprintln!("{label}: git list looked wrong (missing files); walking folders instead");
    }
    let files = walk_files(manifests_root);
    eprintln!(
        "{label}: walked {} manifests in {:.2}s",
        files.len(),
        started.elapsed().as_secs_f64()
    );
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_rel_extracts_package_and_version() {
        let (id, ver) =
            parse_rel("m/Microsoft/PowerToys/0.102.0/Microsoft.PowerToys.installer.yaml").unwrap();
        assert_eq!(id, "Microsoft.PowerToys");
        assert_eq!(ver, "0.102.0");
        assert!(parse_rel("m/Microsoft/PowerToys/0.102.0/Microsoft.PowerToys.yaml").is_none());
        assert!(parse_rel("README.md").is_none());
    }

    #[test]
    fn collect_keeps_only_installer_files() {
        let text = "z/Zed/Zed/1.0.0/Zed.Zed.installer.yaml\0README.md\0\
                    m/Microsoft/PowerToys/0.102.0/Microsoft.PowerToys.yaml\0";
        let files = collect(text, Path::new("manifests"));
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].0, "Zed.Zed");
        assert_eq!(files[0].1, "1.0.0");
    }
}

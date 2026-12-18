//! Manifest index: which packages exist, their newest local version, and the
//! GitHub repository that actually hosts their installers.
//!
//! Identifiers come from the manifest filename and versions from the version
//! directory, so only one file per package is opened (the newest one). The
//! repository is taken from `InstallerUrl`/`InstallerUrls` lines first so a
//! `PublisherUrl` cannot misattribute the package.
//!
//! File list comes from `git ls-files` when possible (fast), else a walk.
//! Only the newest file per package is opened.

use crate::version::compare_versions;
use rayon::prelude::*;
use regex::Regex;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const RESERVED_OWNERS: [&str; 12] = [
    "orgs",
    "sponsors",
    "features",
    "about",
    "pricing",
    "login",
    "marketplace",
    "topics",
    "collections",
    "settings",
    "notifications",
    "apps",
];

#[derive(Debug, Clone)]
pub struct PackageRef {
    pub package_id: String,
    pub winget_version: String,
    pub github_repo: String,
    pub manifest_path: PathBuf,
    pub extra_source: String,
    /// Every version folder WinGet has for the package, for learning its
    /// tag pattern (`patterns`).
    pub versions: Vec<String>,
}

fn repo_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"https?://(?:www\.)?github\.com/([A-Za-z0-9][A-Za-z0-9._-]*)/([A-Za-z0-9._-]+)")
            .expect("valid repo regex")
    })
}

fn clean_repo(raw: &str) -> String {
    let without_query = raw.split(['?', '#']).next().unwrap_or("");
    let without_slash = without_query.trim_end_matches('/');
    without_slash
        .strip_suffix(".git")
        .unwrap_or(without_slash)
        .to_string()
}

pub fn extract_github_repo(text: &str) -> String {
    let regex = repo_regex();
    let mut fallback: Option<String> = None;

    for line in text.lines() {
        let is_installer = line.contains("InstallerUrl");
        for captures in regex.captures_iter(line) {
            // GitHub paths are case-insensitive; normalise both halves so the
            // index is stable and matches the Python tool.
            let owner = captures[1].to_lowercase();
            let repo = clean_repo(&captures[2]).to_lowercase();
            if owner.is_empty() || repo.is_empty() || RESERVED_OWNERS.contains(&owner.as_str()) {
                continue;
            }
            let candidate = format!("{owner}/{repo}");
            if is_installer {
                return candidate;
            }
            fallback.get_or_insert(candidate);
        }
    }

    fallback.unwrap_or_default()
}

fn keep_newer(
    map: &mut HashMap<String, (String, PathBuf)>,
    package_id: String,
    version: String,
    path: PathBuf,
) {
    match map.get(&package_id) {
        Some((existing, _)) if compare_versions(&version, existing) != Ordering::Greater => {}
        _ => {
            map.insert(package_id, (version, path));
        }
    }
}

pub fn scan(manifests_root: &Path) -> anyhow::Result<Vec<PackageRef>> {
    let entries: Vec<(String, String, PathBuf)> =
        crate::filelist::list_files(manifests_root, "index");

    let mut all_versions: HashMap<String, Vec<String>> = HashMap::new();
    for (id, version, _path) in &entries {
        all_versions
            .entry(id.clone())
            .or_default()
            .push(version.clone());
    }
    let reduce_started = std::time::Instant::now();
    let newest: HashMap<String, (String, PathBuf)> = entries
        .into_par_iter()
        .fold(HashMap::new, |mut accumulator, (id, version, path)| {
            keep_newer(&mut accumulator, id, version, path);
            accumulator
        })
        .reduce(HashMap::new, |mut left, right| {
            for (id, (version, path)) in right {
                keep_newer(&mut left, id, version, path);
            }
            left
        });
    eprintln!(
        "index: reduced to {} packages in {:.2}s",
        newest.len(),
        reduce_started.elapsed().as_secs_f64()
    );

    let read_started = std::time::Instant::now();
    let mut packages: Vec<PackageRef> = newest
        .into_par_iter()
        .map(|(package_id, (winget_version, manifest_path))| {
            let bytes = std::fs::read(&manifest_path).unwrap_or_default();
            let text = String::from_utf8_lossy(&bytes);
            let github_repo = extract_github_repo(&text);
            let extra_source = crate::extra_sources::source_for(&text);
            let versions = all_versions.get(&package_id).cloned().unwrap_or_default();
            PackageRef {
                package_id,
                winget_version,
                github_repo,
                manifest_path,
                extra_source,
                versions,
            }
        })
        .collect();

    packages.sort_by(|left, right| left.package_id.cmp(&right.package_id));
    eprintln!(
        "index: resolved {} repositories in {:.2}s",
        packages.len(),
        read_started.elapsed().as_secs_f64()
    );
    Ok(packages)
}

pub fn group_by_repo(packages: &[PackageRef]) -> HashMap<String, Vec<PackageRef>> {
    let mut grouped: HashMap<String, Vec<PackageRef>> = HashMap::new();
    for package in packages {
        if !package.github_repo.is_empty() {
            grouped
                .entry(package.github_repo.clone())
                .or_default()
                .push(package.clone());
        }
    }
    grouped
}

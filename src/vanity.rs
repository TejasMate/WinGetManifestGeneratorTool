//! Duplicate (vanity) URL scan.
//!
//! Group installer entries by package and URL. A group is a problem only
//! when the same URL is used by two or more versions and the hashes differ.
//! The newest version is found with WinGet version order, not string sort.
//! Package and version come from the file name and folder name on disk.

use crate::version::compare_versions;
use crate::write_via_temp;
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::path::Path;

type Entry = (String, String, String, String);

/// One file read: (package, parsed (url, sha) pairs, error, cached size/mtime).
type ReadResult = (
    String,
    Option<Vec<(String, String)>>,
    Option<String>,
    Option<(i64, i64)>,
);

#[derive(Debug, Clone)]
pub struct VanityRow {
    pub package_id: String,
    pub installer_url: String,
    pub versions: Vec<String>,
    pub newest_version: String,
    pub old_versions: Vec<String>,
    pub distinct_sha256_count: usize,
}

pub struct VanityStats {
    pub files: usize,
    pub entries: usize,
    pub groups: usize,
    pub different_hash: usize,
    pub packages: usize,
    pub old_versions: usize,
    pub unreadable: Vec<(String, String)>,
    pub rows: Vec<VanityRow>,
}

fn clean_value(raw: &str) -> String {
    let value = raw.trim();
    let value = value.trim_matches('"').trim_matches('\'');
    value.trim().to_string()
}

/// Extract (InstallerUrl, InstallerSha256) pairs from one installer manifest.
/// YAML first; the line parser below is the fallback for invalid YAML.
pub fn parse_installers(text: &str) -> Vec<(String, String)> {
    match crate::manifest::parse(text) {
        Ok(installers) => installers
            .into_iter()
            .filter(|installer| !installer.sha256.is_empty())
            .map(|installer| (installer.url, installer.sha256))
            .collect(),
        Err(_) => parse_installers_lines(text),
    }
}

/// Line-based reader, kept as a fallback for files that are not valid YAML.
/// An installer is one `- Key:` entry under `Installers:`; its URL and hash
/// pair up whichever comes first.
pub fn parse_installers_lines(text: &str) -> Vec<(String, String)> {
    #[derive(Default)]
    struct Block {
        urls: Vec<String>,
        sha: String,
    }
    fn flush(block: &mut Block, pairs: &mut Vec<(String, String)>) {
        let block = std::mem::take(block);
        if !block.sha.is_empty() {
            for url in block.urls {
                pairs.push((url, block.sha.clone()));
            }
        }
    }

    let mut pairs = Vec::new();
    let mut block = Block::default();
    let mut in_url_list = false;
    let mut entry_indent: Option<usize> = None;

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        let body = trimmed.strip_prefix("- ").unwrap_or(trimmed);
        let is_entry_start = trimmed.starts_with("- ") && is_yaml_key(body);

        if is_entry_start && entry_indent.is_none_or(|first| indent <= first) {
            flush(&mut block, &mut pairs);
            entry_indent = Some(indent);
            in_url_list = false;
        }
        if body.starts_with("InstallerUrls:") {
            in_url_list = true;
            continue;
        }
        if let Some(value) = body.strip_prefix("InstallerUrl:") {
            let url = clean_value(value);
            if !url.is_empty() {
                block.urls.push(url);
            }
            in_url_list = false;
            continue;
        }
        if in_url_list {
            if let Some(item) = trimmed.strip_prefix("- ") {
                let url = clean_value(item);
                // A list item can also be a mapping; keep only plain URLs.
                if !url.is_empty() && (!url.contains(':') || url.starts_with("http")) {
                    block.urls.push(url);
                }
                continue;
            }
            in_url_list = false;
        }
        if let Some(value) = body.strip_prefix("InstallerSha256:") {
            let sha = clean_value(value).to_uppercase();
            if !sha.is_empty() {
                block.sha = sha;
            }
        }
    }
    flush(&mut block, &mut pairs);
    pairs
}

/// `Key: value` or `Key:` (a name, then a colon that ends the line or is
/// followed by a space), so `https://...` is not taken for a key.
fn is_yaml_key(body: &str) -> bool {
    let Some((key, rest)) = body.split_once(':') else {
        return false;
    };
    !key.is_empty()
        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && (rest.is_empty() || rest.starts_with(' '))
}

struct Group {
    package_id: String,
    url: String,
    by_version: HashMap<String, HashSet<String>>,
}

fn group_rows(entries: Vec<Entry>) -> (Vec<VanityRow>, usize) {
    let mut groups: HashMap<(String, String), Group> = HashMap::new();
    for (package_id, version, url, sha) in entries {
        let key = (package_id.to_ascii_lowercase(), url.to_ascii_lowercase());
        let group = groups.entry(key).or_insert_with(|| Group {
            package_id: package_id.clone(),
            url: url.clone(),
            by_version: HashMap::new(),
        });
        group
            .by_version
            .entry(version)
            .or_default()
            .insert(sha.to_uppercase());
    }

    let total_groups = groups.len();
    let mut rows = Vec::new();
    for group in groups.into_values() {
        if group.by_version.len() < 2 {
            continue;
        }
        let distinct: HashSet<&String> = group.by_version.values().flat_map(|s| s.iter()).collect();
        if distinct.len() < 2 {
            continue;
        }
        let mut versions: Vec<String> = group.by_version.keys().cloned().collect();
        sort_versions(&mut versions);
        let newest = versions.last().cloned().unwrap_or_default();
        let old_versions: Vec<String> =
            versions.iter().filter(|v| *v != &newest).cloned().collect();
        rows.push(VanityRow {
            package_id: group.package_id,
            installer_url: group.url,
            versions,
            newest_version: newest,
            old_versions,
            distinct_sha256_count: distinct.len(),
        });
    }
    rows.sort_by(|a, b| {
        a.package_id
            .to_ascii_lowercase()
            .cmp(&b.package_id.to_ascii_lowercase())
            .then_with(|| a.installer_url.cmp(&b.installer_url))
    });
    (rows, total_groups)
}

pub fn list_files(manifests_root: &Path) -> Vec<(String, String, std::path::PathBuf)> {
    crate::filelist::list_files(manifests_root, "vanity")
}

fn read_one(path: &Path) -> std::result::Result<Vec<(String, String)>, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    if std::str::from_utf8(&bytes).is_err() {
        return Err("not valid UTF-8".to_string());
    }
    let text = String::from_utf8_lossy(&bytes);
    Ok(parse_installers(&text))
}

pub struct ReadReport {
    pub entries: Vec<Entry>,
    pub unreadable: Vec<(String, String)>,
    pub reused: usize,
    pub parsed: usize,
    pub cache_rows: Vec<(String, i64, i64, String)>,
    pub seen_keys: HashSet<String>,
}

pub fn file_key(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn file_stat(path: &Path) -> Option<(i64, i64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0);
    Some((i64::try_from(meta.len()).unwrap_or(i64::MAX), mtime))
}

fn match_cached(
    cache: &HashMap<String, (i64, i64, String)>,
    key: &str,
    size: i64,
    mtime: i64,
) -> Option<Vec<(String, String)>> {
    let (csize, cmtime, text) = cache.get(key)?;
    if *csize != size || *cmtime != mtime {
        return None;
    }
    let v: Vec<(String, String)> = serde_json::from_str(text).ok()?;
    Some(v)
}

/// Read files in chunks with progress. No state: parse every file, errors
/// are skipped (the reporting path below is used by the scan).
pub fn read_entries(files: Vec<(String, String, std::path::PathBuf)>) -> Vec<Entry> {
    read_entries_report(&files, None).entries
}

/// Read with an optional per-file cache. Unchanged files reuse saved
/// entries; errors are reported per file, never fatal.
pub fn read_entries_report(
    files: &[(String, String, std::path::PathBuf)],
    state: Option<&crate::state::State>,
) -> ReadReport {
    let started = std::time::Instant::now();
    let total = files.len();
    let cache_map: HashMap<String, (i64, i64, String)> = match state {
        Some(st) => st.file_cache_all(),
        None => HashMap::new(),
    };
    let use_cache = state.is_some();
    let mut entries: Vec<Entry> = Vec::new();
    let mut unreadable: Vec<(String, String)> = Vec::new();
    let mut reused = 0usize;
    let mut parsed = 0usize;
    let mut cache_rows: Vec<(String, i64, i64, String)> = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::with_capacity(total);
    let mut done = 0usize;
    for chunk in files.chunks(4096) {
        let results: Vec<ReadResult> = chunk
            .par_iter()
            .map(|(package_id, _version, path)| {
                let key = file_key(path);
                if use_cache
                    && let Some((size, mtime)) = file_stat(path)
                    && let Some(pairs) = match_cached(&cache_map, &key, size, mtime)
                {
                    return (package_id.clone(), Some(pairs), None, Some((size, mtime)));
                }
                match read_one(path) {
                    Ok(pairs) => (package_id.clone(), Some(pairs), None, None),
                    Err(e) => (package_id.clone(), None, Some(e), None),
                }
            })
            .collect();
        for ((_pid, pairs, err, stat2), (package_id, version, path)) in
            results.into_iter().zip(chunk.iter())
        {
            let key = file_key(path);
            seen_keys.insert(key.clone());
            if let Some(e) = err {
                unreadable.push((key, e));
                continue;
            }
            let pairs = pairs.unwrap_or_default();
            if stat2.is_some() {
                reused += 1;
            } else {
                parsed += 1;
                if let Some((size, mtime)) = file_stat(path)
                    && let Ok(text) = serde_json::to_string(&pairs)
                {
                    cache_rows.push((key, size, mtime, text));
                }
            }
            entries.extend(
                pairs
                    .into_iter()
                    .map(|(url, sha)| (package_id.clone(), version.clone(), url, sha)),
            );
        }
        done += chunk.len();
        eprintln!(
            "vanity: read {done}/{total} files ({:.2}s)",
            started.elapsed().as_secs_f64()
        );
    }
    eprintln!(
        "vanity: read {} entries in {:.2}s",
        entries.len(),
        started.elapsed().as_secs_f64()
    );
    ReadReport {
        entries,
        unreadable,
        reused,
        parsed,
        cache_rows,
        seen_keys,
    }
}

/// Packages (lowercase) that reuse one installer URL across versions with
/// different hashes, from already-read entries.
pub fn different_hash_packages(entries: Vec<Entry>) -> HashSet<String> {
    let (rows, _total) = group_rows(entries);
    rows.into_iter()
        .map(|row| row.package_id.to_ascii_lowercase())
        .collect()
}

/// Scan all manifests, with an optional per-file cache in `state`.
/// Unchanged files reuse saved parsed entries; unreadable files are
/// reported in the stats, never hidden.
pub fn scan_with_state(
    manifests_root: &Path,
    state: Option<&crate::state::State>,
) -> anyhow::Result<VanityStats> {
    let started = std::time::Instant::now();
    let files = list_files(manifests_root);
    let files_count = files.len();
    let report = read_entries_report(&files, state);
    let entries_count = report.entries.len();
    let (rows, total_groups) = group_rows(report.entries);
    let packages: HashSet<String> = rows
        .iter()
        .map(|r| r.package_id.to_ascii_lowercase())
        .collect();
    let old_versions: HashSet<(String, String)> = rows
        .iter()
        .flat_map(|r| {
            r.old_versions
                .iter()
                .map(move |v| (r.package_id.to_ascii_lowercase(), v.clone()))
        })
        .collect();
    eprintln!(
        "vanity: {} files ({} reused, {} parsed), {} entries, {} groups, {} unreadable in {:.2}s",
        files_count,
        report.reused,
        report.parsed,
        entries_count,
        total_groups,
        report.unreadable.len(),
        started.elapsed().as_secs_f64()
    );
    if let Some(st) = state {
        if !report.cache_rows.is_empty() {
            let _ = st.file_cache_put(&report.cache_rows);
        }
        let _ = st.file_cache_prune(&report.seen_keys);
    }
    Ok(VanityStats {
        files: files_count,
        entries: entries_count,
        groups: total_groups,
        different_hash: rows.len(),
        packages: packages.len(),
        old_versions: old_versions.len(),
        unreadable: report.unreadable,
        rows,
    })
}

/// Scan all manifests and return the vanity package set. No CSV is written.
pub fn scan_package_set(manifests_root: &Path) -> anyhow::Result<HashSet<String>> {
    Ok(different_hash_packages(read_entries(list_files(
        manifests_root,
    ))))
}

fn parse_package_ids(text: &str) -> HashSet<String> {
    let mut reader = csv::Reader::from_reader(text.as_bytes());
    // Find the Kind and DistinctSha256Count columns by header name. The
    // Rust CSV puts Kind in column 9; the old Python CSV puts it in
    // column 6. A package is vanity only for a different-hash row.
    // Same-hash rows must not mark a package as vanity.
    let kind_idx = reader.headers().ok().and_then(|h| {
        h.iter()
            .position(|name| name.trim().eq_ignore_ascii_case("Kind"))
    });
    let distinct_idx = reader.headers().ok().and_then(|h| {
        h.iter()
            .position(|name| name.trim().eq_ignore_ascii_case("DistinctSha256Count"))
    });
    let mut set = HashSet::new();
    for row in reader.records().flatten() {
        let is_different_hash = if let Some(idx) = kind_idx {
            row.get(idx)
                .map(|kind| kind.trim().eq_ignore_ascii_case("different-hash"))
                .unwrap_or(false)
        } else if let Some(idx) = distinct_idx {
            row.get(idx)
                .and_then(|count| count.trim().parse::<usize>().ok())
                .map(|count| count > 1)
                .unwrap_or(false)
        } else {
            false
        };
        if !is_different_hash {
            continue;
        }
        if let Some(id) = row.get(0) {
            let id = id.trim();
            if !id.is_empty() && !id.eq_ignore_ascii_case("PackageIdentifier") {
                set.insert(id.to_ascii_lowercase());
            }
        }
    }
    set
}

/// Load the vanity package set from a `duplicate_urls.csv` file.
pub fn load_package_set(path: &Path) -> anyhow::Result<HashSet<String>> {
    let text = std::fs::read_to_string(path)?;
    Ok(parse_package_ids(&text))
}

/// Write scan rows as CSV. Called only when --output or legacy --out is given.
pub fn write_scan_csv(rows: &[VanityRow], out: &Path) -> anyhow::Result<()> {
    write_via_temp(&out.to_path_buf(), |path| {
        if let Some(parent) = out.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let mut writer = csv::Writer::from_path(path)?;
        writer.write_record([
            "PackageIdentifier",
            "InstallerUrl",
            "Versions",
            "VersionCount",
            "NewestVersion",
            "OldVersions",
            "OldVersionCount",
            "DistinctSha256Count",
            "Kind",
        ])?;
        for row in rows {
            writer.write_record([
                row.package_id.as_str(),
                row.installer_url.as_str(),
                row.versions.join(";").as_str(),
                row.versions.len().to_string().as_str(),
                row.newest_version.as_str(),
                row.old_versions.join(";").as_str(),
                row.old_versions.len().to_string().as_str(),
                row.distinct_sha256_count.to_string().as_str(),
                "different-hash",
            ])?;
        }
        writer.flush()?;
        Ok(())
    })
}

pub type FullEntry = (String, String, String, String, String);

/// Read entries with the version folder path inside `repo_root`, forward slashes.
/// Chunked like read_entries: one parallel collect over 200k files can stall.
pub fn read_full_entries(repo_root: &Path) -> Vec<FullEntry> {
    let files = list_files(&repo_root.join("manifests"));
    let started = std::time::Instant::now();
    let total = files.len();
    let mut out: Vec<FullEntry> = Vec::new();
    let mut done = 0usize;
    for chunk in files.chunks(4096) {
        let mut part: Vec<FullEntry> = chunk
            .par_iter()
            .flat_map(|(package_id, version, path)| {
                let bytes = std::fs::read(path).unwrap_or_default();
                let text = String::from_utf8_lossy(&bytes);
                let folder = path
                    .parent()
                    .and_then(|parent| parent.strip_prefix(repo_root).ok())
                    .map(|rel| rel.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_default();
                parse_installers(&text)
                    .into_iter()
                    .map(move |(url, sha)| {
                        (
                            package_id.clone(),
                            version.clone(),
                            url,
                            sha,
                            folder.clone(),
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        out.append(&mut part);
        done += chunk.len();
        if done % 16384 < 4096 || done == total {
            eprintln!(
                "vanity: read-full {done}/{total} files ({:.2}s)",
                started.elapsed().as_secs_f64()
            );
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct RemovalRow {
    pub package_id: String,
    pub version: String,
    pub folder: String,
    pub newest_version: String,
    pub urls: Vec<String>,
    pub reason: String,
}

/// Package-level removal plan from full entries.
///
/// Keep the newest version folder of the whole package (by WinGet order).
/// Delete a folder only if every installer URL in it is a problem URL
/// (same package + same URL in 2+ versions with different hashes).
pub fn removal_plan(entries: Vec<FullEntry>) -> Vec<RemovalRow> {
    let mut all_versions: HashMap<String, HashSet<String>> = HashMap::new();
    let mut by_folder: HashMap<(String, String), (String, Vec<String>)> = HashMap::new();
    for (package_id, version, url, _sha, folder) in &entries {
        all_versions
            .entry(package_id.to_ascii_lowercase())
            .or_default()
            .insert(version.clone());
        let key = (package_id.clone(), version.clone());
        let slot = by_folder
            .entry(key)
            .or_insert_with(|| (folder.clone(), Vec::new()));
        if !slot.1.iter().any(|u| u.eq_ignore_ascii_case(url)) {
            slot.1.push(url.clone());
        }
    }

    let simple: Vec<Entry> = entries
        .iter()
        .map(|(p, v, u, s, _f)| (p.clone(), v.clone(), u.clone(), s.clone()))
        .collect();
    let (problem_rows, _total) = group_rows(simple);
    let mut problem_urls: HashMap<String, HashSet<String>> = HashMap::new();
    for row in &problem_rows {
        problem_urls
            .entry(row.package_id.to_ascii_lowercase())
            .or_default()
            .insert(row.installer_url.to_ascii_lowercase());
    }

    let mut newest_of: HashMap<String, String> = HashMap::new();
    for (package_lower, versions) in &all_versions {
        let mut list: Vec<String> = versions.iter().cloned().collect();
        sort_versions(&mut list);
        if let Some(newest) = list.last() {
            newest_of.insert(package_lower.clone(), newest.clone());
        }
    }

    let mut rows = Vec::new();
    for ((package_id, version), (folder, urls)) in by_folder {
        let lower = package_id.to_ascii_lowercase();
        let newest = match newest_of.get(&lower) {
            Some(value) => value.clone(),
            None => continue,
        };
        if version == newest {
            continue;
        }
        let problem = match problem_urls.get(&lower) {
            Some(set) => set,
            None => continue,
        };
        if urls.is_empty()
            || !urls
                .iter()
                .all(|u| problem.contains(&u.to_ascii_lowercase()))
        {
            continue;
        }
        rows.push(RemovalRow {
            package_id,
            version,
            folder,
            newest_version: newest,
            urls,
            reason: "all installer URLs reused across versions with different hashes".to_string(),
        });
    }
    rows.sort_by(|a, b| {
        a.package_id
            .to_ascii_lowercase()
            .cmp(&b.package_id.to_ascii_lowercase())
            .then_with(|| crate::version::compare_versions(&a.version, &b.version))
    });
    rows
}

/// SHA-256 of the file at `url`, streamed (nothing is kept on disk).
pub fn live_sha256(url: &str) -> anyhow::Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    // 15 minutes for the whole file, but give up after 60 s without data.
    let response = crate::http::get(url)
        .set("User-Agent", "pkgscout/0.1 (+live hash check)")
        .timeout(std::time::Duration::from_secs(900))
        .timeout_response(std::time::Duration::from_secs(60))
        .call()?;
    let mut reader = response.into_reader();
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 16];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect())
}

/// What the live file says about removing one old version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveVerdict {
    /// The live file is the newest version's: the old versions are broken.
    Remove,
    /// The live file is this old version's: the newest manifest is stale.
    KeepOld,
    /// The live file matches no version in the repository.
    MatchesNone,
}

/// Judge one URL: the live hash against the hashes the manifests record
/// for the newest version and for the old version proposed for removal.
pub fn live_verdict(live: &str, newest: &HashSet<String>, old: &HashSet<String>) -> LiveVerdict {
    let live = live.to_ascii_uppercase();
    if newest.contains(&live) {
        LiveVerdict::Remove
    } else if old.contains(&live) {
        LiveVerdict::KeepOld
    } else {
        LiveVerdict::MatchesNone
    }
}

/// Check removal rows against the live files. Returns (rows safe to
/// remove, rows held back with the reason). At most `limit` rows are
/// checked; the rest are held as "not checked".
pub fn verify_live(
    rows: Vec<RemovalRow>,
    entries: &[FullEntry],
    limit: Option<usize>,
) -> (Vec<RemovalRow>, Vec<RemovalRow>) {
    // Recorded hashes per (package, version, url).
    let mut recorded: HashMap<(String, String, String), HashSet<String>> = HashMap::new();
    for (package_id, version, url, sha, _folder) in entries {
        recorded
            .entry((
                package_id.to_ascii_lowercase(),
                version.clone(),
                url.to_ascii_lowercase(),
            ))
            .or_default()
            .insert(sha.to_ascii_uppercase());
    }
    let mut live_cache: HashMap<String, Result<String, String>> = HashMap::new();
    let (mut safe, mut held) = (Vec::new(), Vec::new());
    for (index, mut row) in rows.into_iter().enumerate() {
        if limit.is_some_and(|limit| index >= limit) {
            row.reason = format!("{}; live file not checked (limit reached)", row.reason);
            held.push(row);
            continue;
        }
        let package = row.package_id.to_ascii_lowercase();
        let mut problem: Option<String> = None;
        for url in &row.urls {
            let key = url.to_ascii_lowercase();
            let live = live_cache
                .entry(key.clone())
                .or_insert_with(|| {
                    eprintln!("vanity: hashing live file {url}");
                    let started = std::time::Instant::now();
                    let result = live_sha256(url).map_err(|error| error.to_string());
                    eprintln!(
                        "vanity:   {} in {:.1}s",
                        if result.is_ok() { "hashed" } else { "failed" },
                        started.elapsed().as_secs_f64()
                    );
                    result
                })
                .clone();
            let empty = HashSet::new();
            let newest = recorded
                .get(&(package.clone(), row.newest_version.clone(), key.clone()))
                .unwrap_or(&empty);
            let old = recorded
                .get(&(package.clone(), row.version.clone(), key.clone()))
                .unwrap_or(&empty);
            let verdict = match live {
                Ok(hash) => live_verdict(&hash, newest, old),
                Err(error) => {
                    problem = Some(format!("live file could not be read ({error})"));
                    break;
                }
            };
            match verdict {
                LiveVerdict::Remove => {}
                LiveVerdict::KeepOld => {
                    problem = Some(format!(
                        "keep: the live file matches this version, so the newest manifest ({}) is the stale one",
                        row.newest_version
                    ));
                    break;
                }
                LiveVerdict::MatchesNone => {
                    problem = Some(
                        "the live file matches no version; the newest manifest needs a new hash"
                            .into(),
                    );
                    break;
                }
            }
        }
        match problem {
            None => {
                row.reason = format!("{}; live file matches the newest version", row.reason);
                safe.push(row);
            }
            Some(why) => {
                row.reason = why;
                held.push(row);
            }
        }
    }
    (safe, held)
}

#[derive(Debug, Clone)]
pub struct CrossRow {
    pub url: String,
    pub packages: Vec<String>,
    pub count: usize,
}

/// Same URL used by more than one package.
pub fn cross_package_rows(entries: &[FullEntry]) -> Vec<CrossRow> {
    let mut map: HashMap<String, HashSet<String>> = HashMap::new();
    let mut display: HashMap<String, String> = HashMap::new();
    for (package_id, _v, url, _s, _f) in entries {
        let key = url.to_ascii_lowercase();
        map.entry(key.clone())
            .or_default()
            .insert(package_id.clone());
        display.entry(key).or_insert_with(|| url.clone());
    }
    let mut rows: Vec<CrossRow> = map
        .into_iter()
        .filter(|(_key, packages)| packages.len() > 1)
        .map(|(key, packages)| {
            let mut list: Vec<String> = packages.into_iter().collect();
            list.sort_by_key(|value| value.to_ascii_lowercase());
            CrossRow {
                count: list.len(),
                packages: list,
                url: display.get(&key).cloned().unwrap_or_default(),
            }
        })
        .collect();
    rows.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.url.cmp(&b.url)));
    rows
}

/// Packages with one version whose newest URLs have no version in them.
///
/// A URL is treated as version-less when it has no digit run that matches
/// the package version, and it contains a word such as `latest` or the
/// path ends in a plain file name with no digit at all. This is a risk
/// flag only; it is not proof of a problem.
pub fn unversioned_packages(entries: &[FullEntry]) -> Vec<(String, String, Vec<String>)> {
    let mut versions_of: HashMap<String, HashSet<String>> = HashMap::new();
    let mut urls_of: HashMap<String, HashSet<String>> = HashMap::new();
    let mut display_of: HashMap<String, String> = HashMap::new();
    for (package_id, version, url, _sha, _folder) in entries {
        let lower = package_id.to_ascii_lowercase();
        versions_of
            .entry(lower.clone())
            .or_default()
            .insert(version.clone());
        urls_of
            .entry(lower.clone())
            .or_default()
            .insert(url.clone());
        display_of
            .entry(lower)
            .or_insert_with(|| package_id.clone());
    }
    let risky_words = ["latest", "current", "stable", "newest"];
    let mut out = Vec::new();
    for (lower, versions) in &versions_of {
        if versions.len() != 1 {
            continue;
        }
        let version = versions.iter().next().cloned().unwrap_or_default();
        let urls: Vec<String> = urls_of
            .get(lower)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .collect();
        let mut flagged = Vec::new();
        for url in &urls {
            let lower_url = url.to_ascii_lowercase();
            let has_word = risky_words.iter().any(|w| lower_url.contains(w));
            let has_digit = url.chars().any(|c| c.is_ascii_digit());
            if has_word || !has_digit {
                flagged.push(url.clone());
            }
        }
        if !flagged.is_empty() {
            flagged.sort();
            out.push((
                display_of
                    .get(lower)
                    .cloned()
                    .unwrap_or_else(|| lower.clone()),
                version,
                flagged,
            ));
        }
    }
    out.sort_by_key(|a| a.0.to_ascii_lowercase());
    out
}

pub fn sort_versions(versions: &mut [String]) {
    versions.sort_by(|a, b| compare_versions(a, b).then_with(|| a.cmp(b)));
}

#[cfg(test)]
mod tests {
    #[test]
    fn line_fallback_pairs_hash_before_url() {
        let text = "Installers:\n- InstallerSha256: AAAA\n  InstallerUrl: https://e.com/a.exe\n  Architecture: x64\n- Architecture: arm64\n  InstallerUrl: https://e.com/b.exe\n  InstallerSha256: bbbb\n";
        assert_eq!(
            parse_installers_lines(text),
            vec![
                ("https://e.com/a.exe".to_string(), "AAAA".to_string()),
                ("https://e.com/b.exe".to_string(), "BBBB".to_string()),
            ]
        );
    }

    #[test]
    fn line_fallback_keeps_architecture_between_url_and_hash() {
        let text = "Installers:\n- InstallerUrl: https://e.com/a.exe\n  Architecture: x64\n  InstallerSha256: AAAA\n";
        assert_eq!(
            parse_installers_lines(text),
            vec![("https://e.com/a.exe".to_string(), "AAAA".to_string())]
        );
    }

    #[test]
    fn line_fallback_does_not_borrow_a_hash_from_the_next_installer() {
        let text = "Installers:\n- InstallerUrl: https://e.com/a.exe\n- InstallerUrl: https://e.com/b.exe\n  InstallerSha256: BBBB\n";
        assert_eq!(
            parse_installers_lines(text),
            vec![("https://e.com/b.exe".to_string(), "BBBB".to_string())]
        );
    }

    use super::*;

    #[test]
    fn parses_url_and_sha() {
        let text = "\
PackageIdentifier: Amazon.Games
PackageVersion: 3.0.9700.3
Installers:
- Architecture: x86
  InstallerUrl: https://download.amazongames.com/AmazonGamesSetup.exe
  InstallerSha256: B5D74AB5A63CFBEF2756E9C445B1E939E51A328F17AF301B5D7B9A8E9B1D4141
  ManifestType: installer
";
        assert_eq!(
            parse_installers(text),
            vec![(
                "https://download.amazongames.com/AmazonGamesSetup.exe".to_string(),
                "B5D74AB5A63CFBEF2756E9C445B1E939E51A328F17AF301B5D7B9A8E9B1D4141".to_string()
            )]
        );
    }

    #[test]
    fn parses_url_list() {
        let text = "\
- Architecture: x64
  InstallerUrls:
  - https://www.google.com/chrome/
  - https://dl.google.com/dl/chrome/install/googlechromestandaloneenterprise64.msi
  InstallerSha256: ABC123
";
        let pairs = parse_installers(text);
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs[0].1, "ABC123");
        assert_eq!(pairs[1].1, "ABC123");
    }

    #[test]
    fn newest_uses_winget_order_not_string_sort() {
        let mut versions = vec![
            "1.10.0".to_string(),
            "1.9.9".to_string(),
            "1.2.0".to_string(),
        ];
        sort_versions(&mut versions);
        assert_eq!(versions.last().map(String::as_str), Some("1.10.0"));
        assert_ne!(versions.last().map(String::as_str), Some("1.9.9"));
    }

    #[test]
    fn different_hash_only() {
        let url = "https://download.teamviewer.com/download/TeamViewerQS.exe";
        let entries = vec![
            (
                "TeamViewer.TeamViewer.QuickSupport".to_string(),
                "15.9.10".to_string(),
                url.to_string(),
                "AAAA".to_string(),
            ),
            (
                "TeamViewer.TeamViewer.QuickSupport".to_string(),
                "15.10.0".to_string(),
                url.to_string(),
                "BBBB".to_string(),
            ),
            (
                "Microsoft.OneDrive".to_string(),
                "1.0".to_string(),
                "https://go.microsoft.com/fwlink/?linkid=844652".to_string(),
                "CCCC".to_string(),
            ),
            (
                "Microsoft.OneDrive".to_string(),
                "2.0".to_string(),
                "https://go.microsoft.com/fwlink/?linkid=844652".to_string(),
                "CCCC".to_string(),
            ),
        ];
        let (rows, _total) = group_rows(entries);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].newest_version, "15.10.0");
        assert_eq!(rows[0].old_versions, vec!["15.9.10".to_string()]);
        assert_eq!(rows[0].distinct_sha256_count, 2);
    }

    #[test]
    fn package_ids_from_csv_text() {
        let text = "PackageIdentifier,InstallerUrl,Kind\n";
        assert!(parse_package_ids(text).is_empty());
        let text = "PackageIdentifier,InstallerUrl,Kind\nTeamViewer.TeamViewer,https://download.teamviewer.com/download/version_15x/TeamViewer_Setup.exe,different-hash\n";
        let set = parse_package_ids(text);
        assert!(set.contains("teamviewer.teamviewer"));
    }

    #[test]
    fn package_ids_skip_same_hash_rows() {
        // Old Python CSV shape: Kind is the last column.
        let text = "PackageIdentifier,InstallerUrl,Versions,VersionCount,DistinctSha256Count,Kind\nMicrosoft.OneDrive,https://go.microsoft.com/fwlink/?linkid=844652,1.0;2.0,2,1,same-hash\nTeamViewer.TeamViewer,https://download.teamviewer.com/download/TeamViewerQS.exe,15.9.10;15.10.0,2,2,different-hash\n";
        let set = parse_package_ids(text);
        assert!(!set.contains("microsoft.onedrive"));
        assert!(set.contains("teamviewer.teamviewer"));
        assert_eq!(set.len(), 1);
        // Rust CSV shape: Kind is column 9.
        let text = "PackageIdentifier,InstallerUrl,Versions,VersionCount,NewestVersion,OldVersions,OldVersionCount,DistinctSha256Count,Kind\nMicrosoft.OneDrive,https://go.microsoft.com/fwlink/?linkid=844652,1.0;2.0,2,2.0,1.0,1,1,same-hash\n";
        assert!(parse_package_ids(text).is_empty());
    }

    fn full(package_id: &str, version: &str, url: &str, sha: &str) -> FullEntry {
        (
            package_id.to_string(),
            version.to_string(),
            url.to_string(),
            sha.to_string(),
            format!("manifests/x/{}/{}", package_id.replace('.', "/"), version),
        )
    }

    #[test]
    fn removal_keeps_package_newest_and_all_problem_urls_only() {
        let shared = "https://download.teamviewer.com/download/TeamViewerQS.exe";
        let safe = "https://download.teamviewer.com/download/TeamViewerQS_15.10.0.exe";
        let entries = vec![
            full(
                "TeamViewer.TeamViewer.QuickSupport",
                "15.9.10",
                shared,
                "AAAA",
            ),
            full(
                "TeamViewer.TeamViewer.QuickSupport",
                "15.10.0",
                shared,
                "BBBB",
            ),
            full(
                "TeamViewer.TeamViewer.QuickSupport",
                "15.9.9",
                shared,
                "CCCC",
            ),
            full("Test.Mixed", "1.0", shared, "DDDD"),
            full("Test.Mixed", "2.0", shared, "EEEE"),
            full("Test.Mixed", "1.0", safe, "FFFF"),
        ];
        let rows = removal_plan(entries);
        assert_eq!(rows.len(), 2);
        // 15.9.10 and 15.9.9 share the problem URL and the package newest
        // version (15.10.0) is kept. Test.Mixed 1.0 also has a safe URL, so
        // it is not listed. The two TeamViewer folders are listed.
        assert!(
            rows.iter()
                .all(|row| row.package_id == "TeamViewer.TeamViewer.QuickSupport")
        );
        assert!(rows.iter().any(|row| row.version == "15.9.10"));
        assert!(rows.iter().any(|row| row.version == "15.9.9"));
        assert!(rows.iter().all(|row| row.newest_version == "15.10.0"));
    }

    #[test]
    fn cross_package_and_unversioned() {
        let url = "https://dl.google.com/dl/chrome/install/latest.exe";
        let entries = vec![
            full("Alpha.One", "1.0", url, "AAAA"),
            full("Beta.Two", "2.0", url, "BBBB"),
        ];
        let rows = cross_package_rows(&entries);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].count, 2);
        let risky = unversioned_packages(&entries);
        assert_eq!(risky.len(), 2);
    }

    #[test]
    fn different_hash_packages_lists_only_problem_package() {
        let url = "https://download.teamviewer.com/download/TeamViewerQS.exe";
        let entries = vec![
            (
                "TeamViewer.TeamViewer.QuickSupport".to_string(),
                "15.9.10".to_string(),
                url.to_string(),
                "AAAA".to_string(),
            ),
            (
                "TeamViewer.TeamViewer.QuickSupport".to_string(),
                "15.10.0".to_string(),
                url.to_string(),
                "BBBB".to_string(),
            ),
        ];
        let set = different_hash_packages(entries);
        assert!(set.contains("teamviewer.teamviewer.quicksupport"));
        assert_eq!(set.len(), 1);
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;

    #[test]
    fn live_hash_decides_removal() {
        let set = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<HashSet<_>>();
        assert_eq!(
            live_verdict("aa", &set(&["AA"]), &set(&["BB"])),
            LiveVerdict::Remove
        );
        assert_eq!(
            live_verdict("bb", &set(&["AA"]), &set(&["BB"])),
            LiveVerdict::KeepOld
        );
        assert_eq!(
            live_verdict("cc", &set(&["AA"]), &set(&["BB"])),
            LiveVerdict::MatchesNone
        );
    }
}

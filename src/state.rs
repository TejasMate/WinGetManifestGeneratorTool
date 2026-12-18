//! SQLite state, schema-compatible with the Python fetcher so either tool can
//! read the database the other produced.

use crate::fetch::FetchOutcome;
use crate::index::PackageRef;
use anyhow::Result;
use rusqlite::{Connection, params};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS repos (
    repo           TEXT PRIMARY KEY,
    upstream       TEXT,
    source         TEXT,
    etag           TEXT,
    digest         TEXT,
    error          TEXT,
    checked_at     TEXT,
    checked_epoch  REAL
);
CREATE TABLE IF NOT EXISTS emissions (
    package_id       TEXT,
    repo             TEXT,
    winget_version   TEXT,
    upstream_version TEXT,
    detected_at      TEXT,
    PRIMARY KEY (package_id, winget_version, upstream_version)
);
CREATE TABLE IF NOT EXISTS package_index (
    package_id     TEXT PRIMARY KEY,
    winget_version TEXT,
    github_repo    TEXT,
    manifest_path  TEXT,
    extra_source   TEXT
);
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT
);
CREATE TABLE IF NOT EXISTS vanity_packages (
    package_id TEXT PRIMARY KEY
);
CREATE TABLE IF NOT EXISTS pr_search_cache (
    repo         TEXT,
    package_lower TEXT,
    body         TEXT,
    checked_epoch REAL,
    PRIMARY KEY (repo, package_lower)
);
CREATE TABLE IF NOT EXISTS repo_versions (
    repo     TEXT PRIMARY KEY,
    versions TEXT
);
CREATE TABLE IF NOT EXISTS plan_results (
    package_id    TEXT,
    tag           TEXT,
    status        TEXT,
    item          TEXT,
    reason        TEXT,
    checked_epoch REAL,
    first_planned_epoch REAL,
    PRIMARY KEY (package_id, tag)
);
CREATE TABLE IF NOT EXISTS all_tags (
    repo          TEXT PRIMARY KEY,
    tags          TEXT,
    fetched_epoch REAL
);
CREATE TABLE IF NOT EXISTS run_stats (
    run_at TEXT,
    kind   TEXT,
    stats  TEXT
);
CREATE TABLE IF NOT EXISTS repo_info (
    repo            TEXT PRIMARY KEY,
    archived        INTEGER,
    name_with_owner TEXT,
    stars           INTEGER,
    checked_epoch   REAL
);
CREATE TABLE IF NOT EXISTS apply_runs (
    run_id      INTEGER PRIMARY KEY AUTOINCREMENT,
    plan        TEXT,
    dry_run     INTEGER,
    started_at  TEXT,
    finished_at TEXT
);
CREATE TABLE IF NOT EXISTS apply_results (
    package_id TEXT,
    version    TEXT,
    run_id     INTEGER,
    status     TEXT,
    detail     TEXT,
    pr_url     TEXT,
    updated_at TEXT,
    PRIMARY KEY (package_id, version)
);
CREATE TABLE IF NOT EXISTS merged_prs (
    number       INTEGER PRIMARY KEY,
    merged_epoch REAL,
    author       TEXT,
    title        TEXT
);
CREATE TABLE IF NOT EXISTS url_health (
    url             TEXT PRIMARY KEY,
    checked_epoch   REAL,
    last_ok_epoch   REAL,
    fail_since      REAL,
    last_fail_epoch REAL,
    failed_checks   INTEGER,
    failed_days     INTEGER,
    last_fail_day   INTEGER,
    definite        INTEGER,
    last_error      TEXT
);
CREATE TABLE IF NOT EXISTS file_cache (
    path        TEXT PRIMARY KEY,
    size        INTEGER,
    mtime_nanos INTEGER,
    entries     TEXT
);
CREATE TABLE IF NOT EXISTS removal_results (
    package_id TEXT,
    version    TEXT,
    status     TEXT,
    detail     TEXT,
    pr_url     TEXT,
    updated_at TEXT,
    PRIMARY KEY (package_id, version)
);
";

/// Bump when installer parsing changes; stale cached entries are dropped.
const FILE_CACHE_PARSER: &str = "yaml-1";

#[derive(Debug, Clone, Default)]
pub struct RepoState {
    pub upstream: Option<String>,
    pub etag: Option<String>,
    pub checked_epoch: f64,
    /// Source of the last fetch: `atom`, `tags`, ..., or the lasting
    /// states `missing` (repository gone) and `empty` (no releases/tags).
    pub source: String,
    /// Date of the newest release (epoch seconds), when known.
    pub latest_epoch: Option<f64>,
    /// All tags from the last successful fetch. Empty for rows saved before
    /// tag lists were kept; callers then fall back to `upstream`.
    pub versions: Vec<String>,
}

/// What the checks so far say about one installer URL (`dead-urls`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UrlHealth {
    pub checked_epoch: f64,
    pub last_ok_epoch: Option<f64>,
    /// Start of the current run of failures; `None` after a success.
    pub fail_since: Option<f64>,
    pub last_fail_epoch: Option<f64>,
    pub failed_checks: i64,
    /// Different days (UTC) with a failure in the current run.
    pub failed_days: i64,
    pub last_fail_day: i64,
    /// Every failure in the current run was proof (404, 410, no domain).
    pub definite: bool,
    pub last_error: String,
}

#[derive(Debug, Clone)]
pub struct Emission {
    pub package_id: String,
    pub repo: String,
    pub winget_version: String,
    pub upstream_version: String,
}

pub struct State {
    connection: Connection,
    lock_path: Option<PathBuf>,
}

impl Drop for State {
    fn drop(&mut self) {
        if let Some(path) = &self.lock_path {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Lock file path for a database: `<db>.lock`. One running tool per database.
pub fn lock_path_for(path: &Path) -> PathBuf {
    let mut text = path.as_os_str().to_os_string();
    text.push(".lock");
    PathBuf::from(text)
}

/// Is a process with this id running? Asks the system tools; when the
/// answer cannot be had, says yes so a live run is never taken over.
fn process_alive(pid: u32) -> bool {
    if pid == std::process::id() {
        return true;
    }
    #[cfg(windows)]
    let output = std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
        .output();
    #[cfg(not(windows))]
    let output = std::process::Command::new("ps")
        .args(["-p", &pid.to_string()])
        .output();
    match output {
        Ok(output) => {
            let text = String::from_utf8_lossy(&output.stdout);
            #[cfg(windows)]
            return text.contains(&format!("\"{pid}\""));
            #[cfg(not(windows))]
            return output.status.success() && text.lines().count() > 1;
        }
        Err(_) => true,
    }
}

/// A lock older than this is taken over even if its process id is in use
/// again (ids are reused after a reboot).
const STALE_LOCK_SECONDS: u64 = 24 * 3600;

/// Take the lock file. A lock left by a run that crashed (its process is
/// gone, or the lock is older than a day) is taken over with a notice.
pub fn acquire_lock(lock_path: &Path) -> Result<()> {
    use std::io::Write;
    for _attempt in 0..2 {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(lock_path)
        {
            Ok(mut file) => {
                let _ = write!(file, "{}", std::process::id());
                return Ok(());
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let holder: Option<u32> = std::fs::read_to_string(lock_path)
                    .ok()
                    .and_then(|text| text.trim().parse().ok());
                let age = std::fs::metadata(lock_path)
                    .and_then(|meta| meta.modified())
                    .ok()
                    .and_then(|time| time.elapsed().ok())
                    .map(|elapsed| elapsed.as_secs())
                    .unwrap_or(0);
                let stale = match holder {
                    Some(pid) => !process_alive(pid) || age > STALE_LOCK_SECONDS,
                    // Old lock files hold no id: only their age tells.
                    None => age > STALE_LOCK_SECONDS,
                };
                if !stale {
                    anyhow::bail!(
                        "database is locked by another run (process {}): {}. If no run is active, delete that file.",
                        holder
                            .map(|pid| pid.to_string())
                            .unwrap_or_else(|| "unknown".into()),
                        lock_path.display()
                    );
                }
                eprintln!(
                    "notice: taking over a stale lock {} (process {} is gone or the lock is over a day old)",
                    lock_path.display(),
                    holder
                        .map(|pid| pid.to_string())
                        .unwrap_or_else(|| "unknown".into())
                );
                std::fs::remove_file(lock_path)?;
            }
            Err(error) => return Err(error.into()),
        }
    }
    anyhow::bail!("could not take the lock {}", lock_path.display())
}

impl State {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let lock_path = lock_path_for(path);
        acquire_lock(&lock_path)?;
        let opened = (|| -> Result<Self> {
            let connection = Connection::open(path)?;
            connection.busy_timeout(Duration::from_secs(30))?;
            let _ = connection.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()));
            connection.execute_batch(SCHEMA)?;
            let _ =
                connection.execute("ALTER TABLE package_index ADD COLUMN extra_source TEXT", []);
            let _ = connection.execute("ALTER TABLE package_index ADD COLUMN versions TEXT", []);
            let _ = connection.execute(
                "ALTER TABLE plan_results ADD COLUMN first_planned_epoch REAL",
                [],
            );
            let _ = connection.execute("ALTER TABLE apply_results ADD COLUMN pr_state TEXT", []);
            let _ = connection.execute("ALTER TABLE repos ADD COLUMN latest_epoch REAL", []);
            let _ = connection.execute("ALTER TABLE apply_results ADD COLUMN pr_labels TEXT", []);
            let _ = connection.execute(
                "ALTER TABLE apply_results ADD COLUMN pr_checked_at TEXT",
                [],
            );
            // Parsed entries in file_cache depend on the parser; drop them
            // once when it changes so every file is read again.
            let parser: Option<String> = connection
                .query_row(
                    "SELECT value FROM meta WHERE key = 'file_cache_parser'",
                    [],
                    |row| row.get(0),
                )
                .ok();
            if parser.as_deref() != Some(FILE_CACHE_PARSER) {
                connection.execute("DELETE FROM file_cache", [])?;
                connection.execute(
                    "INSERT OR REPLACE INTO meta (key, value) VALUES ('file_cache_parser', ?)",
                    params![FILE_CACHE_PARSER],
                )?;
            }
            Ok(Self {
                connection,
                lock_path: Some(lock_path.clone()),
            })
        })();
        if opened.is_err() {
            let _ = std::fs::remove_file(&lock_path);
        }
        opened
    }

    /// Opens an existing database for reading only, without taking the lock or
    /// changing anything (no new file, no schema changes). Meant for `health`,
    /// which must work while a run holds the lock.
    pub fn open_read_only(path: &Path) -> Result<Self> {
        let connection = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        connection.busy_timeout(Duration::from_secs(5))?;
        Ok(Self {
            connection,
            lock_path: None,
        })
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        let mut statement = self
            .connection
            .prepare("SELECT value FROM meta WHERE key = ?")?;
        let mut rows = statement.query(params![key])?;
        if let Some(row) = rows.next()? {
            Ok(Some(row.get::<_, String>(0)?))
        } else {
            Ok(None)
        }
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.connection.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?, ?)",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn vanity_packages(&self) -> Result<Vec<String>> {
        let mut statement = self
            .connection
            .prepare("SELECT package_id FROM vanity_packages")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn save_vanity_packages(&self, package_ids: &[String]) -> Result<()> {
        let transaction = self.connection.unchecked_transaction()?;
        transaction.execute("DELETE FROM vanity_packages", [])?;
        {
            let mut statement = transaction
                .prepare("INSERT OR IGNORE INTO vanity_packages (package_id) VALUES (?)")?;
            for package_id in package_ids {
                statement.execute(params![package_id.to_ascii_lowercase()])?;
            }
        }
        transaction.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('vanity_built_at', datetime('now'))",
            [],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn cached_index(&self) -> Result<Vec<PackageRef>> {
        let mut statement = self.connection.prepare(
            "SELECT package_id, winget_version, github_repo, manifest_path, extra_source, versions FROM package_index",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(PackageRef {
                package_id: row.get(0)?,
                winget_version: row.get(1)?,
                github_repo: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                manifest_path: PathBuf::from(row.get::<_, String>(3)?),
                extra_source: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                versions: row
                    .get::<_, Option<String>>(5)?
                    .and_then(|text| serde_json::from_str(&text).ok())
                    .unwrap_or_default(),
            })
        })?;
        let mut packages = Vec::new();
        for row in rows {
            packages.push(row?);
        }
        Ok(packages)
    }

    /// Replace the index with this scan. Packages that left winget-pkgs are
    /// removed, and so are cached repositories and extra-source results no
    /// remaining package uses. Returns (packages removed, repos removed).
    pub fn save_index(&self, packages: &[PackageRef]) -> Result<(usize, usize)> {
        let transaction = self.connection.unchecked_transaction()?;
        let before: Vec<String> = {
            let mut statement = transaction.prepare("SELECT package_id FROM package_index")?;
            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
            rows.collect::<std::result::Result<_, _>>()?
        };
        transaction.execute("DELETE FROM package_index", [])?;
        {
            let mut statement = transaction.prepare(
                "INSERT OR REPLACE INTO package_index \
                 (package_id, winget_version, github_repo, manifest_path, extra_source, versions) VALUES (?, ?, ?, ?, ?, ?)",
            )?;
            for package in packages {
                statement.execute(params![
                    package.package_id,
                    package.winget_version,
                    package.github_repo,
                    package.manifest_path.to_string_lossy(),
                    package.extra_source,
                    serde_json::to_string(&package.versions)?
                ])?;
            }
        }
        // Count packages that disappeared (ids, case-insensitive).
        let kept: std::collections::HashSet<String> = packages
            .iter()
            .map(|package| package.package_id.to_ascii_lowercase())
            .collect();
        let removed_packages = before
            .iter()
            .filter(|id| !kept.contains(&id.to_ascii_lowercase()))
            .count();
        let removed_repos = transaction.execute(
            "DELETE FROM repos WHERE repo NOT IN \
             (SELECT DISTINCT github_repo FROM package_index WHERE github_repo <> '')",
            [],
        )?;
        transaction.execute(
            "DELETE FROM repo_versions WHERE repo NOT IN (SELECT repo FROM repos)",
            [],
        )?;
        // Extra-source cache keys look like `extra:<id lower>:<source>` and
        // `...:at`. Drop the ones whose package/source pair is gone.
        let live: std::collections::HashSet<String> = packages
            .iter()
            .filter(|package| !package.extra_source.is_empty())
            .map(|package| {
                format!(
                    "extra:{}:{}",
                    package.package_id.to_ascii_lowercase(),
                    package.extra_source
                )
            })
            .collect();
        let extra_keys: Vec<String> = {
            let mut statement =
                transaction.prepare("SELECT key FROM meta WHERE key LIKE 'extra:%'")?;
            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
            rows.collect::<std::result::Result<_, _>>()?
        };
        {
            let mut delete = transaction.prepare("DELETE FROM meta WHERE key = ?")?;
            for key in extra_keys {
                let base = key.strip_suffix(":at").unwrap_or(&key);
                if !live.contains(base) {
                    delete.execute(params![key])?;
                }
            }
        }
        transaction.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('index_built_at', datetime('now'))",
            [],
        )?;
        transaction.commit()?;
        Ok((removed_packages, removed_repos))
    }

    pub fn repo_state(&self) -> Result<HashMap<String, RepoState>> {
        let mut statement = self
            .connection
            .prepare("SELECT repo, upstream, etag, checked_epoch, COALESCE(source, ''), latest_epoch FROM repos")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                RepoState {
                    upstream: row.get(1)?,
                    etag: row.get(2)?,
                    checked_epoch: row.get::<_, Option<f64>>(3)?.unwrap_or(0.0),
                    source: row.get(4)?,
                    latest_epoch: row.get(5)?,
                    versions: Vec::new(),
                },
            ))
        })?;
        let mut state = HashMap::new();
        for row in rows {
            let (repo, value) = row?;
            state.insert(repo, value);
        }
        let mut statement = self
            .connection
            .prepare("SELECT repo, versions FROM repo_versions")?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })?;
        for row in rows {
            let (repo, versions) = row?;
            if let Some(entry) = state.get_mut(&repo) {
                entry.versions = versions
                    .and_then(|text| serde_json::from_str(&text).ok())
                    .unwrap_or_default();
            }
        }
        Ok(state)
    }

    /// Last fetch per repository: (source, error, checked_at).
    pub fn repo_fetch_info(&self) -> Result<HashMap<String, (String, String, String)>> {
        let mut statement = self.connection.prepare(
            "SELECT repo, COALESCE(source, ''), COALESCE(error, ''), COALESCE(checked_at, '') FROM repos",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                (row.get(1)?, row.get(2)?, row.get(3)?),
            ))
        })?;
        let mut map = HashMap::new();
        for row in rows {
            let (repo, info) = row?;
            map.insert(repo, info);
        }
        Ok(map)
    }

    pub fn record(&self, outcome: &FetchOutcome) -> Result<()> {
        self.connection.execute(
            "INSERT INTO repos (repo, upstream, source, etag, digest, error, checked_at, checked_epoch, latest_epoch) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) \
             ON CONFLICT(repo) DO UPDATE SET \
                upstream=COALESCE(excluded.upstream, repos.upstream), source=excluded.source, \
                etag=COALESCE(excluded.etag, repos.etag), digest=COALESCE(excluded.digest, repos.digest), \
                error=excluded.error, checked_at=excluded.checked_at, \
                latest_epoch=COALESCE(excluded.latest_epoch, repos.latest_epoch), \
                checked_epoch=CASE WHEN excluded.upstream IS NULL AND excluded.error IS NOT NULL \
                    AND excluded.source NOT IN ('missing', 'empty') \
                    THEN repos.checked_epoch ELSE excluded.checked_epoch END",
            params![
                outcome.repo,
                outcome.upstream,
                outcome.source,
                outcome.etag,
                outcome.digest,
                outcome.error,
                outcome.checked_at,
                crate::now_epoch(),
                outcome.latest_epoch
            ],
        )?;
        if !outcome.versions.is_empty() {
            self.connection.execute(
                "INSERT OR REPLACE INTO repo_versions (repo, versions) VALUES (?, ?)",
                params![outcome.repo, serde_json::to_string(&outcome.versions)?],
            )?;
        }
        Ok(())
    }

    /// Cached body plus when it was saved (epoch seconds, if known).
    pub fn pr_cached_entry(
        &self,
        repo: &str,
        package_lower: &str,
    ) -> Option<(String, Option<f64>)> {
        self.connection
            .query_row(
                "SELECT body, checked_epoch FROM pr_search_cache WHERE repo = ? AND package_lower = ?",
                params![repo, package_lower],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<f64>>(1)?)),
            )
            .ok()
    }

    /// Save parsed entries for many files in one transaction.
    pub fn file_cache_put(&self, rows: &[(String, i64, i64, String)]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let transaction = self.connection.unchecked_transaction()?;
        {
            let mut statement = transaction.prepare(
                "INSERT OR REPLACE INTO file_cache (path, size, mtime_nanos, entries) VALUES (?, ?, ?, ?)",
            )?;
            for (path, size, mtime_nanos, entries) in rows {
                statement.execute(params![path, size, mtime_nanos, entries])?;
            }
        }
        transaction.commit()?;
        Ok(())
    }

    /// Delete cache rows for files that no longer exist in the scanned set.
    pub fn file_cache_prune(&self, keep: &std::collections::HashSet<String>) -> Result<()> {
        let mut existing: Vec<String> = Vec::new();
        {
            let mut statement = self.connection.prepare("SELECT path FROM file_cache")?;
            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
            for row in rows {
                existing.push(row?);
            }
        }
        let stale: Vec<String> = existing
            .into_iter()
            .filter(|path| !keep.contains(path))
            .collect();
        if stale.is_empty() {
            return Ok(());
        }
        let transaction = self.connection.unchecked_transaction()?;
        {
            let mut statement = transaction.prepare("DELETE FROM file_cache WHERE path = ?")?;
            for path in &stale {
                statement.execute(params![path])?;
            }
        }
        transaction.commit()?;
        Ok(())
    }

    /// All saved per-file rows, keyed by path. Read on one thread before
    /// parallel work; the database itself is not thread-safe for sharing.
    pub fn file_cache_all(&self) -> HashMap<String, (i64, i64, String)> {
        let mut map = HashMap::new();
        if let Ok(mut statement) = self
            .connection
            .prepare("SELECT path, size, mtime_nanos, entries FROM file_cache")
            && let Ok(rows) = statement.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
        {
            for row in rows.flatten() {
                map.insert(row.0.clone(), (row.1, row.2, row.3));
            }
        }
        map
    }

    pub fn file_cache_count(&self) -> usize {
        self.connection
            .query_row("SELECT COUNT(*) FROM file_cache", [], |row| {
                row.get::<_, i64>(0)
            })
            .ok()
            .and_then(|value| usize::try_from(value).ok())
            .unwrap_or(0)
    }

    pub fn save_pr_body(&self, repo: &str, package_lower: &str, body: &str) {
        let _ = self.connection.execute(
            "INSERT OR REPLACE INTO pr_search_cache (repo, package_lower, body, checked_epoch) VALUES (?, ?, ?, ?)",
            params![repo, package_lower, body, crate::now_epoch()],
        );
    }

    /// Saved plan result for one package and tag: (status, item JSON,
    /// reason, checked epoch).
    pub fn plan_result(
        &self,
        package_id: &str,
        tag: &str,
    ) -> Option<(String, String, String, f64)> {
        self.connection
            .query_row(
                "SELECT status, COALESCE(item, ''), COALESCE(reason, ''), checked_epoch \
                 FROM plan_results WHERE package_id = ? AND tag = ?",
                params![package_id.to_ascii_lowercase(), tag],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .ok()
    }

    /// Save one plan result. The first time a package and tag is planned
    /// is kept across later checks, so "new since the last run" can be told.
    pub fn save_plan_result(
        &self,
        package_id: &str,
        tag: &str,
        status: &str,
        item: &str,
        reason: &str,
    ) -> Result<()> {
        let now = crate::now_epoch();
        self.connection.execute(
            "INSERT INTO plan_results (package_id, tag, status, item, reason, checked_epoch, first_planned_epoch) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, CASE WHEN ?3 = 'planned' THEN ?6 END) \
             ON CONFLICT(package_id, tag) DO UPDATE SET status=excluded.status, item=excluded.item, \
                reason=excluded.reason, checked_epoch=excluded.checked_epoch, \
                first_planned_epoch=COALESCE(plan_results.first_planned_epoch, excluded.first_planned_epoch)",
            params![package_id.to_ascii_lowercase(), tag, status, item, reason, now],
        )?;
        Ok(())
    }

    /// When this package and tag was first planned, if ever.
    pub fn first_planned(&self, package_id: &str, tag: &str) -> Option<f64> {
        self.connection
            .query_row(
                "SELECT first_planned_epoch FROM plan_results WHERE package_id = ? AND tag = ?",
                params![package_id.to_ascii_lowercase(), tag],
                |row| row.get::<_, Option<f64>>(0),
            )
            .ok()
            .flatten()
    }

    /// Every stored tag list, by repository (lower case).
    pub fn all_tags(&self) -> HashMap<String, Vec<String>> {
        let mut map = HashMap::new();
        if let Ok(mut statement) = self.connection.prepare("SELECT repo, tags FROM all_tags")
            && let Ok(rows) = statement.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
        {
            for (repo, text) in rows.flatten() {
                if let Ok(tags) = serde_json::from_str::<Vec<String>>(&text)
                    && !tags.is_empty()
                {
                    map.insert(repo, tags);
                }
            }
        }
        map
    }

    pub fn save_all_tags(&self, repo: &str, tags: &[String]) -> Result<()> {
        self.connection.execute(
            "INSERT OR REPLACE INTO all_tags (repo, tags, fetched_epoch) VALUES (?, ?, ?)",
            params![
                repo.to_ascii_lowercase(),
                serde_json::to_string(tags)?,
                crate::now_epoch()
            ],
        )?;
        Ok(())
    }

    /// GitHub repositories of indexed packages whose full tag list is
    /// missing or older than `max_age` seconds: never fetched first, then
    /// oldest.
    pub fn all_tags_due(&self, max_age: f64) -> Result<Vec<String>> {
        let oldest = crate::now_epoch() - max_age;
        let mut statement = self.connection.prepare(
            "SELECT p.repo FROM (SELECT DISTINCT lower(github_repo) AS repo FROM package_index WHERE github_repo <> '') p \
             LEFT JOIN all_tags t ON t.repo = p.repo \
             WHERE t.fetched_epoch IS NULL OR t.fetched_epoch < ? \
             ORDER BY COALESCE(t.fetched_epoch, 0), p.repo",
        )?;
        let rows = statement.query_map(params![oldest], |row| row.get::<_, String>(0))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Save one run's numbers (`kind` is sweep or plan).
    pub fn record_run(&self, kind: &str, stats: &serde_json::Value) -> Result<()> {
        self.connection.execute(
            "INSERT INTO run_stats (run_at, kind, stats) VALUES (?, ?, ?)",
            params![crate::now_iso(), kind, stats.to_string()],
        )?;
        Ok(())
    }

    /// The last `count` runs of a kind, oldest first: (run_at, stats).
    pub fn recent_runs(&self, kind: &str, count: usize) -> Vec<(String, serde_json::Value)> {
        let mut out = Vec::new();
        if let Ok(mut statement) = self.connection.prepare(
            "SELECT run_at, stats FROM run_stats WHERE kind = ? ORDER BY rowid DESC LIMIT ?",
        ) && let Ok(rows) = statement.query_map(params![kind, count as i64], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        }) {
            for (at, text) in rows.flatten() {
                out.push((at, serde_json::from_str(&text).unwrap_or_default()));
            }
        }
        out.reverse();
        out
    }

    /// Saved repository info younger than `max_age` seconds, by repo.
    pub fn repo_infos(&self, max_age: f64) -> HashMap<String, crate::repoinfo::RepoInfo> {
        let mut map = HashMap::new();
        let oldest = crate::now_epoch() - max_age;
        if let Ok(mut statement) = self.connection.prepare(
            "SELECT repo, archived, COALESCE(name_with_owner, ''), COALESCE(stars, 0) FROM repo_info WHERE checked_epoch >= ?",
        ) && let Ok(rows) = statement.query_map(params![oldest], |row| {
            Ok((
                row.get::<_, String>(0)?,
                crate::repoinfo::RepoInfo {
                    archived: row.get::<_, i64>(1)? != 0,
                    name_with_owner: row.get(2)?,
                    stars: row.get::<_, i64>(3)? as u64,
                },
            ))
        }) {
            for (repo, info) in rows.flatten() {
                map.insert(repo, info);
            }
        }
        map
    }

    pub fn save_repo_info(&self, repo: &str, info: &crate::repoinfo::RepoInfo) -> Result<()> {
        self.connection.execute(
            "INSERT OR REPLACE INTO repo_info (repo, archived, name_with_owner, stars, checked_epoch) VALUES (?, ?, ?, ?, ?)",
            params![repo.to_ascii_lowercase(), info.archived as i64, info.name_with_owner, info.stars as i64, crate::now_epoch()],
        )?;
        Ok(())
    }

    /// Merge time of the newest stored PR (`coverage`).
    pub fn newest_merged_epoch(&self) -> Option<f64> {
        self.connection
            .query_row("SELECT MAX(merged_epoch) FROM merged_prs", [], |row| {
                row.get::<_, Option<f64>>(0)
            })
            .ok()
            .flatten()
    }

    /// Store merged PRs; returns how many were new.
    pub fn save_merged_prs(&self, prs: &[crate::coverage::MergedPr]) -> Result<usize> {
        let transaction = self.connection.unchecked_transaction()?;
        let mut added = 0;
        {
            let mut statement = transaction.prepare(
                "INSERT OR IGNORE INTO merged_prs (number, merged_epoch, author, title) VALUES (?1, ?2, ?3, ?4)",
            )?;
            for pr in prs {
                added += statement.execute(params![
                    pr.number as i64,
                    pr.merged_epoch,
                    pr.author,
                    pr.title
                ])?;
            }
        }
        transaction.commit()?;
        Ok(added)
    }

    pub fn prune_merged_prs(&self, older_than: f64) -> Result<()> {
        self.connection.execute(
            "DELETE FROM merged_prs WHERE merged_epoch < ?",
            params![older_than],
        )?;
        Ok(())
    }

    pub fn merged_prs(&self) -> Vec<crate::coverage::MergedPr> {
        let Ok(mut statement) =
            self.connection.prepare("SELECT number, merged_epoch, COALESCE(author, ''), COALESCE(title, '') FROM merged_prs")
        else {
            return Vec::new();
        };
        statement
            .query_map([], |row| {
                Ok(crate::coverage::MergedPr {
                    number: row.get::<_, i64>(0)? as u64,
                    merged_epoch: row.get(1)?,
                    author: row.get(2)?,
                    title: row.get(3)?,
                })
            })
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    }

    pub fn url_health_all(&self) -> HashMap<String, UrlHealth> {
        let mut out = HashMap::new();
        let Ok(mut statement) = self.connection.prepare(
            "SELECT url, checked_epoch, last_ok_epoch, fail_since, last_fail_epoch, failed_checks, \
             failed_days, last_fail_day, definite, COALESCE(last_error, '') FROM url_health",
        ) else {
            return out;
        };
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                UrlHealth {
                    checked_epoch: row.get::<_, Option<f64>>(1)?.unwrap_or(0.0),
                    last_ok_epoch: row.get(2)?,
                    fail_since: row.get(3)?,
                    last_fail_epoch: row.get(4)?,
                    failed_checks: row.get::<_, Option<i64>>(5)?.unwrap_or(0),
                    failed_days: row.get::<_, Option<i64>>(6)?.unwrap_or(0),
                    last_fail_day: row.get::<_, Option<i64>>(7)?.unwrap_or(0),
                    definite: row.get::<_, Option<i64>>(8)?.unwrap_or(1) != 0,
                    last_error: row.get(9)?,
                },
            ))
        });
        if let Ok(rows) = rows {
            for (url, health) in rows.flatten() {
                out.insert(url, health);
            }
        }
        out
    }

    pub fn save_url_health(&self, rows: &[(String, UrlHealth)]) -> Result<()> {
        let transaction = self.connection.unchecked_transaction()?;
        {
            let mut statement = transaction.prepare(
                "INSERT OR REPLACE INTO url_health (url, checked_epoch, last_ok_epoch, fail_since, \
                 last_fail_epoch, failed_checks, failed_days, last_fail_day, definite, last_error) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            )?;
            for (url, health) in rows {
                statement.execute(params![
                    url,
                    health.checked_epoch,
                    health.last_ok_epoch,
                    health.fail_since,
                    health.last_fail_epoch,
                    health.failed_checks,
                    health.failed_days,
                    health.last_fail_day,
                    i64::from(health.definite),
                    health.last_error
                ])?;
            }
        }
        transaction.commit()?;
        Ok(())
    }

    /// Drop URLs no manifest uses any more.
    pub fn prune_url_health(&self, keep: &std::collections::HashSet<String>) -> Result<usize> {
        let known: Vec<String> = self.url_health_all().into_keys().collect();
        let gone: Vec<&String> = known.iter().filter(|url| !keep.contains(*url)).collect();
        let transaction = self.connection.unchecked_transaction()?;
        for url in &gone {
            transaction.execute("DELETE FROM url_health WHERE url = ?", params![url])?;
        }
        transaction.commit()?;
        Ok(gone.len())
    }

    pub fn start_apply_run(&self, plan: &str, dry_run: bool) -> Result<i64> {
        self.connection.execute(
            "INSERT INTO apply_runs (plan, dry_run, started_at) VALUES (?, ?, ?)",
            params![plan, dry_run as i64, crate::now_iso()],
        )?;
        Ok(self.connection.last_insert_rowid())
    }

    pub fn finish_apply_run(&self, run_id: i64) -> Result<()> {
        self.connection.execute(
            "UPDATE apply_runs SET finished_at = ? WHERE run_id = ?",
            params![crate::now_iso(), run_id],
        )?;
        Ok(())
    }

    /// Saved status and detail of one package version, if any.
    pub fn apply_result_detail(&self, package_id: &str, version: &str) -> Option<(String, String)> {
        self.connection
            .query_row(
                "SELECT status, COALESCE(detail, '') FROM apply_results WHERE package_id = ? AND version = ?",
                params![package_id.to_ascii_lowercase(), version],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .ok()
    }

    /// Saved status and PR link of one package version, if any.
    pub fn apply_result(
        &self,
        package_id: &str,
        version: &str,
    ) -> Option<(String, Option<String>)> {
        self.connection
            .query_row(
                "SELECT status, pr_url FROM apply_results WHERE package_id = ? AND version = ?",
                params![package_id.to_ascii_lowercase(), version],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
            )
            .ok()
    }

    /// Save one result at once, so an interrupted run loses nothing.
    pub fn set_apply_result(
        &self,
        run_id: i64,
        package_id: &str,
        version: &str,
        status: &str,
        detail: &str,
        pr_url: Option<&str>,
    ) -> Result<()> {
        self.connection.execute(
            "INSERT INTO apply_results (package_id, version, run_id, status, detail, pr_url, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
             ON CONFLICT(package_id, version) DO UPDATE SET run_id=excluded.run_id, status=excluded.status, \
                detail=excluded.detail, pr_url=COALESCE(excluded.pr_url, apply_results.pr_url), \
                updated_at=excluded.updated_at",
            params![
                package_id.to_ascii_lowercase(),
                version,
                run_id,
                status,
                detail,
                pr_url,
                crate::now_iso()
            ],
        )?;
        Ok(())
    }

    /// All results, newest first: (package, version, status, detail, pr_url, updated_at).
    pub fn apply_results(&self) -> Result<Vec<[String; 6]>> {
        let mut statement = self.connection.prepare(
            "SELECT package_id, version, status, COALESCE(detail, ''), COALESCE(pr_url, ''), updated_at \
             FROM apply_results ORDER BY updated_at DESC",
        )?;
        let rows = statement.query_map([], |row| {
            Ok([
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ])
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Submitted items with a PR link: (package, version, pr_url).
    pub fn submitted_prs(&self) -> Result<Vec<(String, String, String)>> {
        let mut statement = self.connection.prepare(
            "SELECT package_id, version, pr_url FROM apply_results \
             WHERE pr_url IS NOT NULL AND pr_url <> '' ORDER BY updated_at DESC",
        )?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn set_pr_state(
        &self,
        package_id: &str,
        version: &str,
        pr_state: &str,
        labels: &str,
    ) -> Result<()> {
        self.connection.execute(
            "UPDATE apply_results SET pr_state = ?, pr_labels = ?, pr_checked_at = ? \
             WHERE package_id = ? AND version = ?",
            params![
                pr_state,
                labels,
                crate::now_iso(),
                package_id.to_ascii_lowercase(),
                version
            ],
        )?;
        Ok(())
    }

    /// Saved removal status and PR link of one dead package version, if any.
    pub fn removal_result(
        &self,
        package_id: &str,
        version: &str,
    ) -> Option<(String, Option<String>)> {
        self.connection
            .query_row(
                "SELECT status, pr_url FROM removal_results WHERE package_id = ? AND version = ?",
                params![package_id.to_ascii_lowercase(), version],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
            )
            .ok()
    }

    pub fn set_removal_result(
        &self,
        package_id: &str,
        version: &str,
        status: &str,
        detail: &str,
        pr_url: Option<&str>,
    ) -> Result<()> {
        self.connection.execute(
            "INSERT INTO removal_results (package_id, version, status, detail, pr_url, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
             ON CONFLICT(package_id, version) DO UPDATE SET status=excluded.status, \
                detail=excluded.detail, pr_url=COALESCE(excluded.pr_url, removal_results.pr_url), \
                updated_at=excluded.updated_at",
            params![
                package_id.to_ascii_lowercase(),
                version,
                status,
                detail,
                pr_url,
                crate::now_iso()
            ],
        )?;
        Ok(())
    }

    pub fn removal_results(&self) -> Result<Vec<[String; 5]>> {
        let mut statement = self.connection.prepare(
            "SELECT package_id, version, status, COALESCE(detail, ''), COALESCE(pr_url, ''), updated_at \
             FROM removal_results ORDER BY updated_at DESC",
        )?;
        let rows = statement.query_map([], |row| {
            let url: String = row.get(4)?;
            let at: String = row.get(5)?;
            let detail: String = row.get(3)?;
            let combined_detail = if url.is_empty() {
                detail
            } else if detail.is_empty() {
                url
            } else {
                format!("{url} ({detail})")
            };
            Ok([row.get(0)?, row.get(1)?, row.get(2)?, combined_detail, at])
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// When each (lower-case package id, upstream version) was first seen
    /// behind upstream, as ISO text (sorts by time).
    pub fn emission_times(&self) -> HashMap<(String, String), String> {
        let mut map = HashMap::new();
        if let Ok(mut statement) = self
            .connection
            .prepare("SELECT package_id, upstream_version, MIN(detected_at) FROM emissions GROUP BY package_id, upstream_version")
            && let Ok(rows) = statement.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
            })
        {
            for (package_id, version, at) in rows.flatten() {
                map.insert((package_id.to_ascii_lowercase(), version), at);
            }
        }
        map
    }

    pub fn record_emissions(&self, emissions: &[Emission]) -> Result<usize> {
        let transaction = self.connection.unchecked_transaction()?;
        let mut inserted = 0usize;
        {
            let mut statement = transaction.prepare(
                "INSERT OR IGNORE INTO emissions \
                 (package_id, repo, winget_version, upstream_version, detected_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for emission in emissions {
                inserted += statement.execute(params![
                    emission.package_id,
                    emission.repo,
                    emission.winget_version,
                    emission.upstream_version,
                    crate::now_iso()
                ])?;
            }
        }
        transaction.commit()?;
        Ok(inserted)
    }
}

#[cfg(test)]
mod index_cleanup_tests {
    use super::*;

    fn package(id: &str, repo: &str, extra: &str) -> PackageRef {
        PackageRef {
            package_id: id.to_string(),
            winget_version: "1.0".to_string(),
            github_repo: repo.to_string(),
            manifest_path: PathBuf::from("x"),
            extra_source: extra.to_string(),
            versions: vec!["1.0".to_string()],
        }
    }

    #[test]
    fn rebuild_removes_gone_packages_repos_and_extra_cache() {
        let dir = std::env::temp_dir().join(format!("wt-index-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("index.db");
        let _ = std::fs::remove_file(&db);
        let state = State::open(&db).unwrap();
        state
            .save_index(&[
                package("A.App", "a/app", ""),
                package("B.Gone", "b/gone", ""),
                package("C.Lab", "", "gitlab:https://gitlab.com/c/lab/x.exe"),
            ])
            .unwrap();
        for repo in ["a/app", "b/gone"] {
            let mut outcome = crate::fetch::FetchOutcome::new_for_test(repo);
            outcome.upstream = Some("2.0".to_string());
            outcome.versions = vec!["v2.0".to_string()];
            state.record(&outcome).unwrap();
        }
        state
            .set_meta("extra:c.lab:gitlab:https://gitlab.com/c/lab/x.exe", "2.0")
            .unwrap();
        state
            .set_meta("extra:c.lab:gitlab:https://gitlab.com/c/lab/x.exe:at", "1")
            .unwrap();

        // Next scan: B and C left winget-pkgs, D is new.
        let (packages, repos) = state
            .save_index(&[package("A.App", "a/app", ""), package("D.New", "", "")])
            .unwrap();
        assert_eq!((packages, repos), (2, 1));
        assert_eq!(state.cached_index().unwrap().len(), 2);
        let repo_state = state.repo_state().unwrap();
        assert!(repo_state.contains_key("a/app") && !repo_state.contains_key("b/gone"));
        assert!(
            state
                .get_meta("extra:c.lab:gitlab:https://gitlab.com/c/lab/x.exe")
                .unwrap()
                .is_none()
        );
        drop(state);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod lock_tests {
    use super::*;

    #[test]
    fn stale_lock_is_taken_over_and_live_lock_is_kept() {
        let dir = std::env::temp_dir().join(format!("wt-lock-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let lock = dir.join("x.db.lock");
        // A process id that does not exist: taken over.
        std::fs::write(&lock, "4294967290").unwrap();
        acquire_lock(&lock).unwrap();
        assert_eq!(
            std::fs::read_to_string(&lock).unwrap(),
            std::process::id().to_string()
        );
        // Held by this (live) process: refused.
        assert!(acquire_lock(&lock).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_only_open_works_while_the_lock_is_held_and_never_creates_a_database() {
        let dir = std::env::temp_dir().join(format!("wt-readonly-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("state.db");
        // No database: an error, and no file is created.
        assert!(State::open_read_only(&db).is_err());
        assert!(!db.exists());
        // A run holds the lock; health can still read.
        let run = State::open(&db).unwrap();
        run.set_meta("index_commit", "abc").unwrap();
        assert!(lock_path_for(&db).exists());
        let reader = State::open_read_only(&db).unwrap();
        assert_eq!(
            reader.get_meta("index_commit").unwrap().as_deref(),
            Some("abc")
        );
        // Reading does not drop the run's lock.
        drop(reader);
        assert!(lock_path_for(&db).exists());
        drop(run);
        assert!(!lock_path_for(&db).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

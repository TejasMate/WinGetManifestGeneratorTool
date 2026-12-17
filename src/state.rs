//! SQLite state, schema-compatible with the Python fetcher so either tool can
//! read the database the other produced.

use crate::fetch::FetchOutcome;
use crate::index::PackageRef;
use anyhow::Result;
use rusqlite::{params, Connection};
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
CREATE TABLE IF NOT EXISTS file_cache (
    path        TEXT PRIMARY KEY,
    size        INTEGER,
    mtime_nanos INTEGER,
    entries     TEXT
);
";

/// Bump when installer parsing changes; stale cached entries are dropped.
const FILE_CACHE_PARSER: &str = "yaml-1";

#[derive(Debug, Clone, Default)]
pub struct RepoState {
    pub upstream: Option<String>,
    pub etag: Option<String>,
    pub checked_epoch: f64,
    /// All tags from the last successful fetch. Empty for rows saved before
    /// tag lists were kept; callers then fall back to `upstream`.
    pub versions: Vec<String>,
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

impl State {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let lock_path = lock_path_for(path);
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&lock_path) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                anyhow::bail!(
                    "database is locked by another run: {} exists. If no run is active, delete that file.",
                    lock_path.display()
                );
            }
            Err(error) => return Err(error.into()),
        }
        let opened = (|| -> Result<Self> {
            let connection = Connection::open(path)?;
            connection.busy_timeout(Duration::from_secs(30))?;
            let _ = connection.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()));
            connection.execute_batch(SCHEMA)?;
            let _ = connection.execute("ALTER TABLE package_index ADD COLUMN extra_source TEXT", []);
            // Parsed entries in file_cache depend on the parser; drop them
            // once when it changes so every file is read again.
            let parser: Option<String> = connection
                .query_row("SELECT value FROM meta WHERE key = 'file_cache_parser'", [], |row| row.get(0))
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
            "SELECT package_id, winget_version, github_repo, manifest_path, extra_source FROM package_index",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(PackageRef {
                package_id: row.get(0)?,
                winget_version: row.get(1)?,
                github_repo: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                manifest_path: PathBuf::from(row.get::<_, String>(3)?),
                extra_source: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
            })
        })?;
        let mut packages = Vec::new();
        for row in rows {
            packages.push(row?);
        }
        Ok(packages)
    }

    pub fn save_index(&self, packages: &[PackageRef]) -> Result<()> {
        let transaction = self.connection.unchecked_transaction()?;
        {
            let mut statement = transaction.prepare(
                "INSERT OR REPLACE INTO package_index \
                 (package_id, winget_version, github_repo, manifest_path, extra_source) VALUES (?, ?, ?, ?, ?)",
            )?;
            for package in packages {
                statement.execute(params![
                    package.package_id,
                    package.winget_version,
                    package.github_repo,
                    package.manifest_path.to_string_lossy(),
                    package.extra_source
                ])?;
            }
        }
        transaction.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('index_built_at', datetime('now'))",
            [],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn repo_state(&self) -> Result<HashMap<String, RepoState>> {
        let mut statement = self
            .connection
            .prepare("SELECT repo, upstream, etag, checked_epoch FROM repos")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                RepoState {
                    upstream: row.get(1)?,
                    etag: row.get(2)?,
                    checked_epoch: row.get::<_, Option<f64>>(3)?.unwrap_or(0.0),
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
            Ok((row.get::<_, String>(0)?, (row.get(1)?, row.get(2)?, row.get(3)?)))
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
            "INSERT INTO repos (repo, upstream, source, etag, digest, error, checked_at, checked_epoch) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
             ON CONFLICT(repo) DO UPDATE SET \
                upstream=COALESCE(excluded.upstream, repos.upstream), source=excluded.source, \
                etag=COALESCE(excluded.etag, repos.etag), digest=COALESCE(excluded.digest, repos.digest), \
                error=excluded.error, checked_at=excluded.checked_at, \
                checked_epoch=CASE WHEN excluded.upstream IS NULL AND excluded.error IS NOT NULL \
                    THEN repos.checked_epoch ELSE excluded.checked_epoch END",
            params![
                outcome.repo,
                outcome.upstream,
                outcome.source,
                outcome.etag,
                outcome.digest,
                outcome.error,
                outcome.checked_at,
                crate::now_epoch()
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
    pub fn pr_cached_entry(&self, repo: &str, package_lower: &str) -> Option<(String, Option<f64>)> {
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
            let mut statement =
                transaction.prepare("DELETE FROM file_cache WHERE path = ?")?;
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
        if let Ok(mut statement) =
            self.connection.prepare("SELECT path, size, mtime_nanos, entries FROM file_cache")
        {
            if let Ok(rows) = statement.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                ))
            }) {
                for row in rows.flatten() {
                    map.insert(row.0.clone(), (row.1, row.2, row.3));
                }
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

    /// Saved status and PR link of one package version, if any.
    pub fn apply_result(&self, package_id: &str, version: &str) -> Option<(String, Option<String>)> {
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
            Ok([row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?])
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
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

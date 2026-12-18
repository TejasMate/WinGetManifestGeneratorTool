//! Zero-quota upstream fetchers: the public releases Atom feed served by
//! github.com, with `git ls-remote --tags` as fallback.

use crate::version::max_version;
use rayon::prelude::*;
use regex::Regex;
use sha2::{Digest, Sha256};
use std::sync::{OnceLock, mpsc};
use std::time::Duration;

const USER_AGENT: &str = "pkgscout/0.1 (+zero-quota upstream fetcher)";

#[derive(Debug, Clone)]
pub struct FetchOutcome {
    pub repo: String,
    pub upstream: Option<String>,
    pub source: String,
    pub etag: Option<String>,
    pub digest: Option<String>,
    pub error: Option<String>,
    pub checked_at: String,
    /// Every tag seen this run (feed entries or git tags). Empty when the
    /// feed answered 304 or the fetch failed; the stored list is kept then.
    pub versions: Vec<String>,
    /// Date of the newest release in the feed (epoch seconds), when read.
    pub latest_epoch: Option<f64>,
}

impl FetchOutcome {
    #[cfg(test)]
    pub fn new_for_test(repo: &str) -> Self {
        Self::new(repo)
    }

    fn new(repo: &str) -> Self {
        Self {
            repo: repo.to_string(),
            upstream: None,
            source: "none".to_string(),
            etag: None,
            digest: None,
            error: None,
            checked_at: crate::now_iso(),
            versions: Vec::new(),
            latest_epoch: None,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum AtomStatus {
    Ok,
    NotModified,
    Missing,
    Failed(String),
}

fn entry_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)<entry>(.*?)</entry>").expect("entry regex"))
}

fn tag_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"href="[^"]*?/releases/tag/([^"]+)""#).expect("tag regex"))
}

fn title_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?s)<title>(?:<!\[CDATA\[)?\s*(.*?)\s*(?:\]\]>)?</title>")
            .expect("title regex")
    })
}

pub fn parse_atom_versions(xml: &str) -> Vec<String> {
    let mut versions = Vec::new();
    for entry in entry_regex().captures_iter(xml) {
        let block = &entry[1];
        if let Some(captures) = tag_regex().captures(block) {
            let raw = &captures[1];
            let cleaned = raw
                .split(['?', '#'])
                .next()
                .unwrap_or(raw)
                .trim_end_matches('/')
                .replace("%2B", "+");
            if !cleaned.is_empty() {
                versions.push(cleaned);
                continue;
            }
        }
        if let Some(captures) = title_regex().captures(block) {
            let title = captures[1].trim().replace("%2B", "+");
            if !title.is_empty() {
                versions.push(title);
            }
        }
    }
    versions
}

/// Diagnostics helper for `pkgscout probe`.
pub fn probe_atom(repo: &str) -> (AtomStatus, Vec<String>, Option<String>) {
    let (status, versions, etag, _latest) = fetch_atom(repo, None);
    (status, versions, etag)
}

/// Newest `<updated>` time among the feed entries, as epoch seconds.
pub fn parse_atom_latest(xml: &str) -> Option<f64> {
    let re = Regex::new(r"(?s)<entry>.*?<updated>([^<]+)</updated>").ok()?;
    re.captures_iter(xml)
        .filter_map(|captures| {
            let text = captures[1].trim();
            let text = text.get(..19).unwrap_or(text);
            chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S")
                .ok()
                .map(|time| time.and_utc().timestamp() as f64)
        })
        .reduce(f64::max)
}

type AtomResult = (AtomStatus, Vec<String>, Option<String>, Option<f64>);

fn fetch_atom(repo: &str, etag: Option<&str>) -> AtomResult {
    let url = format!("https://github.com/{repo}/releases.atom");
    let mut last_error = String::new();

    for attempt in 0..3u32 {
        let mut request = crate::http::get(&url)
            .set("User-Agent", USER_AGENT)
            .set(
                "Accept",
                "application/atom+xml, application/xml;q=0.9, */*;q=0.8",
            )
            .timeout(Duration::from_secs(20));
        if let Some(etag) = etag {
            request = request.set("If-None-Match", etag);
        }

        match request.call() {
            Ok(response) => {
                // Only 4xx/5xx become errors (crate::http), so a 304 arrives
                // here as an empty response and is detected by status.
                if response.status() == 304 {
                    return (AtomStatus::NotModified, Vec::new(), None, None);
                }
                if response.status() == 404 {
                    return (AtomStatus::Missing, Vec::new(), None, None);
                }
                let new_etag = response.header("ETag").map(|value| value.to_string());
                let body = response.into_string().unwrap_or_default();
                if std::env::var_os("PKGSCOUT_DEBUG").is_some() {
                    eprintln!(
                        "  {repo}: {} bytes: {:?}",
                        body.len(),
                        body.chars().take(60).collect::<String>()
                    );
                }
                return (
                    AtomStatus::Ok,
                    parse_atom_versions(&body),
                    new_etag,
                    parse_atom_latest(&body),
                );
            }
            Err(crate::http::Error::Status(304, _)) => {
                return (AtomStatus::NotModified, Vec::new(), None, None);
            }
            Err(crate::http::Error::Status(404, _)) => {
                return (AtomStatus::Missing, Vec::new(), None, None);
            }
            Err(error) => {
                last_error = error.to_string();
                // A 4xx other than 429 will not pass by waiting.
                if matches!(&error, crate::http::Error::Status(code, _) if *code != 429 && (400..500).contains(code))
                {
                    break;
                }
                if attempt < 2 {
                    std::thread::sleep(atom_retry_delay(&error, attempt));
                }
            }
        }
    }

    (AtomStatus::Failed(last_error), Vec::new(), None, None)
}

/// Wait before the next feed attempt: the server's `Retry-After` (seconds)
/// when it sent one, capped at 30 s, else 0.5 s, 1 s, 1.5 s.
fn atom_retry_delay(error: &crate::http::Error, attempt: u32) -> Duration {
    if let crate::http::Error::Status(_, head) = error
        && let Some(seconds) = head
            .header("Retry-After")
            .and_then(|v| v.trim().parse::<u64>().ok())
    {
        return Duration::from_secs(seconds.clamp(1, 30));
    }
    Duration::from_millis(500 * u64::from(attempt + 1))
}

pub fn fetch_tags(repo: &str) -> (Vec<String>, Option<String>) {
    let url = format!("https://github.com/{repo}");
    // Single attempt: drop the second git ls-remote retry to save time.
    let mut command = std::process::Command::new("git");
    command.env("GIT_TERMINAL_PROMPT", "0").args([
        "-c",
        "credential.interactive=false",
        "-c",
        "http.lowSpeedLimit=1",
        "-c",
        "http.lowSpeedTime=10",
        "ls-remote",
        "--tags",
        "--refs",
        &url,
    ]);
    let output = crate::run_with_timeout(&mut command, Duration::from_secs(20));
    match output {
        Ok(output) if output.status.success() => {
            let text = String::from_utf8_lossy(&output.stdout);
            let tags = text
                .lines()
                .filter_map(|line| line.split('\t').nth(1))
                .filter_map(|reference| reference.strip_prefix("refs/tags/"))
                .map(|tag| tag.replace("%2B", "+"))
                .filter(|tag| tag.chars().any(|c| c.is_ascii_digit()))
                .collect();
            (tags, None)
        }
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let message = stderr
                .trim()
                .lines()
                .last()
                .unwrap_or("git ls-remote failed")
                .to_string();
            (Vec::new(), Some(message))
        }
        Err(error) => (Vec::new(), Some(error.to_string())),
    }
}

fn digest_of(versions: &[String]) -> String {
    let mut sorted = versions.to_vec();
    sorted.sort();
    let mut hasher = Sha256::new();
    hasher.update(sorted.join("\n").as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn fetch_repo(
    repo: &str,
    etag: Option<&str>,
    prefer_atom: bool,
    cached_upstream: Option<&str>,
) -> FetchOutcome {
    let mut outcome = FetchOutcome::new(repo);

    if !prefer_atom {
        let (tags, error) = fetch_tags(repo);
        if let Some(best) = max_version(tags.iter().map(String::as_str)) {
            outcome.upstream = Some(best);
            outcome.source = "tags".to_string();
            outcome.digest = Some(digest_of(&tags));
            outcome.versions = tags;
        } else {
            outcome.error = error.or_else(|| Some("no tags".to_string()));
        }
        return outcome;
    }

    let (mut status, mut versions, mut new_etag, mut latest) = fetch_atom(repo, etag);
    if status == AtomStatus::NotModified {
        if let Some(cached) = cached_upstream {
            outcome.upstream = Some(cached.to_string());
            outcome.source = "atom-cached".to_string();
            outcome.etag = etag.map(str::to_string);
            return outcome;
        }
        // 304 but nothing on record: revalidate without the validator.
        let revalidated = fetch_atom(repo, None);
        status = revalidated.0;
        versions = revalidated.1;
        new_etag = revalidated.2;
        latest = revalidated.3;
        if status == AtomStatus::NotModified {
            outcome.source = "atom-cached".to_string();
            outcome.etag = etag.map(str::to_string);
            return outcome;
        }
    }

    if let Some(best) = max_version(versions.iter().map(String::as_str)) {
        outcome.upstream = Some(best);
        outcome.source = "atom".to_string();
        outcome.etag = new_etag;
        outcome.digest = Some(digest_of(&versions));
        outcome.versions = versions;
        outcome.latest_epoch = latest;
        return outcome;
    }

    if std::env::var_os("PKGSCOUT_DEBUG").is_some() {
        eprintln!("  {repo}: feed status {status:?} (etag was {etag:?})");
    }

    // Empty feed (tags-only project) or missing feed: fall back to the git protocol.
    let (tags, tag_error) = fetch_tags(repo);
    if let Some(best) = max_version(tags.iter().map(String::as_str)) {
        outcome.upstream = Some(best);
        outcome.source = "tags".to_string();
        outcome.etag = new_etag;
        outcome.digest = Some(digest_of(&tags));
        outcome.versions = tags;
        return outcome;
    }

    outcome.etag = new_etag;
    let feed_missing = status == AtomStatus::Missing;
    let error = match (tag_error, status) {
        (Some(error), _) => error,
        (None, AtomStatus::Missing) => "no releases or tags".to_string(),
        (None, AtomStatus::Failed(error)) => error,
        _ => "no releases or tags".to_string(),
    };
    // Known, lasting states are not failures: the repository is gone
    // (deleted, renamed or private), or it has no releases and no tags.
    outcome.source = permanent_state(&error, feed_missing)
        .unwrap_or("none")
        .to_string();
    outcome.error = Some(error);
    outcome
}

/// `missing` for a repository that no longer exists, `empty` for one with
/// no releases or tags; `None` for a failure that may pass (network etc.).
pub fn permanent_state(error: &str, feed_missing: bool) -> Option<&'static str> {
    let lower = error.to_ascii_lowercase();
    if feed_missing && (lower.contains("not found") || lower.contains("unable to get password")) {
        Some("missing")
    } else if lower == "no releases or tags" || lower == "no tags" {
        Some("empty")
    } else {
        None
    }
}

/// How long to wait before checking a repository again, in seconds.
///
/// Repositories that released recently are checked every `ttl_hours`;
/// quieter ones less often (two times after 30 days without a release,
/// fourteen times after 180 days: 12 h, 24 h, 7 days by default). Each
/// repository also gets a fixed offset of up to 25% either way from its
/// name, so rechecks spread over runs instead of all coming due together.
pub fn recheck_seconds(repo: &str, latest_epoch: Option<f64>, ttl_hours: f64, now: f64) -> f64 {
    const DAY: f64 = 24.0 * 3600.0;
    let factor = match latest_epoch {
        Some(latest) if now - latest > 180.0 * DAY => 14.0,
        Some(latest) if now - latest > 30.0 * DAY => 2.0,
        _ => 1.0,
    };
    ttl_hours * 3600.0 * factor * spread(repo)
}

/// A fixed factor between 0.75 and 1.25 from the repository name.
fn spread(repo: &str) -> f64 {
    let digest = Sha256::digest(repo.to_ascii_lowercase().as_bytes());
    let value = u16::from_be_bytes([digest[0], digest[1]]) as f64 / u16::MAX as f64;
    0.75 + 0.5 * value
}

/// True for the lasting states set by [`permanent_state`].
pub fn is_permanent(source: &str) -> bool {
    source == "missing" || source == "empty"
}

#[derive(Debug, Clone)]
pub struct SweepRow {
    pub package_id: String,
    pub repo: String,
    pub winget_version: String,
    /// Clean WinGet version (`v` and generic prefixes removed).
    pub upstream_version: String,
    /// The tag as upstream wrote it, for the release lookup.
    pub upstream_tag: String,
    pub detection: String,
    pub checked_at: String,
    pub vanity_url: bool,
}

pub struct SweepStats {
    pub atom: usize,
    pub atom_cached: usize,
    pub tags: usize,
    pub unresolved: usize,
    pub failed: usize,
    pub elapsed_ms: u128,
}

pub struct SweepInput {
    pub workers: usize,
    pub prefer_atom: bool,
}

/// Chunked sweep: fetch in small chunks and call `on_chunk` after each one.
/// The caller saves each chunk to the database at once, so a stop or crash
/// loses at most one chunk of work. Returns all outcomes plus stats.
pub fn sweep_chunked<F>(
    repos: &[(String, Option<String>)],
    cached: &std::collections::HashMap<String, crate::state::RepoState>,
    options: &SweepInput,
    mut on_chunk: F,
) -> (Vec<FetchOutcome>, SweepStats)
where
    F: FnMut(&[FetchOutcome]),
{
    let started = std::time::Instant::now();
    let total = repos.len();
    const CHUNK: usize = 25;
    let (tx, rx) = mpsc::channel::<Vec<FetchOutcome>>();
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(options.workers.max(1))
        .build()
        .expect("thread pool");
    let cached_owned: std::collections::HashMap<String, crate::state::RepoState> = cached.clone();
    let prefer_atom = options.prefer_atom;
    let repos_owned: Vec<(String, Option<String>)> = repos.to_vec();
    let tx = std::sync::Mutex::new(tx);
    let handle = std::thread::spawn(move || {
        let cached_ref = &cached_owned;
        pool.install(|| {
            repos_owned.chunks(CHUNK).for_each(|chunk| {
                let outcomes: Vec<FetchOutcome> = chunk
                    .par_iter()
                    .map(|(repo, etag)| {
                        let cached_upstream = cached_ref
                            .get(repo)
                            .and_then(|state| state.upstream.as_deref());
                        let mut outcome =
                            fetch_repo(repo, etag.as_deref(), prefer_atom, cached_upstream);
                        if outcome.upstream.is_none()
                            && let Some(state) = cached_ref.get(repo)
                        {
                            outcome.upstream = state.upstream.clone();
                            if outcome.source == "atom-cached" {
                                outcome.error = None;
                            }
                        }
                        outcome
                    })
                    .collect();
                let _ = tx.lock().unwrap().send(outcomes);
            });
        });
    });
    let mut all: Vec<FetchOutcome> = Vec::with_capacity(total);
    let mut done = 0usize;
    for chunk_out in rx.iter() {
        done += chunk_out.len();
        eprintln!("sweep: saved {done}/{total} repositories");
        on_chunk(&chunk_out);
        all.extend(chunk_out);
    }
    let _ = handle.join();
    let mut stats = SweepStats {
        atom: 0,
        atom_cached: 0,
        tags: 0,
        unresolved: 0,
        failed: 0,
        elapsed_ms: started.elapsed().as_millis(),
    };
    for outcome in &all {
        match outcome.source.as_str() {
            "atom" => stats.atom += 1,
            "atom-cached" => stats.atom_cached += 1,
            "tags" => stats.tags += 1,
            _ => {}
        }
        if outcome.upstream.is_none() {
            stats.unresolved += 1;
        }
        if outcome.error.is_some() {
            stats.failed += 1;
        }
    }
    (all, stats)
}

#[cfg(test)]
mod state_tests {
    use super::*;

    #[test]
    fn digest_is_lowercase_sha256_hex() {
        // Stored in the database: the text form must not change.
        assert_eq!(
            digest_of(&["abc".to_string()]),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn quiet_repositories_are_checked_less_often() {
        let now = 1_000_000_000.0;
        let day = 86_400.0;
        let hours = |seconds: f64| seconds / 3600.0;
        let base = recheck_seconds("a/b", Some(now - 5.0 * day), 12.0, now);
        assert!((9.0..=15.0).contains(&hours(base)), "{}", hours(base));
        let monthly = recheck_seconds("a/b", Some(now - 60.0 * day), 12.0, now);
        assert!((hours(monthly) / hours(base) - 2.0).abs() < 1e-9);
        let quiet = recheck_seconds("a/b", Some(now - 400.0 * day), 12.0, now);
        assert!((hours(quiet) / hours(base) - 14.0).abs() < 1e-9);
        // Unknown date: the base interval.
        assert_eq!(recheck_seconds("a/b", None, 12.0, now), base);
        // Different repositories get different offsets, within 25%.
        let spreads: Vec<f64> = ["a/b", "c/d", "e/f", "g/h"]
            .iter()
            .map(|r| spread(r))
            .collect();
        assert!(spreads.iter().all(|s| (0.75..=1.25).contains(s)));
        assert!(spreads.windows(2).any(|w| (w[0] - w[1]).abs() > 0.01));
    }

    #[test]
    fn newest_feed_date() {
        let xml = "<feed><entry><updated>2026-12-01T10:00:00Z</updated></entry><entry><updated>2026-11-01T10:00:00Z</updated></entry></feed>";
        assert_eq!(parse_atom_latest(xml), Some(1_796_119_200.0)); // 2026-12-01 10:00 UTC
    }

    #[test]
    fn lasting_states_are_not_failures() {
        assert_eq!(
            permanent_state(
                "fatal: repository 'https://github.com/a/b/' not found",
                true
            ),
            Some("missing")
        );
        // Windows git asks for a password for a missing repo instead.
        assert_eq!(
            permanent_state("fatal: unable to get password from user", true),
            Some("missing")
        );
        assert_eq!(permanent_state("no releases or tags", true), Some("empty"));
        // The feed answered, so "not found" is not about the repository.
        assert_eq!(
            permanent_state("fatal: repository 'x' not found", false),
            None
        );
        assert_eq!(permanent_state("timed out", false), None);
        assert_eq!(
            permanent_state("fatal: unable to access 'x': 403", true),
            None
        );
    }
}

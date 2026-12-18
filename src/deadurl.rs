//! Dead installer URLs across all of winget-pkgs (any host, not only GitHub).
//!
//! One failed request proves nothing: servers go down, block for a while
//! or time out. A URL is reported only after it failed on every check over
//! a long stretch (30 days by default) and on several different days, with
//! no success in between. Any success resets it.
//!
//! - **dead**: every failure in the stretch was definite (HTTP 404 or 410,
//!   or the domain no longer resolves). Versions whose installer URLs are
//!   all dead get a `pkgscout remove` command.
//! - **failing**: it failed the whole stretch, but at least once for a
//!   reason that is not proof (timeout, 5xx, 403, refused connection).
//!   Listed for a look, no command.
//!
//! Each distinct URL is checked once and the result applies to every
//! package and version that uses it, so a URL shared by several versions
//! or packages costs one request and is reported for all of them.

use crate::state::{State, UrlHealth};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::time::Duration;

const DAY: f64 = 86_400.0;

/// The result of one check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Health {
    Ok,
    /// Proof that the file is gone: 404, 410, or an unknown domain.
    Dead(String),
    /// Failed, but possibly for a while only.
    Unsure(String),
}

const USER_AGENT: &str = "pkgscout/0.1 (+installer URL check)";

fn from_error(error: crate::http::Error) -> Health {
    match error {
        crate::http::Error::Status(code @ (404 | 410), _) => Health::Dead(format!("HTTP {code}")),
        crate::http::Error::Status(code, _) => Health::Unsure(format!("HTTP {code}")),
        other if other.is_host_not_found() => Health::Dead("domain does not resolve".into()),
        other => Health::Unsure(other.to_string().chars().take(160).collect()),
    }
}

/// HEAD first; when the server answers HEAD with an error, one GET for the
/// first byte, because many servers refuse or mishandle HEAD. Nothing is
/// downloaded. A server that did not answer at all is not asked twice.
/// Redirects are followed.
pub fn check_url(url: &str, timeout_seconds: u64) -> Health {
    let limit = Duration::from_secs(timeout_seconds);
    let head = match crate::http::head(url)
        .set("User-Agent", USER_AGENT)
        .timeout(limit)
        .call()
    {
        Ok(_) => return Health::Ok,
        Err(error) => from_error(error),
    };
    let answered = match &head {
        Health::Dead(why) | Health::Unsure(why) => why.starts_with("HTTP"),
        Health::Ok => true,
    };
    if !answered {
        return head;
    }
    match crate::http::get(url)
        .set("User-Agent", USER_AGENT)
        .set("Range", "bytes=0-0")
        .timeout(limit)
        .call()
    {
        Ok(_response) => Health::Ok,
        Err(error) => combine(head, from_error(error)),
    }
}

/// Both requests failed: a 404/410 from either is the proof
/// (`cdn.apifox.cn` answers HEAD with 404 and GET with 424).
fn combine(head: Health, get: Health) -> Health {
    match (head, get) {
        (_, dead @ Health::Dead(_)) => dead,
        (dead @ Health::Dead(_), _) => dead,
        (_, get) => get,
    }
}

/// Settings for the verdict.
#[derive(Debug, Clone, Copy)]
pub struct Rules {
    /// Days between the first and the latest failure.
    pub fail_days: f64,
    /// Different days with a failed check, at least.
    pub min_failed_days: i64,
}

/// `dead`, `failing`, or `None` while the URL is still being watched.
pub fn verdict(health: &UrlHealth, rules: Rules) -> Option<&'static str> {
    let since = health.fail_since?;
    let span = health.last_fail_epoch.unwrap_or(since) - since;
    if span < rules.fail_days * DAY || health.failed_days < rules.min_failed_days {
        return None;
    }
    Some(if health.definite { "dead" } else { "failing" })
}

/// Next state of a URL after one check at `now`.
pub fn next_health(previous: Option<&UrlHealth>, health: &Health, now: f64) -> UrlHealth {
    let mut next = previous.cloned().unwrap_or_default();
    next.checked_epoch = now;
    let today = (now / DAY).floor() as i64;
    match health {
        Health::Ok => {
            next.last_ok_epoch = Some(now);
            next.fail_since = None;
            next.last_fail_epoch = None;
            next.failed_checks = 0;
            next.failed_days = 0;
            next.last_fail_day = 0;
            next.definite = true;
            next.last_error = String::new();
        }
        Health::Dead(why) | Health::Unsure(why) => {
            let definite = matches!(health, Health::Dead(_));
            if next.fail_since.is_none() {
                next.fail_since = Some(now);
                next.failed_checks = 0;
                next.failed_days = 0;
                next.definite = true;
            }
            next.failed_checks += 1;
            if today != next.last_fail_day {
                next.failed_days += 1;
                next.last_fail_day = today;
            }
            next.definite &= definite;
            next.last_fail_epoch = Some(now);
            next.last_error = why.clone();
        }
    }
    next
}

/// Order URLs so that no host gets more than `per_host` requests in one
/// batch of `batch` URLs: hosts take turns.
pub fn batches(urls: Vec<String>, batch: usize, per_host: usize) -> Vec<Vec<String>> {
    let mut by_host: BTreeMap<String, VecDeque<String>> = BTreeMap::new();
    for url in urls {
        by_host.entry(host_of(&url)).or_default().push_back(url);
    }
    let mut out = Vec::new();
    while !by_host.is_empty() {
        let mut current = Vec::new();
        for queue in by_host.values_mut() {
            for _ in 0..per_host {
                if current.len() >= batch {
                    break;
                }
                match queue.pop_front() {
                    Some(url) => current.push(url),
                    None => break,
                }
            }
            if current.len() >= batch {
                break;
            }
        }
        by_host.retain(|_, queue| !queue.is_empty());
        out.push(current);
    }
    out
}

/// Which URLs to check this run: those in a failure stretch after
/// `failing_hours`, healthy ones after `healthy_days`, never-checked ones.
/// Failing first, then never checked, then oldest.
pub fn due(
    urls: &HashSet<String>,
    known: &HashMap<String, UrlHealth>,
    now: f64,
    failing_hours: f64,
    healthy_days: f64,
) -> Vec<String> {
    let mut list: Vec<(u8, f64, String)> = urls
        .iter()
        .filter_map(|url| match known.get(url) {
            None => Some((1, 0.0, url.clone())),
            Some(health) if health.fail_since.is_some() => (now - health.checked_epoch
                >= failing_hours * 3600.0)
                .then(|| (0, health.checked_epoch, url.clone())),
            Some(health) => (now - health.checked_epoch >= healthy_days * DAY)
                .then(|| (2, health.checked_epoch, url.clone())),
        })
        .collect();
    list.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then(a.1.total_cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    list.into_iter().map(|(_, _, url)| url).collect()
}

pub struct RunOptions {
    pub max_urls: usize,
    pub minutes: f64,
    pub workers: usize,
    pub per_host: usize,
    pub timeout_seconds: u64,
    pub failing_hours: f64,
    pub healthy_days: f64,
}

/// Check the due URLs within the limits and save every result as it comes.
/// Returns (checked, failed now).
pub fn run_checks(
    state: &State,
    urls: &HashSet<String>,
    options: &RunOptions,
) -> anyhow::Result<(usize, usize)> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Condvar, Mutex, mpsc};

    let known = state.url_health_all();
    let now = crate::now_epoch();
    let mut list = due(
        urls,
        &known,
        now,
        options.failing_hours,
        options.healthy_days,
    );
    let total_due = list.len();
    list.truncate(options.max_urls);
    eprintln!(
        "dead-urls: {} distinct URLs, {} known, {total_due} due, checking up to {}",
        urls.len(),
        known.len(),
        list.len()
    );
    // Hosts take turns in the queue; a host never has more than per_host
    // requests open, however many workers wait for it.
    let queue: Vec<String> = batches(list, usize::MAX, 1).into_iter().flatten().collect();
    let next = AtomicUsize::new(0);
    let open: Mutex<HashMap<String, usize>> = Mutex::new(HashMap::new());
    let freed = Condvar::new();
    let started = std::time::Instant::now();
    let (sender, receiver) = mpsc::channel::<(String, Health)>();
    let (mut checked, mut failed) = (0usize, 0usize);

    std::thread::scope(|scope| -> anyhow::Result<()> {
        for _ in 0..options.workers.max(1) {
            let sender = sender.clone();
            let (queue, next, open, freed) = (&queue, &next, &open, &freed);
            scope.spawn(move || {
                loop {
                    if started.elapsed().as_secs_f64() > options.minutes * 60.0 {
                        break;
                    }
                    let index = next.fetch_add(1, Ordering::SeqCst);
                    let Some(url) = queue.get(index) else { break };
                    let host = host_of(url);
                    {
                        let mut counts = open.lock().unwrap();
                        while counts.get(&host).copied().unwrap_or(0) >= options.per_host.max(1) {
                            counts = freed.wait(counts).unwrap();
                        }
                        *counts.entry(host.clone()).or_default() += 1;
                    }
                    let health = check_url(url, options.timeout_seconds);
                    {
                        let mut counts = open.lock().unwrap();
                        if let Some(count) = counts.get_mut(&host) {
                            *count -= 1;
                        }
                        freed.notify_all();
                    }
                    if sender.send((url.clone(), health)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(sender);
        // Save as results come, in chunks.
        let mut pending: Vec<(String, UrlHealth)> = Vec::new();
        for (url, health) in receiver {
            checked += 1;
            if health != Health::Ok {
                failed += 1;
            }
            pending.push((
                url.clone(),
                next_health(known.get(&url), &health, crate::now_epoch()),
            ));
            if pending.len() >= 200 {
                state.save_url_health(&pending)?;
                pending.clear();
                eprintln!(
                    "dead-urls: {checked} checked, {failed} failed ({:.0}s)",
                    started.elapsed().as_secs_f64()
                );
            }
        }
        state.save_url_health(&pending)?;
        Ok(())
    })?;
    if checked < queue.len() {
        eprintln!(
            "dead-urls: time budget of {} minutes reached",
            options.minutes
        );
    }
    Ok((checked, failed))
}

fn host_of(url: &str) -> String {
    url.split("://")
        .nth(1)
        .and_then(|rest| rest.split('/').next())
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// One package version and what its URLs say.
#[derive(Debug, Clone)]
pub struct VersionRow {
    pub package_id: String,
    pub version: String,
    /// `dead` when every URL is dead, `failing` when every URL is dead or
    /// failing (not all definite).
    pub verdict: &'static str,
    pub since: f64,
    pub errors: Vec<String>,
    /// Every version of the package is in the report.
    pub whole_package: bool,
}

/// Versions whose installer URLs are all reported. Entries are
/// (package, version, URL lower-cased).
pub fn version_rows(
    entries: &[(String, String, String)],
    known: &HashMap<String, UrlHealth>,
    rules: Rules,
) -> Vec<VersionRow> {
    let mut urls_of: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    for (package_id, version, url) in entries {
        urls_of
            .entry((package_id.clone(), version.clone()))
            .or_default()
            .push(url.clone());
    }
    let mut rows = Vec::new();
    for ((package_id, version), urls) in &urls_of {
        let verdicts: Vec<Option<&str>> = urls
            .iter()
            .map(|url| known.get(url).and_then(|health| verdict(health, rules)))
            .collect();
        if verdicts.iter().any(Option::is_none) {
            continue;
        }
        let all_dead = verdicts.iter().all(|v| *v == Some("dead"));
        let since = urls
            .iter()
            .filter_map(|url| known.get(url).and_then(|h| h.fail_since))
            .fold(f64::MAX, f64::min);
        let mut errors: Vec<String> = urls
            .iter()
            .filter_map(|url| known.get(url).map(|h| h.last_error.clone()))
            .collect();
        errors.sort();
        errors.dedup();
        rows.push(VersionRow {
            package_id: package_id.clone(),
            version: version.clone(),
            verdict: if all_dead { "dead" } else { "failing" },
            since,
            errors,
            whole_package: false,
        });
    }
    let mut versions_per_package: HashMap<String, usize> = HashMap::new();
    for (package_id, _) in urls_of.keys() {
        *versions_per_package
            .entry(package_id.to_ascii_lowercase())
            .or_default() += 1;
    }
    let mut reported: HashMap<String, usize> = HashMap::new();
    for row in &rows {
        *reported
            .entry(row.package_id.to_ascii_lowercase())
            .or_default() += 1;
    }
    for row in &mut rows {
        let lower = row.package_id.to_ascii_lowercase();
        row.whole_package = reported.get(&lower) == versions_per_package.get(&lower);
    }
    rows
}

pub fn date(epoch: f64) -> String {
    chrono::DateTime::from_timestamp(epoch as i64, 0)
        .map(|time| time.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

pub fn removal_reason(row: &VersionRow) -> String {
    format!(
        "All installer URLs fail since {} ({})",
        date(row.since),
        row.errors.join(", ")
    )
}

/// `pkgscout remove` for one dead version (you run it yourself).
pub fn remove_command(row: &VersionRow) -> String {
    let reason = removal_reason(row);
    format!(
        "pkgscout remove {} --version {} --reason \"{}\" --submit",
        row.package_id,
        row.version,
        reason.replace('"', "'")
    )
}

#[derive(Debug, Default, serde::Serialize)]
pub struct RemovalApplySummary {
    pub submitted: usize,
    pub dry_run: usize,
    pub skipped: usize,
    pub failed: usize,
    pub already_done: usize,
    pub results: Vec<RemovalResultItem>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct RemovalResultItem {
    pub package_id: String,
    pub version: String,
    pub status: String,
    pub detail: String,
    pub pr_url: Option<String>,
}

pub struct RemovalApplyOptions<'a> {
    pub submit: bool,
    pub limit: Option<usize>,
    pub token: Option<&'a str>,
    pub target_repo: &'a str,
    pub pause_seconds: u64,
    pub search_delay_ms: u64,
}

/// Execute dead-version removals in-process via `RemoveVersion` (dry run unless `submit` is true),
/// checking GitHub for existing removal PRs and recording every outcome in SQLite.
pub fn apply_removals(
    rows: &[VersionRow],
    state: &State,
    options: &RemovalApplyOptions<'_>,
) -> anyhow::Result<RemovalApplySummary> {
    use crate::engine::{
        commands::remove_version::RemoveVersion,
        github::{self, client::GitHub},
        token::TokenManager,
    };
    use secrecy::{ExposeSecret, SecretString};

    let RemovalApplyOptions {
        submit,
        limit,
        token,
        target_repo,
        pause_seconds,
        search_delay_ms,
    } = *options;

    let mut summary = RemovalApplySummary::default();
    let dead_rows: Vec<&VersionRow> = rows.iter().filter(|row| row.verdict == "dead").collect();
    if dead_rows.is_empty() {
        return Ok(summary);
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    let mut github_client: Option<(GitHub, SecretString, bool)> = None;
    let mut handled_count = 0usize;
    let total = dead_rows.len();

    for (idx, row) in dead_rows.iter().enumerate() {
        if limit.is_some_and(|cap| handled_count >= cap) {
            eprintln!("dead-urls --apply: limit of {handled_count} item(s) reached");
            break;
        }
        let label = format!("[{}/{total}] {} {}", idx + 1, row.package_id, row.version);
        if let Some((status, pr_url)) = state.removal_result(&row.package_id, &row.version)
            && status == "submitted"
        {
            summary.already_done += 1;
            eprintln!(
                "{label}: removal already submitted{}",
                pr_url.map(|u| format!(" ({u})")).unwrap_or_default()
            );
            continue;
        }

        if github_client.is_none() {
            let repo: github::Repository = target_repo
                .parse()
                .map_err(|e| anyhow::anyhow!("invalid target_repo {target_repo}: {e}"))?;
            github::set_upstream(repo);
            let initialized = match token.filter(|t| !t.trim().is_empty()) {
                Some(t) => {
                    let secret = SecretString::from(t.to_owned());
                    let client = GitHub::with_optional_token(Some(&secret))
                        .map_err(|e| anyhow::anyhow!("GitHub init failed: {e}"))?;
                    (client, secret, false)
                }
                None => {
                    let manager = rt
                        .block_on(TokenManager::handle(None))
                        .map_err(|e| anyhow::anyhow!("GitHub token required: {e}"))?;
                    let client = GitHub::new(&manager)
                        .map_err(|e| anyhow::anyhow!("GitHub init failed: {e}"))?;
                    (client, manager.into_token(), true)
                }
            };
            github_client = Some(initialized);
        }

        let (github, secret, _) = github_client.as_ref().unwrap();
        let resolved_token = secret.expose_secret();

        if search_delay_ms > 0 && idx > 0 {
            std::thread::sleep(std::time::Duration::from_millis(search_delay_ms));
        }

        // Duplicate removal PR check before acting
        match crate::prcheck::package_prs(target_repo, &row.package_id, Some(resolved_token)) {
            Ok(hits) => {
                if let Some(hit) = hits.iter().find(|hit| {
                    (hit.status() == "open" || hit.status() == "merged")
                        && crate::prcheck::is_removal_pr(&hit.title, &row.package_id, &row.version)
                }) {
                    let detail = format!("{} removal PR already exists: {}", hit.status(), hit.url);
                    eprintln!("{label}: skip: {detail}");
                    state.set_removal_result(
                        &row.package_id,
                        &row.version,
                        "skipped",
                        &detail,
                        Some(&hit.url),
                    )?;
                    summary.skipped += 1;
                    summary.results.push(RemovalResultItem {
                        package_id: row.package_id.clone(),
                        version: row.version.clone(),
                        status: "skipped".into(),
                        detail,
                        pr_url: Some(hit.url.clone()),
                    });
                    continue;
                }
            }
            Err(err) => {
                let detail = format!("PR check failed: {err}");
                eprintln!("{label}: failed ({detail})");
                state.set_removal_result(&row.package_id, &row.version, "failed", &detail, None)?;
                summary.failed += 1;
                summary.results.push(RemovalResultItem {
                    package_id: row.package_id.clone(),
                    version: row.version.clone(),
                    status: "failed".into(),
                    detail,
                    pr_url: None,
                });
                continue;
            }
        }

        let reason = removal_reason(row);
        let remover = match RemoveVersion::for_apply(&row.package_id, &row.version, reason.clone())
        {
            Ok(r) => r,
            Err(err) => {
                let detail = format!("invalid package/version: {err}");
                state.set_removal_result(&row.package_id, &row.version, "failed", &detail, None)?;
                summary.failed += 1;
                summary.results.push(RemovalResultItem {
                    package_id: row.package_id.clone(),
                    version: row.version.clone(),
                    status: "failed".into(),
                    detail,
                    pr_url: None,
                });
                continue;
            }
        };

        handled_count += 1;

        if !submit {
            match rt.block_on(remover.verify_exists(github)) {
                Ok(true) => {
                    let detail = format!(
                        "verified upstream; ready to remove ({})",
                        remover.reason().unwrap_or(&reason)
                    );
                    eprintln!("{label}: dry-run ({detail})");
                    state.set_removal_result(
                        &row.package_id,
                        &row.version,
                        "dry-run",
                        &detail,
                        None,
                    )?;
                    summary.dry_run += 1;
                    summary.results.push(RemovalResultItem {
                        package_id: row.package_id.clone(),
                        version: row.version.clone(),
                        status: "dry-run".into(),
                        detail,
                        pr_url: None,
                    });
                }
                Ok(false) => {
                    let detail = "version no longer exists upstream".to_string();
                    eprintln!("{label}: skip: {detail}");
                    state.set_removal_result(
                        &row.package_id,
                        &row.version,
                        "skipped",
                        &detail,
                        None,
                    )?;
                    summary.skipped += 1;
                    summary.results.push(RemovalResultItem {
                        package_id: row.package_id.clone(),
                        version: row.version.clone(),
                        status: "skipped".into(),
                        detail,
                        pr_url: None,
                    });
                }
                Err(err) => {
                    let detail = format!("upstream check failed: {err:#}");
                    eprintln!("{label}: failed ({detail})");
                    state.set_removal_result(
                        &row.package_id,
                        &row.version,
                        "failed",
                        &detail,
                        None,
                    )?;
                    summary.failed += 1;
                    summary.results.push(RemovalResultItem {
                        package_id: row.package_id.clone(),
                        version: row.version.clone(),
                        status: "failed".into(),
                        detail,
                        pr_url: None,
                    });
                }
            }
            continue;
        }

        if handled_count > 1 && pause_seconds > 0 {
            std::thread::sleep(std::time::Duration::from_secs(pause_seconds));
        }

        match rt.block_on(remover.submit_removal(github, &reason)) {
            Ok(pr_url) => {
                eprintln!("{label}: submitted removal PR {pr_url}");
                state.set_removal_result(
                    &row.package_id,
                    &row.version,
                    "submitted",
                    &reason,
                    Some(&pr_url),
                )?;
                summary.submitted += 1;
                summary.results.push(RemovalResultItem {
                    package_id: row.package_id.clone(),
                    version: row.version.clone(),
                    status: "submitted".into(),
                    detail: reason,
                    pr_url: Some(pr_url),
                });
            }
            Err(err) => {
                let detail = format!("{err:#}");
                eprintln!("{label}: removal failed ({detail})");
                state.set_removal_result(&row.package_id, &row.version, "failed", &detail, None)?;
                summary.failed += 1;
                summary.results.push(RemovalResultItem {
                    package_id: row.package_id.clone(),
                    version: row.version.clone(),
                    status: "failed".into(),
                    detail,
                    pr_url: None,
                });
            }
        }
    }

    if github_client
        .as_ref()
        .is_some_and(|(_, _, used_keyring)| *used_keyring)
    {
        TokenManager::unset_default_store();
    }

    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RULES: Rules = Rules {
        fail_days: 30.0,
        min_failed_days: 4,
    };

    fn after(days: &[f64], results: &[Health]) -> UrlHealth {
        let mut health: Option<UrlHealth> = None;
        for (day, result) in days.iter().zip(results) {
            health = Some(next_health(
                health.as_ref(),
                result,
                1_000_000_000.0 + day * DAY,
            ));
        }
        health.unwrap()
    }

    #[test]
    fn dead_only_after_thirty_days_of_failures() {
        let gone = || Health::Dead("HTTP 404".into());
        // Day 1 to day 31, failing on 5 days: dead.
        let health = after(
            &[0.0, 7.0, 14.0, 21.0, 30.0],
            &[gone(), gone(), gone(), gone(), gone()],
        );
        assert_eq!(verdict(&health, RULES), Some("dead"));
        // Only 29 days so far: still watching.
        let health = after(&[0.0, 7.0, 14.0, 29.0], &[gone(), gone(), gone(), gone()]);
        assert_eq!(verdict(&health, RULES), None);
        // Many checks on few days are not enough.
        let health = after(&[0.0, 0.1, 0.2, 30.0], &[gone(), gone(), gone(), gone()]);
        assert_eq!(health.failed_days, 2);
        assert_eq!(verdict(&health, RULES), None);
    }

    #[test]
    fn one_success_resets_and_unsure_makes_it_failing() {
        let gone = || Health::Dead("HTTP 404".into());
        let health = after(
            &[0.0, 10.0, 20.0, 25.0, 40.0],
            &[gone(), gone(), Health::Ok, gone(), gone()],
        );
        assert_eq!(
            verdict(&health, RULES),
            None,
            "the stretch restarted on day 25"
        );
        let health = after(
            &[0.0, 10.0, 20.0, 30.0],
            &[gone(), Health::Unsure("timed out".into()), gone(), gone()],
        );
        assert_eq!(verdict(&health, RULES), Some("failing"));
    }

    #[test]
    fn a_404_from_either_request_is_proof() {
        let gone = Health::Dead("HTTP 404".into());
        let odd = Health::Unsure("HTTP 424".into());
        assert_eq!(combine(gone.clone(), odd.clone()), gone);
        assert_eq!(combine(odd.clone(), gone.clone()), gone);
        assert_eq!(combine(Health::Unsure("HTTP 403".into()), odd.clone()), odd);
    }

    #[test]
    fn hosts_take_turns() {
        let urls: Vec<String> = (0..6)
            .map(|i| format!("https://a.com/{i}"))
            .chain((0..2).map(|i| format!("https://b.com/{i}")))
            .collect();
        let out = batches(urls, 4, 2);
        assert_eq!(
            out[0],
            vec![
                "https://a.com/0",
                "https://a.com/1",
                "https://b.com/0",
                "https://b.com/1"
            ]
        );
        assert_eq!(out.iter().map(Vec::len).sum::<usize>(), 8);
        assert!(
            out.iter()
                .all(|batch| batch.iter().filter(|u| u.contains("a.com")).count() <= 2)
        );
    }

    #[test]
    fn shared_url_reports_every_version_and_whole_packages() {
        let mut known = HashMap::new();
        let dead = after(
            &[0.0, 10.0, 20.0, 31.0],
            &vec![Health::Dead("HTTP 404".into()); 4],
        );
        known.insert("https://x.com/latest.exe".to_string(), dead.clone());
        known.insert("https://x.com/old.exe".to_string(), dead);
        let ok = after(&[0.0], &[Health::Ok]);
        known.insert("https://y.com/ok.exe".to_string(), ok);
        let entries = vec![
            (
                "Foo.App".to_string(),
                "1.0".to_string(),
                "https://x.com/latest.exe".to_string(),
            ),
            (
                "Foo.App".to_string(),
                "2.0".to_string(),
                "https://x.com/latest.exe".to_string(),
            ),
            (
                "Bar.App".to_string(),
                "1.0".to_string(),
                "https://x.com/latest.exe".to_string(),
            ),
            (
                "Bar.App".to_string(),
                "2.0".to_string(),
                "https://y.com/ok.exe".to_string(),
            ),
            (
                "Baz.App".to_string(),
                "1.0".to_string(),
                "https://x.com/old.exe".to_string(),
            ),
            (
                "Baz.App".to_string(),
                "1.0".to_string(),
                "https://y.com/ok.exe".to_string(),
            ),
        ];
        let rows = version_rows(&entries, &known, RULES);
        let names: Vec<String> = rows
            .iter()
            .map(|r| format!("{} {} {}", r.package_id, r.version, r.whole_package))
            .collect();
        // Baz 1.0 still has a working URL, so it stays.
        assert_eq!(
            names,
            vec!["Bar.App 1.0 false", "Foo.App 1.0 true", "Foo.App 2.0 true"]
        );
        assert!(remove_command(&rows[1]).starts_with(
            "pkgscout remove Foo.App --version 1.0 --reason \"All installer URLs fail since"
        ));
    }
}

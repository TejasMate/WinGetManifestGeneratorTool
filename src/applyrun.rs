//! `apply`: run komac for each plan item, with a run log in SQLite.
//!
//! - Each item is verified by the shared candidate step right before komac
//!   runs (`candidate::verify_before_submit`), so unchecked rows never reach
//!   komac and a PR that appeared since `plan` stops the item.
//! - komac's output is shown live and also captured, to record the PR link.
//! - Every result is saved the moment it is known: `running` before komac
//!   starts, then `submitted`, `failed`, `skipped` or `dry-run`.
//! - A rerun of the same plan skips items already `submitted`. An item left
//!   `running` by an interrupted run is tried again; the PR search before it
//!   catches a PR that was in fact created.

use crate::komac::PlanItem;
use crate::state::State;
use anyhow::Result;
use regex::Regex;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

pub struct ApplyOptions<'a> {
    pub dry_run: bool,
    pub pause_seconds: u64,
    /// Ignore saved results and try every item again.
    pub fresh: bool,
    /// Run only items whose last result was `failed`.
    pub only_failed: bool,
    /// Run komac for at most this many items.
    pub limit: Option<usize>,
    /// Extra tries after a temporary failure, and the first wait.
    pub retries: u32,
    pub retry_wait_seconds: u64,
    pub token: Option<&'a str>,
    pub settings: &'a crate::config::PlanConfig,
    pub target_repo: &'a str,
    pub plan_label: &'a str,
}

#[derive(Debug, Default)]
pub struct ApplySummary {
    pub submitted: usize,
    pub dry_run: usize,
    pub failed: usize,
    pub skipped: usize,
    pub already_done: usize,
    /// (package, version, status, detail) for every item handled this run.
    pub results: Vec<(String, String, String, String)>,
}

fn pr_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:https://github\.com/)?([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)(?:#|/pull/)(\d+)")
            .expect("pr regex")
    })
}

/// The PR link komac printed (`owner/repo#123` or a full URL), for the
/// target repository only.
pub fn find_pr_url(output: &[String], target_repo: &str) -> Option<String> {
    for line in output.iter().rev() {
        for captures in pr_regex().captures_iter(line) {
            if captures[1].eq_ignore_ascii_case(target_repo) {
                return Some(format!("https://github.com/{}/pull/{}", &captures[1], &captures[2]));
            }
        }
    }
    None
}

/// Run komac, echo its output live, and return (success, exit code, lines).
fn run_komac(item: &PlanItem, dry_run: bool) -> std::io::Result<(bool, i32, Vec<String>)> {
    let mut command = Command::new("komac");
    command
        .arg("update")
        .arg(&item.package_id)
        .arg("--version")
        .arg(&item.version)
        .arg("--urls")
        .args(&item.urls);
    if let Some(url) = &item.release_notes_url {
        command.arg("--release-notes-url").arg(url);
    }
    command.arg("--submit");
    if dry_run {
        command.arg("--dry-run");
    }
    command
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn()?;
    let lines = Arc::new(Mutex::new(Vec::new()));

    let mut readers = Vec::new();
    for (stream, to_stderr) in [
        (child.stdout.take().map(|s| Box::new(s) as Box<dyn std::io::Read + Send>), false),
        (child.stderr.take().map(|s| Box::new(s) as Box<dyn std::io::Read + Send>), true),
    ] {
        let Some(stream) = stream else { continue };
        let lines = Arc::clone(&lines);
        readers.push(std::thread::spawn(move || {
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                if to_stderr {
                    let _ = writeln!(std::io::stderr(), "  | {line}");
                } else {
                    let _ = writeln!(std::io::stdout(), "  | {line}");
                }
                lines.lock().unwrap().push(line);
            }
        }));
    }
    let status = child.wait()?;
    for reader in readers {
        let _ = reader.join();
    }
    let lines = Arc::try_unwrap(lines)
        .map(|mutex| mutex.into_inner().unwrap_or_default())
        .unwrap_or_default();
    Ok((status.success(), status.code().unwrap_or(-1), lines))
}

/// True when komac's output points at a passing problem (network, rate
/// limit, server error) rather than at the manifest or the package.
pub fn is_temporary_failure(lines: &[String]) -> bool {
    const MARKERS: [&str; 16] = [
        "rate limit",
        "secondary rate",
        "timed out",
        "timeout",
        "connection reset",
        "connection refused",
        "connection closed",
        "error sending request",
        "dns error",
        "temporarily unavailable",
        "502 bad gateway",
        "503 service unavailable",
        "504 gateway",
        "500 internal server error",
        "tls handshake",
        "unexpected eof",
    ];
    lines.iter().any(|line| {
        let lower = line.to_ascii_lowercase();
        MARKERS.iter().any(|marker| lower.contains(marker))
    })
}

fn last_meaningful(lines: &[String]) -> String {
    lines
        .iter()
        .rev()
        .find(|line| !line.trim().is_empty())
        .map(|line| line.trim().chars().take(300).collect())
        .unwrap_or_default()
}

pub fn apply(items: &[PlanItem], state: &State, options: &ApplyOptions) -> Result<ApplySummary> {
    let run_id = state.start_apply_run(options.plan_label, options.dry_run)?;
    let mut summary = ApplySummary::default();
    let total = items.len();
    let mut ran_komac = false;
    let mut komac_runs = 0usize;
    let mut handled: Vec<usize> = Vec::new();

    for (index, item) in items.iter().enumerate() {
        if options.limit.is_some_and(|limit| komac_runs >= limit) {
            eprintln!("apply: limit of {} komac run(s) reached", komac_runs);
            break;
        }
        let label = format!("[{}/{total}] {} {}", index + 1, item.package_id, item.version);
        if options.only_failed
            && state
                .apply_result(&item.package_id, &item.version)
                .map(|(status, _)| status != "failed")
                .unwrap_or(true)
        {
            continue;
        }
        if !options.fresh {
            if let Some((status, pr_url)) = state.apply_result(&item.package_id, &item.version) {
                if status == "submitted" {
                    summary.already_done += 1;
                    eprintln!(
                        "{label}: already submitted{}",
                        pr_url.map(|url| format!(" ({url})")).unwrap_or_default()
                    );
                    continue;
                }
            }
        }

        handled.push(index);
        // Shared candidate step, last pass: checks recorded by plan, plus a
        // fresh PR search.
        if options.settings.pr_check {
            std::thread::sleep(Duration::from_millis(options.settings.search_delay_ms));
        }
        if let Err(reason) = crate::candidate::verify_before_submit(
            item,
            options.token,
            options.settings,
            options.target_repo,
        ) {
            eprintln!("{label}: skip: {reason}");
            state.set_apply_result(run_id, &item.package_id, &item.version, "skipped", &reason, None)?;
            summary.skipped += 1;
            continue;
        }

        if ran_komac && options.pause_seconds > 0 && !options.dry_run {
            std::thread::sleep(Duration::from_secs(options.pause_seconds));
        }
        eprintln!(
            "{label}: $ komac update {} --version {} --urls ({} URL){}",
            item.package_id,
            item.version,
            item.urls.len(),
            if options.dry_run { " --dry-run" } else { "" }
        );
        state.set_apply_result(run_id, &item.package_id, &item.version, "running", "", None)?;
        ran_komac = true;
        komac_runs += 1;
        // Temporary failures (network, rate limit, server errors) are
        // tried again after a wait that doubles each time.
        let mut outcome = run_komac(item, options.dry_run);
        let mut tries = 1u32;
        while let Ok((false, _, lines)) = &outcome {
            if tries > options.retries || !is_temporary_failure(lines) {
                break;
            }
            let wait = options.retry_wait_seconds.saturating_mul(1 << (tries - 1).min(6));
            eprintln!("{label}: temporary failure, trying again in {wait}s ({tries}/{})", options.retries);
            std::thread::sleep(Duration::from_secs(wait));
            tries += 1;
            outcome = run_komac(item, options.dry_run);
        }
        match outcome {
            Ok((true, _, lines)) => {
                let pr_url = find_pr_url(&lines, options.target_repo);
                let status = if options.dry_run { "dry-run" } else { "submitted" };
                state.set_apply_result(
                    run_id,
                    &item.package_id,
                    &item.version,
                    status,
                    if options.dry_run { "komac dry run passed" } else { "komac exit 0" },
                    pr_url.as_deref(),
                )?;
                if options.dry_run {
                    summary.dry_run += 1;
                } else {
                    summary.submitted += 1;
                    if let Some(url) = &pr_url {
                        eprintln!("{label}: submitted {url}");
                    }
                }
            }
            Ok((false, code, lines)) => {
                let kind = if is_temporary_failure(&lines) {
                    format!("temporary, gave up after {tries} tries; ")
                } else {
                    String::new()
                };
                let detail = format!("{kind}exit {code}: {}", last_meaningful(&lines));
                eprintln!("{label}: failed ({detail})");
                state.set_apply_result(run_id, &item.package_id, &item.version, "failed", &detail, None)?;
                summary.failed += 1;
            }
            Err(error) => {
                let detail = format!("could not run komac: {error}");
                eprintln!("{label}: {detail}");
                state.set_apply_result(run_id, &item.package_id, &item.version, "failed", &detail, None)?;
                summary.failed += 1;
                if error.kind() == std::io::ErrorKind::NotFound {
                    // komac is missing: every later item would fail the same way.
                    break;
                }
            }
        }
    }
    state.finish_apply_run(run_id)?;
    for index in handled {
        let item = &items[index];
        let (status, detail) = state
            .apply_result_detail(&item.package_id, &item.version)
            .unwrap_or_default();
        summary
            .results
            .push((item.package_id.clone(), item.version.clone(), status, detail));
    }
    Ok(summary)
}

/// Write this run's results as CSV (package, version, status, detail).
pub fn write_report(summary: &ApplySummary, path: &std::path::Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let mut writer = csv::Writer::from_path(path)?;
    writer.write_record(["package_id", "version", "status", "detail"])?;
    for (package_id, version, status, detail) in &summary.results {
        writer.write_record([package_id, version, status, detail])?;
    }
    writer.flush()?;
    Ok(())
}

/// State of one submitted PR, in plain words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrStatus {
    /// merged, closed, open, waiting-on-you, validation-failed
    pub state: String,
    pub labels: Vec<String>,
}

/// Turn GitHub's PR fields into one state. A PR waiting on the author
/// (changes requested, or winget-pkgs' Needs-Author-Feedback label) and a
/// PR whose validation failed need you; plain open ones only need time.
pub fn summarize_pr(state: &str, merged: bool, labels: &[String], changes_requested: bool) -> String {
    if merged {
        return "merged".into();
    }
    if state == "closed" {
        return "closed".into();
    }
    let has = |needle: &str| labels.iter().any(|label| label.to_ascii_lowercase().contains(needle));
    if changes_requested || has("needs-author-feedback") || has("changes-requested") {
        "waiting-on-you".into()
    } else if has("validation") && (has("error") || has("failed") || has("failure")) {
        "validation-failed".into()
    } else {
        "open".into()
    }
}

fn github_get(url: &str, token: Option<&str>) -> anyhow::Result<serde_json::Value> {
    let mut request = crate::http::get(url)
        .set("User-Agent", "winget-tool/0.1 (+pr status)")
        .set("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(30));
    if let Some(token) = token {
        request = request.set("Authorization", &format!("Bearer {token}"));
    }
    Ok(request.call()?.into_json()?)
}

/// Fetch the current state of a PR from its URL
/// (`https://github.com/<owner>/<repo>/pull/<n>`).
pub fn fetch_pr_status(pr_url: &str, token: Option<&str>) -> anyhow::Result<PrStatus> {
    let path = pr_url
        .split("github.com/")
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("not a GitHub PR link: {pr_url}"))?;
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() < 4 || parts[2] != "pull" {
        anyhow::bail!("not a GitHub PR link: {pr_url}");
    }
    let api = format!("https://api.github.com/repos/{}/{}/pulls/{}", parts[0], parts[1], parts[3]);
    let pull = github_get(&api, token)?;
    let state = pull.get("state").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let merged = pull.get("merged").and_then(|v| v.as_bool()).unwrap_or(false);
    let labels: Vec<String> = pull
        .get("labels")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|label| label.get("name").and_then(|v| v.as_str()).map(str::to_string))
        .collect();
    // Latest review per reviewer: still asking for changes?
    let mut changes_requested = false;
    if state == "open" {
        if let Ok(reviews) = github_get(&format!("{api}/reviews?per_page=100"), token) {
            let mut latest: std::collections::HashMap<String, String> = std::collections::HashMap::new();
            for review in reviews.as_array().into_iter().flatten() {
                let who = review.pointer("/user/login").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let what = review.get("state").and_then(|v| v.as_str()).unwrap_or("").to_string();
                if what != "COMMENTED" {
                    latest.insert(who, what);
                }
            }
            changes_requested = latest.values().any(|state| state == "CHANGES_REQUESTED");
        }
    }
    Ok(PrStatus {
        state: summarize_pr(&state, merged, &labels, changes_requested),
        labels,
    })
}

/// `apply --status`: refresh every recorded PR and print what needs you.
pub fn refresh_status(state: &State, token: Option<&str>) -> Result<()> {
    let prs = state.submitted_prs()?;
    if prs.is_empty() {
        println!("apply --status: no submitted PRs recorded yet");
        return Ok(());
    }
    let mut counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    let mut attention: Vec<String> = Vec::new();
    // Labels on PRs that did not go through: which winget-pkgs checks the
    // tool's commands fail most.
    let mut problem_labels: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for (package_id, version, url) in &prs {
        match fetch_pr_status(url, token) {
            Ok(status) => {
                let labels = status.labels.join(", ");
                state.set_pr_state(package_id, version, &status.state, &labels)?;
                *counts.entry(status.state.clone()).or_default() += 1;
                if ["waiting-on-you", "validation-failed", "closed"].contains(&status.state.as_str()) {
                    for label in &status.labels {
                        *problem_labels.entry(label.clone()).or_default() += 1;
                    }
                    attention.push(format!("  {:<18} {package_id} {version} {url} [{labels}]", status.state));
                }
            }
            Err(error) => {
                *counts.entry("unknown".into()).or_default() += 1;
                attention.push(format!("  {:<18} {package_id} {version} {url} ({error})", "unknown"));
            }
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    println!("apply --status: {} PR(s)", prs.len());
    for (status, count) in &counts {
        println!("  {status:<18} {count}");
    }
    let merged = counts.get("merged").copied().unwrap_or(0);
    let closed = counts.get("closed").copied().unwrap_or(0);
    if merged + closed > 0 {
        println!(
            "merge rate: {merged} of {} finished PRs ({:.0}%)",
            merged + closed,
            100.0 * merged as f64 / (merged + closed) as f64
        );
    }
    if !problem_labels.is_empty() {
        let mut labels: Vec<(&String, &usize)> = problem_labels.iter().collect();
        labels.sort_by(|a, b| b.1.cmp(a.1));
        println!("labels on closed, failed and waiting PRs:");
        for (label, count) in labels.into_iter().take(12) {
            println!("  {count:>4} {label}");
        }
    }
    if !attention.is_empty() {
        println!("needs a look:");
        for line in attention {
            println!("{line}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pr_states_in_plain_words() {
        let labels = |list: &[&str]| list.iter().map(|l| l.to_string()).collect::<Vec<_>>();
        assert_eq!(summarize_pr("closed", true, &[], false), "merged");
        assert_eq!(summarize_pr("closed", false, &[], false), "closed");
        assert_eq!(summarize_pr("open", false, &labels(&["Needs-Author-Feedback"]), false), "waiting-on-you");
        assert_eq!(summarize_pr("open", false, &[], true), "waiting-on-you");
        assert_eq!(summarize_pr("open", false, &labels(&["Validation-Installation-Error"]), false), "validation-failed");
        assert_eq!(summarize_pr("open", false, &labels(&["Azure-Pipeline-Passed"]), false), "open");
    }

    #[test]
    fn tells_temporary_failures_apart() {
        let lines = |text: &str| vec![text.to_string()];
        assert!(is_temporary_failure(&lines("Error: error sending request for url (https://api.github.com/graphql)")));
        assert!(is_temporary_failure(&lines("GitHub API rate limit exceeded")));
        assert!(is_temporary_failure(&lines("HTTP status server error (503 Service Unavailable)")));
        assert!(!is_temporary_failure(&lines("Error: Package Foo.Bar does not exist in winget-pkgs")));
        assert!(!is_temporary_failure(&lines("Error: unsupported file extension")));
    }

    #[test]
    fn finds_pr_link_in_komac_output() {
        let lines = vec![
            "Downloading...".to_string(),
            "Pull request created: microsoft/winget-pkgs#512345".to_string(),
        ];
        assert_eq!(
            find_pr_url(&lines, "microsoft/winget-pkgs").as_deref(),
            Some("https://github.com/microsoft/winget-pkgs/pull/512345")
        );
        let url = vec!["see https://github.com/microsoft/winget-pkgs/pull/7".to_string()];
        assert_eq!(
            find_pr_url(&url, "microsoft/winget-pkgs").as_deref(),
            Some("https://github.com/microsoft/winget-pkgs/pull/7")
        );
        let other = vec!["fork me/winget-pkgs#3".to_string()];
        assert_eq!(find_pr_url(&other, "microsoft/winget-pkgs"), None);
    }

    fn item(package_id: &str, checks: Option<crate::candidate::Checks>) -> PlanItem {
        PlanItem {
            package_id: package_id.to_string(),
            repo: "o/r".to_string(),
            version: "1.1".to_string(),
            tag: "v1.1".to_string(),
            urls: vec!["https://e.com/a.exe".to_string()],
            command: String::new(),
            vanity_url: false,
            published_at: None,
            checks,
            release_notes_url: None,
        }
    }

    #[test]
    fn unchecked_items_are_skipped_and_logged_and_submitted_are_not_rerun() {
        let dir = std::env::temp_dir().join(format!("wt-apply-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("apply.db");
        let _ = std::fs::remove_file(&db);
        let state = State::open(&db).unwrap();
        let settings = crate::config::PlanConfig {
            pr_check: false,
            search_delay_ms: 0,
            ..Default::default()
        };
        let options = ApplyOptions {
            dry_run: true,
            pause_seconds: 0,
            fresh: false,
            only_failed: false,
            limit: None,
            retries: 0,
            retry_wait_seconds: 0,
            token: None,
            settings: &settings,
            target_repo: "microsoft/winget-pkgs",
            plan_label: "test",
        };
        // A previous run submitted B already.
        state.set_apply_result(0, "B.Pkg", "1.1", "submitted", "", Some("u")).unwrap();
        let summary = apply(&[item("A.Pkg", None), item("B.Pkg", None)], &state, &options).unwrap();
        assert_eq!(summary.skipped, 1);
        assert_eq!(summary.already_done, 1);
        assert_eq!(state.apply_result("A.Pkg", "1.1").unwrap().0, "skipped");
        assert_eq!(state.apply_result("B.Pkg", "1.1").unwrap().0, "submitted");
        drop(state);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

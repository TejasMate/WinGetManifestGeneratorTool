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

    for (index, item) in items.iter().enumerate() {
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
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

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

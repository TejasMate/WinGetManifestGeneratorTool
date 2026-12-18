//! `apply`: run the integrated manifest engine for each plan item, with a run log in SQLite.
//!
//! - Each item is verified by the shared candidate step right before manifest
//!   generation runs (`candidate::verify_before_submit`), so unchecked rows
//!   never proceed and a PR that appeared since `plan` stops the item.
//! - Every result is saved the moment it is known: `running` before generation
//!   starts, then `submitted`, `failed`, `skipped`, `review`, or `dry-run`.
//! - A rerun of the same plan skips items already `submitted`. An item left
//!   `running` by an interrupted run is tried again; the PR search before it
//!   catches a PR that was in fact created.
//! - Manifests are generated in-process into a temporary folder and compared
//!   against the current installer manifest: another installer type,
//!   architecture, or scope holds the item for review (`review`). Otherwise
//!   the update PR is submitted directly via GitHub GraphQL (installers are
//!   downloaded once).
//! - After a submission, your older open PRs for the package are closed
//!   with a comment pointing at the new one (`apply.close_superseded`).

use crate::engine::{
    commands::update_version::{PreparedUpdate, UpdateVersion},
    github::{self, client::GitHub},
    token::TokenManager,
};
use crate::planner::PlanItem;
use crate::state::State;
use anyhow::Result;
use futures_util::stream::{self, StreamExt};
use regex::Regex;
use secrecy::{ExposeSecret, SecretString};
use serde::Serialize;
use std::sync::OnceLock;
use std::time::Duration;

pub struct ApplyOptions<'a> {
    pub dry_run: bool,
    pub pause_seconds: u64,
    /// Ignore saved results and try every item again.
    pub fresh: bool,
    /// Run only items whose last result was `failed`.
    pub only_failed: bool,
    /// Run for at most this many items.
    pub limit: Option<usize>,
    /// Extra tries after a temporary failure, and the first wait.
    pub retries: u32,
    pub retry_wait_seconds: u64,
    pub token: Option<&'a str>,
    pub settings: &'a crate::config::PlanConfig,
    pub target_repo: &'a str,
    pub plan_label: &'a str,
    /// winget-pkgs clone, for the current manifest in the shape check.
    pub repo_root: &'a std::path::Path,
    /// Close your older open PRs for a package after submitting a newer one.
    pub close_superseded: bool,
    pub my_login: Option<&'a str>,
}

#[derive(Debug, Default, Serialize)]
pub struct ApplySummary {
    pub submitted: usize,
    pub dry_run: usize,
    pub failed: usize,
    pub skipped: usize,
    pub already_done: usize,
    /// Held because the installer type, architecture or scope changed.
    pub review: usize,
    /// (package, version, status, detail) for every item handled this run.
    pub results: Vec<(String, String, String, String)>,
}

impl ApplySummary {
    /// Exit code: `0` when clean, `1` when any item failed, `2` when no items
    /// failed but at least one item was held for `review`.
    pub fn exit_code(&self) -> u8 {
        if self.failed > 0 {
            1
        } else if self.review > 0 {
            2
        } else {
            0
        }
    }
}

fn pr_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:https://github\.com/)?([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)(?:#|/pull/)(\d+)")
            .expect("pr regex")
    })
}

/// The PR link printed in output (`owner/repo#123` or a full URL), for the
/// target repository only.
#[allow(dead_code)]
pub fn find_pr_url(output: &[String], target_repo: &str) -> Option<String> {
    for line in output.iter().rev() {
        for captures in pr_regex().captures_iter(line) {
            if captures[1].eq_ignore_ascii_case(target_repo) {
                return Some(format!(
                    "https://github.com/{}/pull/{}",
                    &captures[1], &captures[2]
                ));
            }
        }
    }
    None
}

/// True when an error message points at a passing problem (network, rate
/// limit, server error) rather than at the manifest or the package.
pub fn is_temporary_failure(lines: &[String]) -> bool {
    const MARKERS: [&str; 17] = [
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
        "failed to connect to github",
    ];
    lines.iter().any(|line| {
        let lower = line.to_ascii_lowercase();
        MARKERS.iter().any(|marker| lower.contains(marker))
    })
}

fn clean_error(text: &str) -> String {
    static ANSI: OnceLock<Regex> = OnceLock::new();
    let ansi = ANSI.get_or_init(|| Regex::new(r"\x1b\[[0-9;]*[A-Za-z]").expect("ansi regex"));
    ansi.replace_all(text, "")
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("; ")
        .chars()
        .take(300)
        .collect()
}

pub(crate) fn init_github(
    rt: &tokio::runtime::Runtime,
    token: Option<&str>,
    target_repo: &str,
) -> std::result::Result<(GitHub, SecretString, bool), String> {
    let repo: github::Repository = target_repo
        .parse()
        .map_err(|e| format!("invalid target_repo {target_repo}: {e}"))?;
    github::set_upstream(repo);
    match token.filter(|t| !t.trim().is_empty()) {
        Some(t) => {
            let secret = SecretString::from(t.to_owned());
            let client = GitHub::with_optional_token(Some(&secret))
                .map_err(|e| format!("GitHub init failed: {e}"))?;
            Ok((client, secret, false))
        }
        None => {
            let manager = rt
                .block_on(TokenManager::handle(None))
                .map_err(|e| format!("GitHub token required: {e}"))?;
            let client = GitHub::new(&manager).map_err(|e| format!("GitHub init failed: {e}"))?;
            Ok((client, manager.into_token(), true))
        }
    }
}

pub fn apply(items: &[PlanItem], state: &State, options: &ApplyOptions) -> Result<ApplySummary> {
    let run_id = state.start_apply_run(options.plan_label, options.dry_run)?;
    let mut summary = ApplySummary::default();
    let total = items.len();
    let mut handled: Vec<usize> = Vec::new();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let mut github_client: Option<(GitHub, SecretString, bool)> = None;

    if options.dry_run {
        apply_dry_run_concurrent(
            items,
            total,
            run_id,
            state,
            options,
            &rt,
            &mut github_client,
            &mut handled,
            &mut summary,
        )?;
    } else {
        let mut ran_engine = false;
        let mut engine_runs = 0usize;
        for (index, item) in items.iter().enumerate() {
            if options.limit.is_some_and(|limit| engine_runs >= limit) {
                eprintln!("apply: limit of {} item(s) reached", engine_runs);
                break;
            }
            let label = format!(
                "[{}/{total}] {} {}",
                index + 1,
                item.package_id,
                item.version
            );
            if should_skip_by_history(item, state, options, &label, &mut summary) {
                continue;
            }

            handled.push(index);
            let ready_for_network =
                item.checks.as_ref().is_some_and(|c| c.complete()) && !item.urls.is_empty();
            if ready_for_network && github_client.is_none() {
                match init_github(&rt, options.token, options.target_repo) {
                    Ok(client) => github_client = Some(client),
                    Err(detail) => {
                        state.set_apply_result(
                            run_id,
                            &item.package_id,
                            &item.version,
                            "failed",
                            &detail,
                            None,
                        )?;
                        summary.failed += 1;
                        break;
                    }
                }
            }
            let resolved_token = github_client
                .as_ref()
                .map(|(_, secret, _)| secret.expose_secret())
                .or(options.token);
            if options.settings.pr_check && ready_for_network {
                std::thread::sleep(Duration::from_millis(options.settings.search_delay_ms));
            }
            if let Err(reason) = crate::candidate::verify_before_submit(
                item,
                resolved_token,
                options.settings,
                options.target_repo,
            ) {
                eprintln!("{label}: skip: {reason}");
                state.set_apply_result(
                    run_id,
                    &item.package_id,
                    &item.version,
                    "skipped",
                    &reason,
                    None,
                )?;
                summary.skipped += 1;
                continue;
            }

            let (github, resolved_secret, _) = github_client
                .as_ref()
                .expect("github client initialized once checks and URLs are validated");
            let resolved_token = resolved_secret.expose_secret();

            if ran_engine && options.pause_seconds > 0 {
                std::thread::sleep(Duration::from_secs(options.pause_seconds));
            }
            eprintln!(
                "{label}: generating manifests for {} {} ({} URL)",
                item.package_id,
                item.version,
                item.urls.len(),
            );
            state.set_apply_result(run_id, &item.package_id, &item.version, "running", "", None)?;
            ran_engine = true;
            engine_runs += 1;

            // A new folder with a random name, created exclusively and removed
            // when `work_dir` goes out of scope.
            let work_dir = match tempfile::Builder::new().prefix("pkgscout-apply-").tempdir() {
                Ok(work_dir) => work_dir,
                Err(error) => {
                    let detail = format!("could not create a temporary folder: {error}");
                    state.set_apply_result(
                        run_id,
                        &item.package_id,
                        &item.version,
                        "failed",
                        &detail,
                        None,
                    )?;
                    summary.failed += 1;
                    continue;
                }
            };
            let dir = work_dir.path().to_path_buf();
            let ctx = ApplyContext {
                rt: &rt,
                github,
                token: resolved_token,
                options,
            };
            let (status, detail, pr_url) = handle_item(&ctx, item, &dir, &label, &mut summary);
            drop(work_dir);
            state.set_apply_result(
                run_id,
                &item.package_id,
                &item.version,
                &status,
                &detail,
                pr_url.as_deref(),
            )?;
        }
    }

    if github_client
        .as_ref()
        .is_some_and(|(_, _, used_keyring)| *used_keyring)
    {
        TokenManager::unset_default_store();
    }

    state.finish_apply_run(run_id)?;
    for index in handled {
        let item = &items[index];
        let (status, detail) = state
            .apply_result_detail(&item.package_id, &item.version)
            .unwrap_or_default();
        summary.results.push((
            item.package_id.clone(),
            item.version.clone(),
            status,
            detail,
        ));
    }
    Ok(summary)
}

fn should_skip_by_history(
    item: &PlanItem,
    state: &State,
    options: &ApplyOptions,
    label: &str,
    summary: &mut ApplySummary,
) -> bool {
    if options.only_failed
        && state
            .apply_result(&item.package_id, &item.version)
            .map(|(status, _)| status != "failed")
            .unwrap_or(true)
    {
        return true;
    }
    if !options.fresh
        && let Some((status, pr_url)) = state.apply_result(&item.package_id, &item.version)
        && status == "submitted"
    {
        summary.already_done += 1;
        eprintln!(
            "{label}: already submitted{}",
            pr_url.map(|url| format!(" ({url})")).unwrap_or_default()
        );
        return true;
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn apply_dry_run_concurrent(
    items: &[PlanItem],
    total: usize,
    run_id: i64,
    state: &State,
    options: &ApplyOptions,
    rt: &tokio::runtime::Runtime,
    github_client: &mut Option<(GitHub, SecretString, bool)>,
    handled: &mut Vec<usize>,
    summary: &mut ApplySummary,
) -> Result<()> {
    let mut eligible: Vec<usize> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let label = format!(
            "[{}/{total}] {} {}",
            index + 1,
            item.package_id,
            item.version
        );
        if should_skip_by_history(item, state, options, &label, summary) {
            continue;
        }
        let local_ready =
            item.checks.as_ref().is_some_and(|c| c.complete()) && !item.urls.is_empty();
        if !local_ready {
            handled.push(index);
            let reason = crate::candidate::verify_before_submit(
                item,
                options.token,
                options.settings,
                options.target_repo,
            )
            .err()
            .unwrap_or_else(|| "checks incomplete".into());
            eprintln!("{label}: skip: {reason}");
            state.set_apply_result(
                run_id,
                &item.package_id,
                &item.version,
                "skipped",
                &reason,
                None,
            )?;
            summary.skipped += 1;
            continue;
        }
        eligible.push(index);
    }

    if eligible.is_empty() {
        return Ok(());
    }

    if github_client.is_none() {
        match init_github(rt, options.token, options.target_repo) {
            Ok(client) => *github_client = Some(client),
            Err(detail) => {
                let first = &items[eligible[0]];
                handled.push(eligible[0]);
                state.set_apply_result(
                    run_id,
                    &first.package_id,
                    &first.version,
                    "failed",
                    &detail,
                    None,
                )?;
                summary.failed += 1;
                return Ok(());
            }
        }
    }
    let (github, resolved_secret, _) = github_client
        .as_ref()
        .expect("github client initialized for eligible dry-run items");
    let resolved_token = resolved_secret.expose_secret();
    let concurrency = options.settings.parallel.clamp(1, 4);
    let pacer = crate::candidate::Pacer::default();
    let mut engine_runs = 0usize;
    let mut cursor = 0usize;

    while cursor < eligible.len() {
        if options.limit.is_some_and(|limit| engine_runs >= limit) {
            eprintln!("apply: limit of {} item(s) reached", engine_runs);
            break;
        }
        let wave_cap = match options.limit {
            Some(limit) => (limit - engine_runs).min(concurrency),
            None => concurrency,
        };
        let end = (cursor + wave_cap).min(eligible.len());
        let wave = &eligible[cursor..end];
        cursor = end;

        for &index in wave {
            handled.push(index);
            let item = &items[index];
            state.set_apply_result(run_id, &item.package_id, &item.version, "running", "", None)?;
        }

        let pacer_ref = &pacer;
        let outcomes: Vec<(usize, bool, String, String)> = rt.block_on(async {
            stream::iter(wave.iter().copied())
                .map(|index| async move {
                    let item = &items[index];
                    let label = format!(
                        "[{}/{total}] {} {}",
                        index + 1,
                        item.package_id,
                        item.version
                    );
                    let verify_res = tokio::task::block_in_place(|| {
                        if options.settings.pr_check {
                            pacer_ref
                                .search(Duration::from_millis(options.settings.search_delay_ms));
                        }
                        crate::candidate::verify_before_submit(
                            item,
                            Some(resolved_token),
                            options.settings,
                            options.target_repo,
                        )
                    });
                    if let Err(reason) = verify_res {
                        eprintln!("{label}: skip: {reason}");
                        return (index, false, "skipped".to_string(), reason);
                    }

                    eprintln!(
                        "{label}: generating manifests for {} {} ({} URL)",
                        item.package_id,
                        item.version,
                        item.urls.len(),
                    );
                    let work_dir =
                        match tempfile::Builder::new().prefix("pkgscout-apply-").tempdir() {
                            Ok(work_dir) => work_dir,
                            Err(error) => {
                                let detail =
                                    format!("could not create a temporary folder: {error}");
                                return (index, true, "failed".to_string(), detail);
                            }
                        };
                    let (status, detail) =
                        dry_run_single_async(github, item, work_dir.path(), &label, options).await;
                    drop(work_dir);
                    (index, true, status, detail)
                })
                .buffer_unordered(concurrency)
                .collect()
                .await
        });

        for (index, ran, status, detail) in outcomes {
            if ran {
                engine_runs += 1;
            }
            match status.as_str() {
                "dry-run" => summary.dry_run += 1,
                "review" => summary.review += 1,
                "skipped" => summary.skipped += 1,
                _ => summary.failed += 1,
            }
            let item = &items[index];
            state.set_apply_result(
                run_id,
                &item.package_id,
                &item.version,
                &status,
                &detail,
                None,
            )?;
        }
    }
    Ok(())
}

async fn dry_run_single_async(
    github: &GitHub,
    item: &PlanItem,
    dir: &std::path::Path,
    label: &str,
    options: &ApplyOptions<'_>,
) -> (String, String) {
    let mut update = match UpdateVersion::for_apply(
        &item.package_id,
        &item.version,
        &item.urls,
        item.release_notes_url.as_deref(),
        dir.to_path_buf(),
    ) {
        Ok(update) => update,
        Err(err) => {
            let detail = format!("invalid update item: {}", clean_error(&err.to_string()));
            eprintln!("{label}: failed ({detail})");
            return ("failed".into(), detail);
        }
    };

    let mut outcome = update.prepare(github).await.map_err(|e| format!("{e:#}"));
    let mut tries = 1u32;
    while let Err(err) = &outcome {
        let lines = vec![err.clone()];
        if tries > options.retries || !is_temporary_failure(&lines) {
            break;
        }
        let wait = options
            .retry_wait_seconds
            .saturating_mul(1 << (tries - 1).min(6));
        eprintln!(
            "{label}: temporary failure, trying again in {wait}s ({tries}/{})",
            options.retries
        );
        tokio::time::sleep(Duration::from_secs(wait)).await;
        tries += 1;
        outcome = update.prepare(github).await.map_err(|e| format!("{e:#}"));
    }

    if let Err(err) = outcome {
        let detail = format_failure(err, tries);
        eprintln!("{label}: failed ({detail})");
        return ("failed".into(), detail);
    }

    let Some(generated) = crate::shape::find_installer_manifest(dir) else {
        return ("failed".into(), "generated no installer manifest".into());
    };

    let shape_note =
        match crate::shape::newest_installer_manifest(options.repo_root, &item.package_id) {
            Some(current) => match crate::shape::check(&current, &generated) {
                Ok(Some(why)) => {
                    eprintln!("{label}: held: {why}");
                    return ("review".into(), why);
                }
                Ok(None) => "same installer types, architectures and scopes",
                Err(error) => {
                    eprintln!("{label}: shape not checked: {error}");
                    "shape not checked (manifest unreadable)"
                }
            },
            None => "shape not checked (current manifest not in the winget-pkgs clone)",
        };

    (
        "dry-run".into(),
        format!("generated the manifests; {shape_note}"),
    )
}

fn run_retrying<T, F>(
    mut op: F,
    label: &str,
    options: &ApplyOptions,
) -> (std::result::Result<T, String>, u32)
where
    F: FnMut() -> std::result::Result<T, String>,
{
    let mut outcome = op();
    let mut tries = 1u32;
    while let Err(err) = &outcome {
        let lines = vec![err.clone()];
        if tries > options.retries || !is_temporary_failure(&lines) {
            break;
        }
        let wait = options
            .retry_wait_seconds
            .saturating_mul(1 << (tries - 1).min(6));
        eprintln!(
            "{label}: temporary failure, trying again in {wait}s ({tries}/{})",
            options.retries
        );
        std::thread::sleep(Duration::from_secs(wait));
        tries += 1;
        outcome = op();
    }
    (outcome, tries)
}

fn format_failure(err: String, tries: u32) -> String {
    let lines = vec![err.clone()];
    let kind = if is_temporary_failure(&lines) {
        format!("temporary, gave up after {tries} tries; ")
    } else {
        String::new()
    };
    format!("{kind}{}", clean_error(&err))
}

struct ApplyContext<'a> {
    rt: &'a tokio::runtime::Runtime,
    github: &'a GitHub,
    token: &'a str,
    options: &'a ApplyOptions<'a>,
}

/// Generate manifests in-process, check the installer shape, then submit
/// (unless dry run) and close superseded PRs. Returns (status, detail, PR URL).
fn handle_item(
    ctx: &ApplyContext<'_>,
    item: &PlanItem,
    dir: &std::path::Path,
    label: &str,
    summary: &mut ApplySummary,
) -> (String, String, Option<String>) {
    let options = ctx.options;
    let mut update = match UpdateVersion::for_apply(
        &item.package_id,
        &item.version,
        &item.urls,
        item.release_notes_url.as_deref(),
        dir.to_path_buf(),
    ) {
        Ok(update) => update,
        Err(err) => {
            let detail = format!("invalid update item: {}", clean_error(&err.to_string()));
            eprintln!("{label}: failed ({detail})");
            summary.failed += 1;
            return ("failed".into(), detail, None);
        }
    };

    let (prep_outcome, tries) = run_retrying(
        || {
            ctx.rt
                .block_on(update.prepare(ctx.github))
                .map_err(|e| format!("{e:#}"))
        },
        label,
        options,
    );
    let prepared: PreparedUpdate = match prep_outcome {
        Ok(prepared) => prepared,
        Err(err) => {
            let detail = format_failure(err, tries);
            eprintln!("{label}: failed ({detail})");
            summary.failed += 1;
            return ("failed".into(), detail, None);
        }
    };

    let Some(generated) = crate::shape::find_installer_manifest(dir) else {
        summary.failed += 1;
        return (
            "failed".into(),
            "generated no installer manifest".into(),
            None,
        );
    };

    let shape_note =
        match crate::shape::newest_installer_manifest(options.repo_root, &item.package_id) {
            Some(current) => match crate::shape::check(&current, &generated) {
                Ok(Some(why)) => {
                    eprintln!("{label}: held: {why}");
                    summary.review += 1;
                    return ("review".into(), why, None);
                }
                Ok(None) => "same installer types, architectures and scopes",
                Err(error) => {
                    eprintln!("{label}: shape not checked: {error}");
                    "shape not checked (manifest unreadable)"
                }
            },
            None => "shape not checked (current manifest not in the winget-pkgs clone)",
        };

    if options.dry_run {
        summary.dry_run += 1;
        return (
            "dry-run".into(),
            format!("generated the manifests; {shape_note}"),
            None,
        );
    }

    let (submit_outcome, tries) = run_retrying(
        || {
            ctx.rt
                .block_on(update.submit_prepared(ctx.github, &prepared))
                .map_err(|e| format!("{e:#}"))
        },
        label,
        options,
    );
    let pr_url = match submit_outcome {
        Ok(url) => url,
        Err(err) => {
            let detail = format_failure(err, tries);
            eprintln!("{label}: submit failed ({detail})");
            summary.failed += 1;
            return ("failed".into(), detail, None);
        }
    };

    summary.submitted += 1;
    let mut detail = format!("submitted; {shape_note}");
    eprintln!("{label}: submitted {pr_url}");
    if let (true, Some(login)) = (options.close_superseded, options.my_login) {
        match crate::prcheck::close_superseded(
            options.target_repo,
            &item.package_id,
            &item.version,
            &pr_url,
            login,
            ctx.token,
        ) {
            Ok(closed) if !closed.is_empty() => {
                eprintln!("{label}: closed older PRs: {}", closed.join(" "));
                detail.push_str(&format!("; closed older PRs {}", closed.join(" ")));
            }
            Ok(_) => {}
            Err(error) => {
                eprintln!("{label}: could not close older PRs: {error}");
                detail.push_str(&format!("; older PRs not closed ({error})"));
            }
        }
    }
    ("submitted".into(), detail, Some(pr_url))
}

/// Write this run's results as CSV (package, version, status, detail).
pub fn write_report(summary: &ApplySummary, path: &std::path::Path) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let mut writer = csv::Writer::from_path(crate::tmp_sibling(path))?;
    writer.write_record(["package_id", "version", "status", "detail"])?;
    for (package_id, version, status, detail) in &summary.results {
        writer.write_record([package_id, version, status, detail])?;
    }
    writer.flush()?;
    drop(writer);
    crate::commit_tmp(path)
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
pub fn summarize_pr(
    state: &str,
    merged: bool,
    labels: &[String],
    changes_requested: bool,
) -> String {
    if merged {
        return "merged".into();
    }
    if state == "closed" {
        return "closed".into();
    }
    let has = |needle: &str| {
        labels
            .iter()
            .any(|label| label.to_ascii_lowercase().contains(needle))
    };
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
        .set("User-Agent", "pkgscout/0.1 (+pr status)")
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
    let api = format!(
        "https://api.github.com/repos/{}/{}/pulls/{}",
        parts[0], parts[1], parts[3]
    );
    let pull = github_get(&api, token)?;
    let state = pull
        .get("state")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let merged = pull
        .get("merged")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let labels: Vec<String> = pull
        .get("labels")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|label| {
            label
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        })
        .collect();
    // Latest review per reviewer: still asking for changes?
    let mut changes_requested = false;
    if state == "open"
        && let Ok(reviews) = github_get(&format!("{api}/reviews?per_page=100"), token)
    {
        let mut latest: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        for review in reviews.as_array().into_iter().flatten() {
            let who = review
                .pointer("/user/login")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let what = review
                .get("state")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if what != "COMMENTED" {
                latest.insert(who, what);
            }
        }
        changes_requested = latest.values().any(|state| state == "CHANGES_REQUESTED");
    }
    Ok(PrStatus {
        state: summarize_pr(&state, merged, &labels, changes_requested),
        labels,
    })
}

/// `apply --status`: refresh every recorded PR and print what needs you.
pub fn refresh_status(state: &State, token: Option<&str>, json: bool) -> Result<()> {
    let prs = state.submitted_prs()?;
    if prs.is_empty() {
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "total": 0,
                    "counts": {},
                    "merge_rate_percent": null,
                    "problem_labels": {},
                    "attention": [],
                }))?
            );
        } else {
            println!("apply --status: no submitted PRs recorded yet");
        }
        return Ok(());
    }
    let mut counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    let mut attention: Vec<String> = Vec::new();
    let mut attention_json: Vec<serde_json::Value> = Vec::new();
    let mut problem_labels: std::collections::BTreeMap<String, usize> =
        std::collections::BTreeMap::new();
    for (package_id, version, url) in &prs {
        match fetch_pr_status(url, token) {
            Ok(status) => {
                let labels = status.labels.join(", ");
                state.set_pr_state(package_id, version, &status.state, &labels)?;
                *counts.entry(status.state.clone()).or_default() += 1;
                if ["waiting-on-you", "validation-failed", "closed"]
                    .contains(&status.state.as_str())
                {
                    for label in &status.labels {
                        *problem_labels.entry(label.clone()).or_default() += 1;
                    }
                    attention.push(format!(
                        "  {:<18} {package_id} {version} {url} [{labels}]",
                        status.state
                    ));
                    attention_json.push(serde_json::json!({
                        "package_id": package_id,
                        "version": version,
                        "url": url,
                        "state": status.state,
                        "labels": status.labels,
                    }));
                }
            }
            Err(error) => {
                *counts.entry("unknown".into()).or_default() += 1;
                attention.push(format!(
                    "  {:<18} {package_id} {version} {url} ({error})",
                    "unknown"
                ));
                attention_json.push(serde_json::json!({
                    "package_id": package_id,
                    "version": version,
                    "url": url,
                    "state": "unknown",
                    "error": error.to_string(),
                }));
            }
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    let merged = counts.get("merged").copied().unwrap_or(0);
    let closed = counts.get("closed").copied().unwrap_or(0);
    let merge_rate = if merged + closed > 0 {
        Some(100.0 * merged as f64 / (merged + closed) as f64)
    } else {
        None
    };

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "total": prs.len(),
                "counts": counts,
                "merge_rate_percent": merge_rate,
                "problem_labels": problem_labels,
                "attention": attention_json,
            }))?
        );
        return Ok(());
    }

    println!("apply --status: {} PR(s)", prs.len());
    for (status, count) in &counts {
        println!("  {status:<18} {count}");
    }
    if let Some(rate) = merge_rate {
        println!(
            "merge rate: {merged} of {} finished PRs ({rate:.0}%)",
            merged + closed,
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
        assert_eq!(
            summarize_pr("open", false, &labels(&["Needs-Author-Feedback"]), false),
            "waiting-on-you"
        );
        assert_eq!(summarize_pr("open", false, &[], true), "waiting-on-you");
        assert_eq!(
            summarize_pr(
                "open",
                false,
                &labels(&["Validation-Installation-Error"]),
                false
            ),
            "validation-failed"
        );
        assert_eq!(
            summarize_pr("open", false, &labels(&["Azure-Pipeline-Passed"]), false),
            "open"
        );
    }

    #[test]
    fn tells_temporary_failures_apart() {
        let lines = |text: &str| vec![text.to_string()];
        assert!(is_temporary_failure(&lines(
            "Error: error sending request for url (https://api.github.com/graphql)"
        )));
        assert!(is_temporary_failure(&lines(
            "GitHub API rate limit exceeded"
        )));
        assert!(is_temporary_failure(&lines(
            "HTTP status server error (503 Service Unavailable)"
        )));
        assert!(!is_temporary_failure(&lines(
            "Error: Package Foo.Bar does not exist in winget-pkgs"
        )));
        assert!(!is_temporary_failure(&lines(
            "Error: unsupported file extension"
        )));
    }

    #[test]
    fn finds_pr_link_in_output() {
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
    fn failure_text_has_no_colour_codes() {
        let lines = "0: \x1b[91mInno Setup version 7.1.1 is newer\x1b[0m\n  ";
        assert_eq!(clean_error(lines), "0: Inno Setup version 7.1.1 is newer");
    }

    #[test]
    fn builds_in_process_update_request() {
        let update = UpdateVersion::for_apply(
            "A.Pkg",
            "1.1",
            &["https://e.com/a.exe".to_string()],
            None,
            std::path::PathBuf::from("out"),
        );
        assert!(update.is_ok());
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
            repo_root: std::path::Path::new("../winget-pkgs"),
            close_superseded: false,
            my_login: None,
        };
        // A previous run submitted B already.
        state
            .set_apply_result(0, "B.Pkg", "1.1", "submitted", "", Some("u"))
            .unwrap();
        let summary = apply(
            &[item("A.Pkg", None), item("B.Pkg", None)],
            &state,
            &options,
        )
        .unwrap();
        assert_eq!(summary.skipped, 1);
        assert_eq!(summary.already_done, 1);
        assert_eq!(state.apply_result("A.Pkg", "1.1").unwrap().0, "skipped");
        assert_eq!(state.apply_result("B.Pkg", "1.1").unwrap().0, "submitted");
        drop(state);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exit_code_distinguishes_clean_review_and_failure() {
        let clean = ApplySummary {
            dry_run: 2,
            ..Default::default()
        };
        assert_eq!(clean.exit_code(), 0);

        let review = ApplySummary {
            dry_run: 1,
            review: 1,
            ..Default::default()
        };
        assert_eq!(review.exit_code(), 2);

        let failed = ApplySummary {
            review: 1,
            failed: 1,
            ..Default::default()
        };
        assert_eq!(failed.exit_code(), 1);
    }
}

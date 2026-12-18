//! `dead-urls`: check installer URLs of all of winget-pkgs over time, list
//! versions whose files have been gone for a month, and optionally run
//! in-process removals with SQLite state tracking.

use crate::*;

#[derive(clap::Args)]
pub struct DeadUrlArgs {
    /// winget-pkgs clone. Default: `repo_root` in the config file
    #[arg(long)]
    pub repo_root: Option<PathBuf>,
    /// State database. Default: `db` in the config file
    #[arg(long)]
    pub db: Option<PathBuf>,
    /// Check at most this many URLs in this run
    #[arg(long, default_value_t = 4000)]
    pub max_urls: usize,
    /// Stop starting new checks after this many minutes
    #[arg(long, default_value_t = 15.0)]
    pub minutes: f64,
    /// Only write the reports from earlier checks; no requests
    #[arg(long)]
    pub report_only: bool,
    /// Folder for dead_urls.csv, dead_versions.csv and dead_remove_commands.txt
    #[arg(long, default_value = "data")]
    pub out: PathBuf,
    /// Execute dead-version removals in-process (dry run unless --yes is also passed)
    #[arg(long)]
    pub apply: bool,
    /// Submit removal pull requests when combined with --apply
    #[arg(long)]
    pub yes: bool,
    /// Process at most N dead versions when running --apply
    #[arg(long)]
    pub limit: Option<usize>,
    /// Only remove dead versions matching comma-separated package patterns (`Foo.*,Bar.App`)
    #[arg(long)]
    pub only: Option<String>,
    /// Print recorded dead-URL removal results from SQLite and exit
    #[arg(long)]
    pub log: bool,
    /// Emit structured JSON to stdout
    #[arg(long)]
    pub json: bool,
}

pub fn run(args: DeadUrlArgs) -> Result<u8> {
    let config = settings();
    let state = State::open(&db_path(args.db))?;

    if args.log {
        let rows = state.removal_results()?;
        if args.json {
            let items: Vec<serde_json::Value> = rows
                .into_iter()
                .map(|[package_id, version, status, detail, updated_at]| {
                    serde_json::json!({
                        "package_id": package_id,
                        "version": version,
                        "status": status,
                        "detail": detail,
                        "updated_at": updated_at,
                    })
                })
                .collect();
            println!("{}", serde_json::to_string_pretty(&items)?);
        } else {
            println!("dead-urls removal log: {} item(s)", rows.len());
            for [package_id, version, status, detail, at] in rows {
                println!("  {at}  {status:<9} {package_id} {version} {detail}");
            }
        }
        return Ok(0);
    }

    let repo_root = args.repo_root.unwrap_or_else(|| config.repo_root.clone());
    let rules = config.dead_urls.clone();

    let started = std::time::Instant::now();
    // (package, version, URL lower-cased) for every installer entry.
    let entries: Vec<(String, String, String)> = vanity::read_full_entries(&repo_root)
        .into_iter()
        .filter(|(_, _, url, _, _)| url.starts_with("http://") || url.starts_with("https://"))
        .map(|(package_id, version, url, _, _)| (package_id, version, url.to_ascii_lowercase()))
        .collect();
    let urls: std::collections::HashSet<String> =
        entries.iter().map(|(_, _, url)| url.clone()).collect();
    eprintln!(
        "dead-urls: {} installer entries, {} distinct URLs ({:.1}s)",
        entries.len(),
        urls.len(),
        started.elapsed().as_secs_f64()
    );
    let pruned = state.prune_url_health(&urls)?;
    if pruned > 0 {
        eprintln!("dead-urls: forgot {pruned} URLs no manifest uses any more");
    }

    if !args.report_only {
        let (checked, failed) = deadurl::run_checks(
            &state,
            &urls,
            &deadurl::RunOptions {
                max_urls: args.max_urls,
                minutes: args.minutes,
                workers: rules.workers,
                per_host: rules.per_host,
                timeout_seconds: rules.timeout_seconds,
                failing_hours: rules.failing_hours,
                healthy_days: rules.healthy_days,
            },
        )?;
        eprintln!("dead-urls: {checked} checked this run, {failed} failed");
    }

    let known = state.url_health_all();
    let verdict_rules = deadurl::Rules {
        fail_days: rules.fail_days,
        min_failed_days: rules.min_failed_days,
    };
    std::fs::create_dir_all(&args.out)?;

    // Every URL in a run of failures, with everyone who uses it.
    let mut users: HashMap<String, Vec<String>> = HashMap::new();
    for (package_id, version, url) in &entries {
        users
            .entry(url.clone())
            .or_default()
            .push(format!("{package_id}@{version}"));
    }
    let mut failing: Vec<(&String, &state::UrlHealth)> = known
        .iter()
        .filter(|(url, health)| health.fail_since.is_some() && urls.contains(*url))
        .collect();
    failing.sort_by(|a, b| {
        a.1.fail_since
            .unwrap_or(0.0)
            .total_cmp(&b.1.fail_since.unwrap_or(0.0))
            .then_with(|| a.0.cmp(b.0))
    });
    let mut writer = csv::Writer::from_path(args.out.join("dead_urls.csv"))?;
    writer.write_record([
        "url",
        "verdict",
        "failing_since",
        "failed_days",
        "failed_checks",
        "last_error",
        "users",
        "used_by",
    ])?;
    let (mut dead_urls, mut failing_urls, mut watching) = (0, 0, 0);
    for (url, health) in &failing {
        let verdict = deadurl::verdict(health, verdict_rules);
        match verdict {
            Some("dead") => dead_urls += 1,
            Some(_) => failing_urls += 1,
            None => watching += 1,
        }
        let used = users.get(*url).cloned().unwrap_or_default();
        writer.write_record([
            url.as_str(),
            verdict.unwrap_or("watching"),
            &deadurl::date(health.fail_since.unwrap_or(0.0)),
            &health.failed_days.to_string(),
            &health.failed_checks.to_string(),
            &health.last_error,
            &used.len().to_string(),
            &used.join(" "),
        ])?;
    }
    writer.flush()?;

    let mut rows = deadurl::version_rows(&entries, &known, verdict_rules);
    let mut writer = csv::Writer::from_path(args.out.join("dead_versions.csv"))?;
    writer.write_record([
        "package_id",
        "version",
        "verdict",
        "failing_since",
        "whole_package",
        "errors",
    ])?;
    for row in &rows {
        writer.write_record([
            row.package_id.as_str(),
            &row.version,
            row.verdict,
            &deadurl::date(row.since),
            &row.whole_package.to_string(),
            &row.errors.join("; "),
        ])?;
    }
    writer.flush()?;
    let commands: Vec<String> = rows
        .iter()
        .filter(|row| row.verdict == "dead")
        .map(deadurl::remove_command)
        .collect();
    std::fs::write(
        args.out.join("dead_remove_commands.txt"),
        commands
            .iter()
            .map(|line| format!("{line}\n"))
            .collect::<String>(),
    )?;

    let checked_ever = known.keys().filter(|url| urls.contains(*url)).count();
    let whole_packages = rows
        .iter()
        .filter(|row| row.verdict == "dead" && row.whole_package)
        .map(|row| row.package_id.to_ascii_lowercase())
        .collect::<std::collections::HashSet<_>>()
        .len();
    let look_at = rows.iter().filter(|row| row.verdict != "dead").count();

    let removal_summary = if args.apply {
        if let Some(only) = &args.only {
            let patterns: Vec<&str> = only
                .split(',')
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .collect();
            rows.retain(|row| {
                patterns
                    .iter()
                    .any(|p| config::glob_matches(p, &row.package_id))
            });
        }
        if !args.yes {
            eprintln!(
                "dead-urls --apply: dry run (verifies upstream & duplicate PRs without submitting); pass --yes to submit"
            );
        }
        let token = config.token();
        Some(deadurl::apply_removals(
            &rows,
            &state,
            &deadurl::RemovalApplyOptions {
                submit: args.yes,
                limit: args.limit,
                token: token.as_deref(),
                target_repo: &config.target_repo,
                pause_seconds: config.apply.pause_seconds,
                search_delay_ms: config.plan.search_delay_ms,
            },
        )?)
    } else {
        None
    };

    let exit_code = if removal_summary.as_ref().is_some_and(|s| s.failed > 0) {
        1
    } else {
        0
    };

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "total_distinct_urls": urls.len(),
                "checked_at_least_once": checked_ever,
                "watching": watching,
                "failing_not_proof": failing_urls,
                "dead_urls": dead_urls,
                "versions_to_remove": commands.len(),
                "whole_packages_dead": whole_packages,
                "versions_to_inspect": look_at,
                "removal_apply": removal_summary,
            }))?
        );
    } else {
        println!(
            "dead-urls: {checked_ever} of {} URLs checked at least once; {watching} failing for less than {} days, \
             {failing_urls} failing for longer (not proof), {dead_urls} dead; {} versions to remove ({whole_packages} whole packages), \
             {look_at} more to look at",
            urls.len(),
            rules.fail_days,
            commands.len(),
        );
        if let Some(rem) = &removal_summary {
            println!(
                "dead-urls --apply: {} submitted, {} dry-run, {} skipped, {} failed, {} already submitted (log: dead-urls --log)",
                rem.submitted, rem.dry_run, rem.skipped, rem.failed, rem.already_done
            );
        }
    }
    Ok(exit_code)
}

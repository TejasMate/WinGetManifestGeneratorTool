//! `apply`: run planned update commands (dry run unless `--yes`) and track their PRs.

use crate::*;

#[derive(clap::Args)]
pub struct ApplyArgs {
    #[arg(long, default_value = "data/plan.json")]
    pub plan: PathBuf,
    /// Really submit pull requests
    #[arg(long)]
    pub yes: bool,
    /// State database for the run log. Default: `db` in the config file
    #[arg(long)]
    pub db: Option<PathBuf>,
    /// Try every item again, even ones already submitted
    #[arg(long)]
    pub fresh: bool,
    /// Print the saved run log and exit
    #[arg(long)]
    pub log: bool,
    /// Fetch the current state of every submitted PR (merged, closed,
    /// waiting on you, validation failed) and exit
    #[arg(long)]
    pub status: bool,
    /// Run only the items whose last result was `failed`
    #[arg(long)]
    pub only_failed: bool,
    /// Process at most N items
    #[arg(long)]
    pub limit: Option<usize>,
    /// Write this run's results to a CSV (package, version, status, detail)
    #[arg(long)]
    pub report: Option<PathBuf>,
    /// Only these packages: comma-separated ids, `*` matches anything
    /// (`Microsoft.*,Foo.Bar`)
    #[arg(long)]
    pub only: Option<String>,
    /// Emit structured JSON to stdout
    #[arg(long)]
    pub json: bool,
}

pub fn run(args: ApplyArgs) -> Result<u8> {
    let ApplyArgs {
        plan,
        yes,
        db,
        fresh,
        log,
        status,
        only_failed,
        limit,
        report,
        only,
        json,
    } = args;
    let state = State::open(&db_path(db))?;
    if status {
        applyrun::refresh_status(&state, settings().token().as_deref(), json)?;
        return Ok(0);
    }
    if log {
        let rows = state.apply_results()?;
        if json {
            let items: Vec<serde_json::Value> = rows
                .into_iter()
                .map(
                    |[package_id, version, status, detail, pr_url, updated_at]| {
                        serde_json::json!({
                            "package_id": package_id,
                            "version": version,
                            "status": status,
                            "detail": detail,
                            "pr_url": if pr_url.is_empty() { None } else { Some(pr_url) },
                            "updated_at": updated_at,
                        })
                    },
                )
                .collect();
            println!("{}", serde_json::to_string_pretty(&items)?);
        } else {
            println!("apply log: {} item(s)", rows.len());
            for [package_id, version, status, detail, pr_url, at] in rows {
                println!("  {at}  {status:<9} {package_id} {version} {pr_url} {detail}");
            }
        }
        return Ok(0);
    }

    let body =
        std::fs::read_to_string(&plan).with_context(|| format!("reading {}", plan.display()))?;
    let mut items: Vec<planner::PlanItem> = serde_json::from_str(&body)?;
    if let Some(only) = &only {
        let patterns: Vec<&str> = only
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .collect();
        items.retain(|item| {
            patterns
                .iter()
                .any(|p| config::glob_matches(p, &item.package_id))
        });
        eprintln!("apply: {} item(s) match --only {only}", items.len());
    }
    let config = settings();
    let token = config.token();
    let my_login = config.my_login();
    if !yes {
        eprintln!(
            "apply: dry run (manifests are written locally, nothing is submitted); pass --yes to submit"
        );
    }
    let label = plan.display().to_string();
    let summary = applyrun::apply(
        &items,
        &state,
        &applyrun::ApplyOptions {
            dry_run: !yes,
            pause_seconds: config.apply.pause_seconds,
            fresh,
            only_failed,
            limit,
            retries: config.apply.retries,
            retry_wait_seconds: config.apply.retry_wait_seconds,
            token: token.as_deref(),
            settings: &config.plan,
            target_repo: &config.target_repo,
            plan_label: &label,
            repo_root: &config.repo_root,
            close_superseded: config.apply.close_superseded,
            my_login: my_login.as_deref(),
        },
    )?;
    if let Some(path) = &report {
        applyrun::write_report(&summary, path)?;
    }
    if json {
        let results: Vec<serde_json::Value> = summary
            .results
            .iter()
            .map(|(package_id, version, status, detail)| {
                serde_json::json!({
                    "package_id": package_id,
                    "version": version,
                    "status": status,
                    "detail": detail,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "submitted": summary.submitted,
                "dry_run": summary.dry_run,
                "review": summary.review,
                "failed": summary.failed,
                "skipped": summary.skipped,
                "already_done": summary.already_done,
                "exit_code": summary.exit_code(),
                "results": results,
            }))?
        );
    } else {
        println!(
            "apply: {} submitted, {} dry-run, {} held for review, {} failed, {} skipped, {} already submitted (run log: apply --log)",
            summary.submitted,
            summary.dry_run,
            summary.review,
            summary.failed,
            summary.skipped,
            summary.already_done
        );
    }
    Ok(summary.exit_code())
}

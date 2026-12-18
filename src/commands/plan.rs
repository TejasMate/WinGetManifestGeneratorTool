//! `plan`: turn sweep results into update commands after the shared candidate checks.

use crate::*;

#[derive(clap::Args)]
pub struct PlanArgs {
    #[arg(long, default_value = "data/UpstreamNewer.csv")]
    pub csv: PathBuf,
    #[arg(long, default_value = "data")]
    pub out: PathBuf,
    /// winget-pkgs clone. Default: `repo_root` in the config file, else ../winget-pkgs
    #[arg(long)]
    pub repo_root: Option<PathBuf>,
    /// Resolve installer URLs from the GitHub API (spends quota)
    #[arg(long)]
    pub urls: bool,
    #[arg(long)]
    pub limit: Option<usize>,
    /// Include packages flagged for a vanity URL
    #[arg(long)]
    pub allow_vanity: bool,
    /// Do not compare new URLs with the current URLs
    #[arg(long)]
    pub no_current_check: bool,
    /// Environment variable with the GitHub token. Default: `token_env`
    /// in the config file, else GITHUB_TOKEN
    #[arg(long)]
    pub token_env: Option<String>,
    /// Allow releases GitHub marks as prerelease
    #[arg(long)]
    pub allow_prerelease: bool,
    /// Do not search winget-pkgs for an existing PR with this version
    #[arg(long)]
    pub no_pr_check: bool,
    /// State database, for saved plan results. Default: `db` in the config file
    #[arg(long)]
    pub db: Option<PathBuf>,
    /// Check at most N candidates over the network; the rest wait for the next run
    #[arg(long)]
    pub max_checks: Option<usize>,
    /// Skip releases younger than this (overrides plan.min_release_age_hours)
    #[arg(long)]
    pub min_release_age_hours: Option<f64>,
    /// Ignore saved plan results and check every candidate again
    #[arg(long)]
    pub force: bool,
}

pub fn run(args: PlanArgs) -> Result<()> {
    let PlanArgs { csv, out, repo_root, urls, limit, allow_vanity, no_current_check, token_env, allow_prerelease, no_pr_check, db, max_checks, min_release_age_hours, force } = args;
        let repo_root = root(repo_root);
        let config = settings();
        let token_env = token_env.unwrap_or_else(|| config.token_env.clone());
        let candidates = planner::read_candidates(&csv)?;
        let token = std::env::var(&token_env)
            .ok()
            .filter(|value| !value.trim().is_empty());
        if urls && token.is_none() {
            eprintln!(
                "warning: {token_env} is not set; GitHub API calls will be unauthenticated"
            );
        }
        if !urls {
            eprintln!(
                "warning: without --urls the commands have no installer URLs; update needs --urls, so apply will skip them"
            );
        }
        // Saved results only matter when URLs are resolved.
        let cache = if urls { Some(State::open(&db_path(db))?) } else { None };
        let current = match &cache {
            // The index already knows each package's newest manifest.
            Some(state) => {
                let wanted: std::collections::HashSet<String> = candidates
                    .iter()
                    .map(|candidate| candidate.package_id.to_ascii_lowercase())
                    .collect();
                let from_index: HashMap<String, planner::CurrentManifest> = state
                    .cached_index()?
                    .into_iter()
                    .filter(|package| wanted.contains(&package.package_id.to_ascii_lowercase()))
                    .filter_map(|package| {
                        let text = std::fs::read_to_string(&package.manifest_path).ok()?;
                        Some((
                            package.package_id.to_ascii_lowercase(),
                            (package.winget_version, assets::parse_current(&text)),
                        ))
                    })
                    .collect();
                if from_index.is_empty() {
                    current_manifests_for(&candidates, &repo_root)
                } else {
                    from_index
                }
            }
            None => HashMap::new(),
        };
        // Non-GitHub sources come from the index (`gitlab:<url>` etc.).
        let extra_sources: HashMap<String, String> = match &cache {
            Some(state) => {
                let mut packages = state.cached_index()?;
                crate::rules::apply(&mut packages);
                packages
            }
                .into_iter()
                .filter(|package| !package.extra_source.is_empty())
                .map(|package| (package.package_id.to_ascii_lowercase(), package.extra_source))
                .collect(),
            None => HashMap::new(),
        };
        // All open PRs once per run, for local duplicate checks.
        // Fetched inside the plan, and only when a candidate needs a
        // check: a run with nothing new makes no network calls.
        let open_prs = None;
        let fetch_open_prs = urls && config.plan.pr_check && !no_pr_check && token.is_some();
        let mut plan_settings = config.plan.clone();
        plan_settings.allow_prerelease |= allow_prerelease;
        plan_settings.pr_check &= !no_pr_check;
        if let Some(hours) = min_release_age_hours {
            plan_settings.min_release_age_hours = hours;
        }
        let plan_started = std::time::Instant::now();
        let (items, skipped, new_items) = planner::build_plan_with_options(
            &candidates,
            token.as_deref(),
            planner::PlanOptions {
                resolve_urls: urls,
                limit,
                allow_vanity,
                check_current_urls: !no_current_check,
                current,
                settings: plan_settings,
                target_repo: config.target_repo.clone(),
                max_checks,
                force,
                extra_sources,
                my_login: config.my_login(),
                fixed_releases: HashMap::new(),
                open_prs,
                fetch_open_prs,
                pacer: Default::default(),
            },
            cache.as_ref(),
        );
        let (json_path, text_path) = planner::write_plan(&items, &out)?;
        let skipped_path = planner::write_skipped(&skipped, &out)?;
        let new_path = planner::write_new(&new_items, &out)?;
        if let Some(state) = &cache {
            let deferred = skipped.iter().filter(|row| row.reason.starts_with("deferred")).count();
            let _ = state.record_run(
                "plan",
                &serde_json::json!({
                    "candidates": candidates.len(),
                    "planned": items.len(),
                    "new": new_items.len(),
                    "skipped": skipped.len() - deferred,
                    "deferred": deferred,
                    "seconds": plan_started.elapsed().as_secs_f64().round(),
                }),
            );
        }
        println!(
            "plan: {} candidates -> {} planned, {} skipped",
            candidates.len(),
            items.len(),
            skipped.len()
        );
        println!("      plan    : {}", json_path.display());
        println!("      commands: {}", text_path.display());
        println!("      skipped : {} (reason per package)", skipped_path.display());
        println!(
            "      new     : {} ({} new since the last run)",
            new_path.display(),
            new_items.len()
        );
        Ok(())
}

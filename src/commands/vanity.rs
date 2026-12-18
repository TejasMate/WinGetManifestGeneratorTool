//! `vanity`: find versions in winget-pkgs that upstream never released.

use crate::*;

#[derive(clap::Args)]
pub struct VanityArgs {
    /// winget-pkgs clone. Default: `repo_root` in the config file, else ../winget-pkgs
    #[arg(long)]
    pub repo_root: Option<PathBuf>,
    /// Kept so older commands still work: the live check is now the default.
    #[arg(long, hide = true, conflicts_with = "skip_live_check")]
    pub verify_live: bool,
    /// With --removal-plan: do not download the shared files. The plan then
    /// only reflects the manifests and can list versions that still work.
    /// Without this flag each file is downloaded and only rows where the live
    /// file matches the newest version are kept; held rows go to
    /// <plan>.held.csv with the reason.
    #[arg(long, conflicts_with = "live_limit")]
    pub skip_live_check: bool,
    /// Check the live file for at most N rows (the rest are held)
    #[arg(long)]
    pub live_limit: Option<usize>,
    /// Legacy CSV file path. No file is written when neither --out nor
    /// --output is given. --output wins over --out when both are given.
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Write the duplicate-URL CSV to this file only.
    #[arg(long)]
    pub output: Option<PathBuf>,
    /// State database. Default: `db` in the config file, else data/upstream_state.db
    #[arg(long)]
    pub db: Option<PathBuf>,
    /// Write only the removal plan (plus the --output CSV if given)
    #[arg(long)]
    pub removal_plan: Option<PathBuf>,
    /// Write the same URL in more than one package
    #[arg(long)]
    pub cross_package: Option<PathBuf>,
    /// Write one-version packages with a risky URL
    #[arg(long)]
    pub unversioned: Option<PathBuf>,
    /// Check GitHub for an existing removal PR per folder
    #[arg(long)]
    pub pr_check: Option<PathBuf>,
    /// Limit the PR check to the first N removal rows
    #[arg(long)]
    pub pr_check_limit: Option<usize>,
    /// Read removal rows from this CSV instead of scanning
    #[arg(long)]
    pub pr_check_csv: Option<PathBuf>,
    /// Scan again even when the winget-pkgs commit is unchanged
    #[arg(long)]
    pub force_scan: bool,
    /// Reuse saved GitHub search results from the database
    #[arg(long)]
    pub pr_cache: bool,
    /// Ignore saved GitHub search results and fetch again
    #[arg(long)]
    pub pr_force: bool,
    /// Refresh saved PR results older than this many hours
    #[arg(long)]
    pub pr_max_age_hours: Option<f64>,
}

pub fn run(args: VanityArgs) -> Result<()> {
    let VanityArgs { repo_root, verify_live: _, skip_live_check, live_limit, out, output, db, removal_plan, cross_package, unversioned, pr_check, pr_check_limit, pr_check_csv, force_scan, pr_cache, pr_force, pr_max_age_hours } = args;
        let (repo_root, db) = (root(repo_root), db_path(db));
        let started = std::time::Instant::now();
        if let (Some(path), Some(csv_path)) = (&pr_check, &pr_check_csv) {
            let rows = read_removal_rows(csv_path)?;
            let token = settings().token();
            let prdb = State::open(&db)?;
            let checked = prcheck::check_rows_cached(
                &rows,
                &settings().target_repo,
                token.as_deref(),
                pr_check_limit,
                Some(&prdb),
                pr_cache,
                pr_force,
                pr_max_age_hours,
            );
            write_pr_check(path, &checked)?;
            write_proof_note(path, serde_json::json!({"rows": checked.len()}));
            let open = checked.iter().filter(|row| row.status == "open").count();
            let merged = checked.iter().filter(|row| row.status == "merged").count();
            let none = checked.iter().filter(|row| row.status == "none").count();
            let errors = checked.iter().filter(|row| row.status == "error").count();
            println!(
                "  PR check rows          : {} (open {} merged {} none {} error {}) ({})",
                checked.len(),
                open,
                merged,
                none,
                errors,
                path.display()
            );
            return Ok(());
        }
        let output_path = vanity_file_output(&out, &output);
        // Fast path: same commit and clean tree, and no extra file needs a
        // fresh read. Reuse counts from the database set. A CSV write from
        // cache is not possible (rows are not stored), so --output forces a scan.
        let needs_entries = removal_plan.is_some()
            || cross_package.is_some()
            || unversioned.is_some()
            || pr_check.is_some();
        let state = State::open(&db)?;
        let cached_packages: Vec<String> = state.vanity_packages().unwrap_or_default();
        let commit = repo_commit(&repo_root);
        let can_skip = !force_scan
            && output_path.is_none()
            && !needs_entries
            && !cached_packages.is_empty()
            && cache_hit(&state, "vanity_commit", &commit);
        if can_skip {
            eprintln!(
                "vanity: {} packages from database cache (commit unchanged, scan skipped)",
                cached_packages.len()
            );
            warn_cache_reuse();
            println!();
            println!("Duplicate URL scan");
            match stored_vanity_counts(&state) {
                Some(counts) => {
                    println!(
                        "  files scanned           : {} (stored from last scan)",
                        counts.get("files").and_then(|v| v.as_u64()).unwrap_or(0)
                    );
                    println!(
                        "  installer entries       : {} (stored from last scan)",
                        counts.get("entries").and_then(|v| v.as_u64()).unwrap_or(0)
                    );
                    println!(
                        "  package+URL groups      : {} (stored from last scan)",
                        counts.get("groups").and_then(|v| v.as_u64()).unwrap_or(0)
                    );
                    println!(
                        "  different-hash cases    : {} (stored from last scan)",
                        counts
                            .get("different_hash")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0)
                    );
                    println!(
                        "  packages affected       : {} (stored from last scan)",
                        counts.get("packages").and_then(|v| v.as_u64()).unwrap_or(0)
                    );
                    println!(
                        "  distinct old versions   : {} (stored from last scan)",
                        counts
                            .get("old_versions")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0)
                    );
                }
                None => {
                    // Old cache with no stored counts: print only the package count.
                    println!("  files scanned           : 0 (cache)");
                    println!("  installer entries       : 0 (cache)");
                    println!("  package+URL groups      : 0 (cache)");
                    println!(
                        "  packages affected       : {} (from database cache)",
                        cached_packages.len()
                    );
                    println!("  different-hash cases    : not stored (run --force-scan to restore counts)");
                    println!("  distinct old versions   : not stored (run --force-scan to restore counts)");
                }
            }
            println!(
                "  elapsed                 : {:.2}s",
                started.elapsed().as_secs_f64()
            );
            println!("  written                 : none (counts only)");
            return Ok(());
        }
        let stats = vanity::scan_with_state(&repo_root.join("manifests"), Some(&state))?;
        // Database work always runs. The CSV file is written only
        // when --output or legacy --out is given.
        {
            let values: Vec<String> = stats
                .rows
                .iter()
                .map(|row| row.package_id.to_ascii_lowercase())
                .collect::<std::collections::HashSet<_>>()
                .into_iter()
                .collect();
            state.save_vanity_packages(&values)?;
            save_vanity_counts(&state, &stats);
            stamp_cache(&state, "vanity_commit", &commit);
        }
        if let Some(path) = &output_path {
            vanity::write_scan_csv(&stats.rows, path)?;
            write_proof_note(
                path,
                serde_json::json!({
                    "commit": commit,
                    "different_hash": stats.different_hash,
                    "packages": stats.packages,
                    "old_versions": stats.old_versions,
                    "unreadable": stats.unreadable.len(),
                }),
            );
        }
        if removal_plan.is_some()
            || cross_package.is_some()
            || unversioned.is_some()
            || pr_check.is_some()
        {
            let entries = vanity::read_full_entries(&repo_root);
            if let Some(path) = &removal_plan {
                ensure_parent(path)?;
                let mut rows = vanity::removal_plan(entries.clone());
                if skip_live_check {
                    eprintln!(
                        "warning: --skip-live-check: the plan was not compared with the live files and can list versions that still work"
                    );
                } else {
                    let (safe, held) = vanity::verify_live(rows, &entries, live_limit);
                    let held_path = path.with_extension("held.csv");
                    write_removal_csv(&held_path, &held)?;
                    println!(
                        "  live check: {} safe to remove, {} held ({})",
                        safe.len(),
                        held.len(),
                        held_path.display()
                    );
                    rows = safe;
                }
                write_removal_csv(path, &rows)?;
                println!(
                    "  removal plan folders   : {} ({})",
                    rows.len(),
                    path.display()
                );
            }
            if let Some(path) = &cross_package {
                ensure_parent(path)?;
                let rows = vanity::cross_package_rows(&entries);
                let mut writer = csv::Writer::from_path(path)?;
                writer.write_record(["InstallerUrl", "PackageCount", "PackageIdentifiers"])?;
                for row in &rows {
                    writer.write_record([
                        row.url.as_str(),
                        row.count.to_string().as_str(),
                        row.packages.join(";").as_str(),
                    ])?;
                }
                writer.flush()?;
                println!(
                    "  cross-package URLs     : {} ({})",
                    rows.len(),
                    path.display()
                );
            }
            if let Some(path) = &unversioned {
                ensure_parent(path)?;
                let rows = vanity::unversioned_packages(&entries);
                let mut writer = csv::Writer::from_path(path)?;
                writer.write_record([
                    "PackageIdentifier",
                    "Version",
                    "InstallerUrls",
                    "Reason",
                ])?;
                for (package_id, version, urls) in &rows {
                    writer.write_record([
                        package_id.as_str(),
                        version.as_str(),
                        urls.join(";").as_str(),
                        "URL has latest/current/stable/newest or no digit",
                    ])?;
                }
                writer.flush()?;
                println!(
                    "  unversioned packages   : {} ({})",
                    rows.len(),
                    path.display()
                );
            }
            if let Some(path) = &pr_check {
                let plan_rows = vanity::removal_plan(entries.clone());
                let token = settings().token();
                let rows = prcheck::check_rows_cached(
                    &plan_rows,
                    &settings().target_repo,
                    token.as_deref(),
                    pr_check_limit,
                    Some(&state),
                    pr_cache,
                    pr_force,
                    pr_max_age_hours,
                );
                write_pr_check(path, &rows)?;
                write_proof_note(path, serde_json::json!({"rows": rows.len()}));
                let open = rows.iter().filter(|row| row.status == "open").count();
                let merged = rows.iter().filter(|row| row.status == "merged").count();
                let none = rows.iter().filter(|row| row.status == "none").count();
                let errors = rows.iter().filter(|row| row.status == "error").count();
                println!(
                    "  PR check rows          : {} (open {} merged {} none {} error {}) ({})",
                    rows.len(),
                    open,
                    merged,
                    none,
                    errors,
                    path.display()
                );
            }
        }
        println!();
        println!("Duplicate URL scan");
        println!("  files scanned           : {}", stats.files);
        println!("  installer entries       : {}", stats.entries);
        println!("  package+URL groups      : {}", stats.groups);
        println!("  different-hash cases    : {}", stats.different_hash);
        println!("  packages affected       : {}", stats.packages);
        println!("  distinct old versions   : {}", stats.old_versions);
        println!("  unreadable files        : {}", stats.unreadable.len());
        for (path, reason) in stats.unreadable.iter().take(10) {
            eprintln!("  unreadable: {path} ({reason})");
        }
        if stats.unreadable.len() > 10 {
            eprintln!("  unreadable: {} more not shown", stats.unreadable.len() - 10);
        }
        println!(
            "  elapsed                 : {:.2}s",
            started.elapsed().as_secs_f64()
        );
        println!(
            "  written                 : {}",
            match &output_path {
                Some(path) => path.display().to_string(),
                None => "none (counts only)".to_string(),
            }
        );
        Ok(())
}

//! `health`, `recheck-plan` and `removal-script`: checks on the data and on removal plans.

use crate::*;

pub(crate) fn cmd_health(repo_root: PathBuf, db: PathBuf, json: bool) -> Result<()> {
    let manifests = repo_root.join("manifests");
    let manifests_found = manifests.is_dir();
    let commit = repo_commit(&repo_root);
    let db_exists = db.exists();
    let lock_path = state::lock_path_for(&db);
    let lock_exists = lock_path.exists();

    if json {
        let mut stamps = serde_json::Map::new();
        let (db_ok, db_error, index_cached, vanity_cached, file_cache_rows, last_vanity) =
            match State::open_read_only(&db) {
                Ok(state) => {
                    for key in [
                        "index_commit",
                        "vanity_commit",
                        "vanity_built_at",
                        "index_built_at",
                    ] {
                        let val = state
                            .get_meta(key)
                            .ok()
                            .flatten()
                            .map(serde_json::Value::String)
                            .unwrap_or(serde_json::Value::Null);
                        stamps.insert(key.to_string(), val);
                    }
                    (
                        true,
                        None,
                        state.cached_index().map(|v| v.len()).unwrap_or(0),
                        state.vanity_packages().map(|v| v.len()).unwrap_or(0),
                        state.file_cache_count(),
                        stored_vanity_counts(&state),
                    )
                }
                Err(err) => (false, Some(err.to_string()), 0, 0, 0, None),
            };
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "repo_root": repo_root.display().to_string(),
                "manifests_found": manifests_found,
                "repo_commit": commit,
                "database": db.display().to_string(),
                "database_exists": db_exists,
                "database_lock": lock_path.display().to_string(),
                "database_locked": lock_exists,
                "database_open_ok": db_ok,
                "database_error": db_error,
                "index_packages_cached": index_cached,
                "vanity_packages_cached": vanity_cached,
                "file_cache_rows": file_cache_rows,
                "stamps": stamps,
                "last_vanity_scan": last_vanity,
            }))?
        );
        return Ok(());
    }

    println!("health check");
    println!(
        "  repo root               : {} ({})",
        repo_root.display(),
        if manifests_found {
            "manifests folder found"
        } else {
            "manifests folder NOT found"
        }
    );
    println!(
        "  repo commit             : {}",
        commit.as_deref().unwrap_or("none (not a git copy)")
    );
    println!(
        "  database                : {} ({})",
        db.display(),
        if db_exists {
            "exists"
        } else {
            "missing (a run will create it)"
        }
    );
    println!(
        "  database lock           : {} ({})",
        lock_path.display(),
        if lock_exists {
            "present: another run may be active"
        } else {
            "not present"
        }
    );
    match State::open_read_only(&db) {
        Ok(state) => {
            println!(
                "  index packages cached   : {}",
                state.cached_index().map(|v| v.len()).unwrap_or(0)
            );
            println!(
                "  vanity packages cached  : {}",
                state.vanity_packages().map(|v| v.len()).unwrap_or(0)
            );
            println!("  per-file cache rows     : {}", state.file_cache_count());
            for key in [
                "index_commit",
                "vanity_commit",
                "vanity_built_at",
                "index_built_at",
            ] {
                match state.get_meta(key) {
                    Ok(Some(value)) => println!("  stamp {key:<18}: {value}"),
                    _ => println!("  stamp {key:<18}: not set"),
                }
            }
            match stored_vanity_counts(&state) {
                Some(counts) => println!(
                    "  last vanity scan        : files {} entries {} different-hash {}",
                    counts.get("files").and_then(|v| v.as_u64()).unwrap_or(0),
                    counts.get("entries").and_then(|v| v.as_u64()).unwrap_or(0),
                    counts
                        .get("different_hash")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0)
                ),
                None => println!("  last vanity scan        : not stored"),
            }
        }
        Err(error) => {
            if db.exists() {
                println!("  database open           : FAILED ({error})");
            } else {
                println!(
                    "  database open           : no database at {}",
                    db.display()
                );
                println!("                            run `pkgscout index` first to create it");
            }
        }
    }
    Ok(())
}

pub(crate) struct RecheckRow {
    pub(crate) package_id: String,
    pub(crate) version: String,
    pub(crate) folder: String,
    pub(crate) plan_newest: String,
    pub(crate) now_newest: String,
    pub(crate) folder_exists: bool,
    pub(crate) status: String,
    pub(crate) pr_numbers: Vec<u64>,
    pub(crate) pr_urls: Vec<String>,
    pub(crate) error: String,
    pub(crate) cache_age_hours: Option<f64>,
    pub(crate) verdict: String,
}

pub(crate) fn cmd_recheck_plan(
    plan: PathBuf,
    repo_root: PathBuf,
    db: PathBuf,
    output: Option<PathBuf>,
    pr_cache: bool,
    pr_force: bool,
    pr_max_age_hours: Option<f64>,
) -> Result<()> {
    let rows = read_removal_rows(&plan)?;
    let state = State::open(&db)?;
    let commit = repo_commit(&repo_root);
    let mut newest: HashMap<String, String> = HashMap::new();
    for (package_id, version, _path) in vanity::list_files(&repo_root.join("manifests")) {
        let lower = package_id.to_ascii_lowercase();
        let keep = match newest.get(&lower) {
            Some(current) => {
                version::compare_versions(&version, current) == std::cmp::Ordering::Greater
            }
            None => true,
        };
        if keep {
            newest.insert(lower, version);
        }
    }
    let mut plan_newest: HashMap<(String, String), String> = HashMap::new();
    for row in &rows {
        plan_newest.insert(
            (row.package_id.to_ascii_lowercase(), row.version.clone()),
            row.newest_version.clone(),
        );
    }
    let token = settings().token();
    let checked = prcheck::check_rows_cached(
        &rows,
        &settings().target_repo,
        token.as_deref(),
        None,
        Some(&state),
        pr_cache,
        pr_force,
        pr_max_age_hours,
    );
    let mut out: Vec<RecheckRow> = Vec::new();
    for row in checked {
        let lower = row.package_id.to_ascii_lowercase();
        let now_newest = newest.get(&lower).cloned().unwrap_or_default();
        let planned = plan_newest
            .get(&(lower.clone(), row.version.clone()))
            .cloned()
            .unwrap_or_default();
        let folder_exists = folder_is_inside(&row.folder) && repo_root.join(&row.folder).exists();
        let verdict = if !folder_exists {
            "folder-gone"
        } else if now_newest != planned {
            "newest-changed"
        } else if row.status == "open" {
            "duplicate-pr-open"
        } else if row.status == "merged" {
            "duplicate-pr-merged"
        } else if row.status == "error" {
            "pr-check-error"
        } else {
            "ready"
        }
        .to_string();
        out.push(RecheckRow {
            package_id: row.package_id,
            version: row.version,
            folder: row.folder,
            plan_newest: planned,
            now_newest,
            folder_exists,
            status: row.status,
            pr_numbers: row.pr_numbers,
            pr_urls: row.pr_urls,
            error: row.error,
            cache_age_hours: row.cache_age_hours,
            verdict,
        });
    }
    let ready = out.iter().filter(|r| r.verdict == "ready").count();
    println!();
    println!("Recheck plan {}", plan.display());
    println!("  rows                    : {}", out.len());
    println!("  ready                   : {ready}");
    for row in out.iter().filter(|r| r.verdict != "ready").take(20) {
        println!(
            "  not ready: {} {} [{}] plan newest {} now newest {} status {}",
            row.package_id, row.version, row.verdict, row.plan_newest, row.now_newest, row.status
        );
    }
    if let Some(path) = &output {
        write_via_temp(path, |tmp| {
            let mut writer = csv::Writer::from_path(tmp)?;
            writer.write_record([
                "PackageIdentifier",
                "Version",
                "Folder",
                "PlanNewestVersion",
                "CurrentNewestVersion",
                "FolderExists",
                "PrStatus",
                "Verdict",
                "PrNumbers",
                "PrUrls",
                "Error",
                "CacheAgeHours",
            ])?;
            for row in &out {
                let age = row
                    .cache_age_hours
                    .map(|v| format!("{v:.1}"))
                    .unwrap_or_default();
                writer.write_record([
                    row.package_id.as_str(),
                    row.version.as_str(),
                    row.folder.as_str(),
                    row.plan_newest.as_str(),
                    row.now_newest.as_str(),
                    if row.folder_exists { "true" } else { "false" },
                    row.status.as_str(),
                    row.verdict.as_str(),
                    row.pr_numbers
                        .iter()
                        .map(|v| v.to_string())
                        .collect::<Vec<_>>()
                        .join(";")
                        .as_str(),
                    row.pr_urls.join(";").as_str(),
                    row.error.as_str(),
                    age.as_str(),
                ])?;
            }
            writer.flush()?;
            Ok(())
        })?;
        write_proof_note(
            path,
            serde_json::json!({"commit": commit, "rows": out.len(), "ready": ready}),
        );
        println!("  written                 : {}", path.display());
    } else {
        println!("  written                 : none (counts only)");
    }
    Ok(())
}

/// Lower-case letters and digits, with each run of anything else as one
/// `-`, so `1.23` and `12.3` stay apart (`1-23`, `12-3`).
pub(crate) fn slugify(value: &str) -> String {
    let mut slug = String::new();
    for c in value.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.trim_matches('-').to_string()
}

/// A folder from a plan file is used only when it stays inside the
/// repository: relative, with no `..` and no drive or root.
pub(crate) fn folder_is_inside(folder: &str) -> bool {
    use std::path::{Component, Path};
    !folder.trim().is_empty()
        && Path::new(folder)
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
        && !folder.starts_with(['/', '\\'])
        && !folder.contains(':')
}

pub(crate) fn cmd_removal_script(plan: PathBuf, output: PathBuf, repo_root: PathBuf) -> Result<()> {
    let rows = read_removal_rows(&plan)?;
    let mut body = String::new();
    body.push_str("# Dry run only. Nothing has run. Review every line before you use it.\n");
    body.push_str(&format!("# Plan: {}\n", plan.display()));
    body.push_str(&format!("# Repo root: {}\n", repo_root.display()));
    body.push_str("# Rule: keep the newest version. Never remove the newest or only version.\n");
    body.push_str("# One PR per folder. Check for an existing removal PR before you push.\n\n");
    let root = repo_root.display().to_string();
    for row in &rows {
        if !folder_is_inside(&row.folder) {
            body.push_str(&format!(
                "# skipped {} version {}: folder {:?} is outside the repository\n\n",
                row.package_id, row.version, row.folder
            ));
            continue;
        }
        let branch = format!(
            "remove-{}-{}",
            slugify(&row.package_id),
            slugify(&row.version)
        );
        body.push_str(&format!(
            "# {} version {} (keep newest {})\n",
            row.package_id, row.version, row.newest_version
        ));
        body.push_str(&format!("git -C \"{root}\" checkout -b {branch}\n"));
        body.push_str(&format!("git -C \"{root}\" rm -r \"{}\"\n", row.folder));
        body.push_str(&format!(
            "git -C \"{root}\" commit -m \"Remove version: {} version {}\"\n\n",
            row.package_id, row.version
        ));
    }
    write_via_temp(&output, |tmp| {
        std::fs::write(tmp, &body)?;
        Ok(())
    })?;
    write_proof_note(
        &output,
        serde_json::json!({"commit": repo_commit(&repo_root), "folders": rows.len(), "dry_run": true}),
    );
    println!(
        "removal script (dry run, nothing executed): {} folders -> {}",
        rows.len(),
        output.display()
    );
    println!("  review the file, then run the lines by hand. No PR was opened.");
    Ok(())
}

#[cfg(test)]
mod slug_tests {
    use super::*;

    #[test]
    fn slugs_keep_separators_apart() {
        assert_ne!(slugify("1.23"), slugify("12.3"));
        assert_ne!(slugify("A.BC"), slugify("AB.C"));
        assert_eq!(slugify("Foo.Bar"), "foo-bar");
        assert_eq!(slugify("1.2.3-beta"), "1-2-3-beta");
    }

    #[test]
    fn folders_must_stay_inside_the_repo() {
        assert!(folder_is_inside("manifests/f/Foo/Bar/1.0"));
        assert!(!folder_is_inside("../x"));
        assert!(!folder_is_inside("manifests/../../x"));
        assert!(!folder_is_inside("/etc"));
        assert!(!folder_is_inside("C:\\Windows"));
        assert!(!folder_is_inside(""));
    }
}

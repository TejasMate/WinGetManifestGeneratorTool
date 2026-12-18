//! `sweep`: check upstream sources for every package and list the ones WinGet is behind on.

use crate::*;

// One output file for sweep/vanity. None means: write no file, counts only.
// Legacy --out: sweep writes two files in that folder; vanity writes that file.
// --output wins: the file extension picks CSV or JSONL for sweep.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum FileOutput {
    None,
    LegacyDir(PathBuf),
    Single(PathBuf),
}

pub(crate) fn is_jsonl(path: &Path) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("jsonl"))
        .unwrap_or(false)
}

pub(crate) fn sweep_file_output(out: &Option<PathBuf>, output: &Option<PathBuf>) -> FileOutput {
    if let Some(path) = output {
        return FileOutput::Single(path.clone());
    }
    match out {
        Some(path) => FileOutput::LegacyDir(path.clone()),
        None => FileOutput::None,
    }
}

pub(crate) fn write_sweep_csv(path: &PathBuf, rows: &[fetch::SweepRow]) -> Result<()> {
    write_via_temp(path, |tmp| {
        let mut writer = csv::Writer::from_path(tmp)?;
        writer.write_record([
            "PackageIdentifier",
            "GitHubRepo",
            "WinGetVersion",
            "UpstreamVersion",
            "UpstreamTag",
            "DetectionSource",
            "CheckedAt",
            "VanityUrl",
        ])?;
        for row in rows {
            writer.write_record([
                row.package_id.as_str(),
                row.repo.as_str(),
                row.winget_version.as_str(),
                row.upstream_version.as_str(),
                row.upstream_tag.as_str(),
                row.detection.as_str(),
                row.checked_at.as_str(),
                if row.vanity_url { "true" } else { "false" },
            ])?;
        }
        writer.flush()?;
        Ok(())
    })
}

pub(crate) fn write_sweep_jsonl(path: &PathBuf, rows: &[fetch::SweepRow]) -> Result<()> {
    write_via_temp(path, |tmp| {
        let mut body = String::new();
        for row in rows {
            body.push_str(
                &serde_json::json!({
                    "PackageIdentifier": row.package_id,
                    "GitHubRepo": row.repo,
                    "WinGetVersion": row.winget_version,
                    "UpstreamVersion": row.upstream_version,
                    "UpstreamTag": row.upstream_tag,
                    "DetectionSource": row.detection,
                    "CheckedAt": row.checked_at,
                    "VanityUrl": row.vanity_url,
                })
                .to_string(),
            );
            body.push('\n');
        }
        std::fs::write(tmp, body)?;
        Ok(())
    })
}

pub(crate) fn explain_behind(source: &str) -> &'static str {
    match source {
        "atom" => "GitHub release feed is newer",
        "atom-cached" => "GitHub release feed unchanged, still newer",
        "tags" => "Git tags are newer",
        "extra-source" => {
            "Extra source (GitLab/Codeberg/Gitea/Forgejo/Bitbucket/SourceForge/latest.yml) is newer"
        }
        "swept" => "Checked this run; upstream is newer",
        "cached" => "From cache; upstream is newer",
        _ => "upstream is newer",
    }
}

/// Everything `sweep` needs, as given on the command line.
pub(crate) struct SweepArgs {
    pub(crate) repo_root: PathBuf,
    pub(crate) db: PathBuf,
    pub(crate) file_output: FileOutput,
    pub(crate) vanity_csv: Option<PathBuf>,
    pub(crate) no_vanity: bool,
    pub(crate) vanity_only: bool,
    pub(crate) packages: Option<String>,
    pub(crate) repos: Option<String>,
    pub(crate) limit: Option<usize>,
    pub(crate) workers: usize,
    pub(crate) ttl_hours: f64,
    pub(crate) force: bool,
    pub(crate) tags_only: bool,
    pub(crate) rebuild_index: bool,
    pub(crate) force_extra: bool,
}

pub(crate) fn cmd_sweep(args: SweepArgs) -> Result<()> {
    let SweepArgs {
        repo_root,
        db,
        file_output,
        vanity_csv,
        no_vanity,
        vanity_only,
        packages,
        repos,
        limit,
        workers,
        ttl_hours,
        force,
        tags_only,
        rebuild_index,
        force_extra,
    } = args;
    let started = std::time::Instant::now();
    let state = State::open(&db)?;
    let commit = repo_commit(&repo_root);
    let (all, mut cache_reused) = load_index(&state, &repo_root, rebuild_index, &commit)?;
    let index_seconds = started.elapsed().as_secs_f64();

    let package_filter = split_list(&packages);
    let repo_filter = split_list(&repos);

    let mut selected: Vec<index::PackageRef> = all
        .iter()
        .filter(|package| {
            (package_filter.is_empty()
                || package_filter.contains(&package.package_id.to_ascii_lowercase()))
                && (repo_filter.is_empty() || repo_filter.contains(&package.github_repo))
        })
        .cloned()
        .collect();
    let ruled = crate::rules::apply(&mut selected);
    if ruled > 0 {
        eprintln!(
            "sweep: {ruled} packages follow a source rule ({})",
            settings().rules_dir.display()
        );
    }

    let grouped = index::group_by_repo(&selected);
    let cached = state.repo_state()?;
    let now = now_epoch();

    let mut due: Vec<(String, Option<String>)> = Vec::new();
    // Extra sources that had nothing are asked again weekly, not every run.
    const EMPTY_SOURCE_RECHECK_SECONDS: f64 = 7.0 * 24.0 * 3600.0;
    // Gone or empty repositories are checked again weekly, not every run.
    const PERMANENT_RECHECK_SECONDS: f64 = 7.0 * 24.0 * 3600.0;
    let mut known_gone = 0usize;
    for repo in grouped.keys() {
        let entry = cached.get(repo);
        if let Some(value) = entry
            && fetch::is_permanent(&value.source)
            && now - value.checked_epoch < PERMANENT_RECHECK_SECONDS
            && !force
        {
            known_gone += 1;
            continue;
        }
        // Recently released repos every TTL, quiet ones less often, each
        // with a fixed offset so rechecks spread over runs.
        let fresh = entry
            .map(|value| {
                now - value.checked_epoch
                    < fetch::recheck_seconds(repo, value.latest_epoch, ttl_hours, now)
            })
            .unwrap_or(false);
        let has_upstream = entry.and_then(|value| value.upstream.as_ref()).is_some();
        // Rows saved before tag lists were kept have no list. Fetch them
        // once without the ETag, else the feed answers 304 with no body.
        let has_tags = entry
            .map(|value| !value.versions.is_empty())
            .unwrap_or(false);
        if fresh && has_upstream && has_tags && !force {
            continue;
        }
        // Without a tag list or a release date on record, fetch the full
        // feed once (a 304 answer has no body to read them from).
        let has_date = entry
            .map(|value| value.latest_epoch.is_some())
            .unwrap_or(false);
        let feed_repo = entry
            .map(|value| value.source.starts_with("atom"))
            .unwrap_or(false);
        let etag = if has_tags && (has_date || !feed_repo) {
            entry.and_then(|value| value.etag.clone())
        } else {
            None
        };
        due.push((repo.clone(), etag));
    }
    due.sort();
    if let Some(limit) = limit {
        due.truncate(limit);
    }
    let due_set: std::collections::HashSet<&str> =
        due.iter().map(|(repo, _)| repo.as_str()).collect();

    eprintln!(
        "sweep: {} repositories ({} skipped inside {:.1}h TTL, {known_gone} known gone or empty, rechecked weekly)",
        due.len(),
        grouped.len() - due.len() - known_gone,
        ttl_hours
    );

    let (outcomes, stats) = fetch::sweep_chunked(
        &due,
        &cached,
        &fetch::SweepInput {
            workers,
            prefer_atom: !tags_only,
        },
        |chunk| {
            for outcome in chunk {
                if let Err(error) = state.record(outcome) {
                    eprintln!("warning: could not save {}: {error}", outcome.repo);
                }
            }
        },
    );

    // Tag lists per repository: this run's fetch when it returned tags,
    // else the stored list, else the single stored upstream value (rows
    // saved before tag lists were kept).
    let mut repo_tags: HashMap<String, Vec<String>> = HashMap::new();
    for (repo, entry) in &cached {
        let tags = if !entry.versions.is_empty() {
            entry.versions.clone()
        } else {
            entry.upstream.iter().cloned().collect()
        };
        repo_tags.insert(repo.clone(), tags);
    }
    for outcome in &outcomes {
        if !outcome.versions.is_empty() {
            repo_tags.insert(outcome.repo.clone(), outcome.versions.clone());
        } else if let Some(upstream) = &outcome.upstream {
            repo_tags
                .entry(outcome.repo.clone())
                .or_insert_with(|| vec![upstream.clone()]);
        }
    }

    let mut vanity_packages = std::collections::HashSet::new();
    if !no_vanity {
        // Fast path: database vanity set from the same commit. No scan, no CSV read.
        let stored: std::collections::HashSet<String> = state
            .vanity_packages()
            .unwrap_or_default()
            .into_iter()
            .collect();
        if !stored.is_empty() && cache_hit(&state, "vanity_commit", &commit) {
            eprintln!(
                "sweep: {} vanity-url packages from database cache (commit unchanged)",
                stored.len()
            );
            cache_reused = true;
            vanity_packages = stored.clone();
        } else if let Some(path) = vanity_csv.as_ref().filter(|path| {
            csv_commit_is_stale(path, commit.as_deref()).is_none_or(|stale| {
                if stale {
                    eprintln!(
                        "sweep: {} was made for another winget-pkgs commit; scanning instead",
                        path.display()
                    );
                }
                !stale
            })
        }) {
            eprintln!(
                "sweep: VanityUrl from {} as asked{}",
                path.display(),
                if csv_commit_is_stale(path, commit.as_deref()).is_some() {
                    " (its commit matches)"
                } else {
                    " (no .prov.json next to it, so not checked against the winget-pkgs commit)"
                }
            );
            match vanity::load_package_set(path) {
                Ok(set) => vanity_packages = set,
                Err(error) => {
                    eprintln!("warning: vanity URL read failed: {error}; VanityUrl=false")
                }
            }
        } else {
            let started = std::time::Instant::now();
            match vanity::scan_package_set(&repo_root.join("manifests")) {
                Ok(set) => {
                    eprintln!(
                        "sweep: {} vanity-url packages from a fresh scan in {:.2}s",
                        set.len(),
                        started.elapsed().as_secs_f64()
                    );
                    vanity_packages = set;
                }
                Err(error) => {
                    eprintln!("warning: vanity URL scan failed: {error}; VanityUrl=false");
                }
            }
        }
        if let Err(error) =
            state.save_vanity_packages(&vanity_packages.iter().cloned().collect::<Vec<_>>())
        {
            eprintln!("warning: could not save vanity packages: {error}");
        }
    }

    if cache_reused {
        warn_cache_reuse();
    }

    let mut rows: Vec<crate::fetch::SweepRow> = Vec::new();
    let mut rejected_by_filter = 0usize;
    let mut skip_listed = 0usize;
    let mut pattern_review = 0usize;
    // Full tag histories (the `tags` command) for learning patterns.
    let stored_tags = state.all_tags();
    for (repo, packages) in &grouped {
        let Some(tags) = repo_tags.get(repo).filter(|tags| !tags.is_empty()) else {
            continue;
        };
        // Packages that share a repository but sit on different majors
        // (one per major line) each stay on their own line.
        let majors: std::collections::HashSet<String> = packages
            .iter()
            .filter_map(|package| tagpick::major_of(&package.winget_version))
            .collect();
        let siblings_differ = majors.len() > 1;
        for package in packages {
            let raw_best = version::max_version(tags.iter().map(String::as_str));
            // The package's own tag pattern, learned from its WinGet versions,
            // decides first when it is confident; the rules otherwise.
            let learn_tags =
                alltags::for_learning(stored_tags.get(&repo.to_ascii_lowercase()), tags);
            let pattern = patterns::learn_for(&package.package_id, &package.versions, &learn_tags);
            let decision = tagpick::pick_with_pattern(
                tags,
                &package.package_id,
                &package.winget_version,
                siblings_differ,
                pattern.as_ref(),
            );
            if decision.review.is_some() {
                pattern_review += 1;
                continue;
            }
            let Some(picked) = decision.pick else {
                if raw_best.is_some_and(|best| is_newer(&best, &package.winget_version)) {
                    rejected_by_filter += 1;
                }
                continue;
            };
            if settings().skip_reason(&package.package_id).is_some() {
                skip_listed += 1;
                continue;
            }
            rows.push(crate::fetch::SweepRow {
                package_id: package.package_id.clone(),
                repo: repo.clone(),
                winget_version: package.winget_version.clone(),
                // Padded to WinGet's style when that is safe (`1.2.3` ->
                // `1.2.3.0`); a style that does not fit is caught in plan.
                upstream_version: tagpick::fit_style(&picked.version, &package.winget_version)
                    .unwrap_or(picked.version),
                upstream_tag: picked.tag,
                detection: if due_set.contains(repo.as_str()) {
                    "swept".to_string()
                } else {
                    "cached".to_string()
                },
                checked_at: now_iso(),
                vanity_url: vanity_packages.contains(&package.package_id.to_ascii_lowercase()),
            });
        }
    }
    // Extra sources: GitLab, Codeberg/Gitea/Forgejo, Bitbucket, and
    // SourceForge packages that have no GitHub repo. Results are cached
    // in the database under the ttl_hours limit. Probes run in parallel
    // because each one waits on a network round trip.
    {
        let mut extra_rows = Vec::new();
        let extra_ttl = ttl_hours * 3600.0;
        let extra_packages: Vec<&index::PackageRef> = selected
            .iter()
            .filter(|package| package.github_repo.is_empty() && !package.extra_source.is_empty())
            .collect();
        let count = extra_packages.len();
        let mut cache_keys: Vec<String> = Vec::with_capacity(count);
        let mut fresh_flags: Vec<bool> = Vec::with_capacity(count);
        let mut cached_upstreams: Vec<Option<String>> = Vec::with_capacity(count);
        for package in &extra_packages {
            let cache_key = format!(
                "extra:{}:{}",
                package.package_id.to_ascii_lowercase(),
                package.extra_source
            );
            cache_keys.push(cache_key.clone());
            let cached_at: Option<f64> = state
                .get_meta(&format!("{cache_key}:at"))
                .ok()
                .flatten()
                .and_then(|value| value.parse().ok());
            // A source that had nothing last time (most latest.yml probes)
            // is asked again weekly; one that answered, every TTL.
            let had_answer = state
                .get_meta(&cache_key)
                .ok()
                .flatten()
                .map(|value| !value.is_empty())
                .unwrap_or(false);
            let ttl = if had_answer {
                extra_ttl
            } else {
                EMPTY_SOURCE_RECHECK_SECONDS
            };
            let fresh =
                cached_at.map(|time| now - time < ttl).unwrap_or(false) && !force_extra && !force;
            fresh_flags.push(fresh);
            if fresh {
                let upstream = state
                    .get_meta(&cache_key)
                    .ok()
                    .flatten()
                    .filter(|value| !value.is_empty());
                cached_upstreams.push(upstream);
            } else {
                cached_upstreams.push(None);
            }
        }
        let due_indices: Vec<usize> = (0..count).filter(|&index| !fresh_flags[index]).collect();
        eprintln!(
            "sweep: extra sources: {} to probe, {} from cache (sources with no answer are asked weekly)",
            due_indices.len(),
            count - due_indices.len()
        );
        let mut probed: Vec<Option<String>> = vec![None; count];
        if !due_indices.is_empty() {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(workers.max(1))
                .build()
                .expect("thread pool");
            let results: Vec<(usize, Option<String>, bool)> = pool.install(|| {
                due_indices
                    .par_iter()
                    .map(|&index| {
                        let package = extra_packages[index];
                        // Saved whether newer or not, so the next run knows
                        // the source answers; the tag filter decides "newer".
                        let before = crate::http::temporary_failures_on_this_thread();
                        let found = extra_sources::found_for(&package.extra_source);
                        // No answer because the request failed is not the
                        // same as the source having nothing.
                        let failed = found.is_none()
                            && crate::http::temporary_failures_on_this_thread() > before;
                        (index, found, failed)
                    })
                    .collect()
            });
            let mut failed_probes = vec![false; count];
            for (index, found, failed) in results {
                probed[index] = found;
                failed_probes[index] = failed;
            }
            let failed_count = failed_probes.iter().filter(|failed| **failed).count();
            if failed_count > 0 {
                eprintln!(
                    "sweep: {failed_count} extra-source probes failed (network or server); not cached, tried again next run"
                );
            }
            // Write cache after all probes finish, one package at a time.
            for &index in &due_indices {
                if failed_probes[index] {
                    continue;
                }
                let cache_key = &cache_keys[index];
                let found = &probed[index];
                let _ = state.set_meta(cache_key, found.as_deref().unwrap_or(""));
                let _ = state.set_meta(&format!("{cache_key}:at"), &format!("{now}"));
            }
        }
        for (index, package) in extra_packages.iter().enumerate() {
            let upstream = if fresh_flags[index] {
                cached_upstreams[index].clone()
            } else {
                probed[index].clone()
            };
            if let Some(upstream) = upstream {
                let judged = tagpick::judge(
                    &upstream,
                    &package.package_id,
                    &package.winget_version,
                    false,
                );
                if settings().skip_reason(&package.package_id).is_some() {
                    skip_listed += 1;
                } else if let Ok(clean) = judged {
                    let (repo, _url) = package.extra_source.split_once(':').unwrap_or(("", ""));
                    extra_rows.push(crate::fetch::SweepRow {
                        package_id: package.package_id.clone(),
                        repo: repo.to_string(),
                        winget_version: package.winget_version.clone(),
                        upstream_version: tagpick::fit_style(&clean, &package.winget_version)
                            .unwrap_or(clean),
                        upstream_tag: upstream,
                        detection: "extra-source".to_string(),
                        checked_at: now_iso(),
                        vanity_url: vanity_packages
                            .contains(&package.package_id.to_ascii_lowercase()),
                    });
                }
            }
        }
        rows.extend(extra_rows);
    }

    rows.sort_by(|left, right| {
        (&left.repo, &left.package_id).cmp(&(&right.repo, &right.package_id))
    });
    if vanity_only {
        rows.retain(|row| row.vanity_url);
    }

    // File output happens only with --output or legacy --out.
    // Database work above and below always runs.
    let mut written: Vec<PathBuf> = Vec::new();
    match &file_output {
        FileOutput::None => {}
        FileOutput::LegacyDir(folder) => {
            std::fs::create_dir_all(folder)?;
            let csv_path = folder.join("UpstreamNewer.csv");
            let jsonl_path = folder.join("UpstreamNewer.jsonl");
            write_sweep_csv(&csv_path, &rows)?;
            written.push(csv_path);
            write_sweep_jsonl(&jsonl_path, &rows)?;
            written.push(jsonl_path);
        }
        FileOutput::Single(path) => {
            ensure_parent(path)?;
            if is_jsonl(path) {
                write_sweep_jsonl(path, &rows)?;
            } else {
                write_sweep_csv(path, &rows)?;
            }
            written.push(path.clone());
        }
    }

    let emissions: Vec<Emission> = rows
        .iter()
        .map(|row| Emission {
            package_id: row.package_id.clone(),
            repo: row.repo.clone(),
            winget_version: row.winget_version.clone(),
            upstream_version: row.upstream_version.clone(),
        })
        .collect();
    let new_rows = state.record_emissions(&emissions)?;
    let _ = state.record_run(
        "sweep",
        &serde_json::json!({
            "repos": due.len(),
            "fetched": stats.atom + stats.atom_cached + stats.tags,
            "behind": rows.len(),
            "new": new_rows,
            "filtered": rejected_by_filter,
            "pattern_review": pattern_review,
            "failed": stats.failed,
            "seconds": started.elapsed().as_secs_f64().round(),
        }),
    );

    println!();
    println!("Zero-quota upstream sweep (rust)");
    println!("  packages in index         : {}", all.len());
    println!("  packages selected         : {}", selected.len());
    println!("  repositories selected     : {}", grouped.len());
    println!(
        "  fetched this run          : {}",
        stats.atom + stats.atom_cached + stats.tags
    );
    println!("    atom                    : {}", stats.atom);
    println!("    atom (304, unchanged)   : {}", stats.atom_cached);
    println!("    git ls-remote tags      : {}", stats.tags);
    // Lasting states (repository gone, no releases or tags) are reported
    // apart from failures that may pass, such as network errors.
    let mut failed_repos: Vec<(String, String)> = Vec::new();
    let mut gone = 0usize;
    let mut empty = 0usize;
    let mut failed_no_cache = 0usize;
    for outcome in &outcomes {
        let Some(error) = &outcome.error else {
            continue;
        };
        match outcome.source.as_str() {
            "missing" => gone += 1,
            "empty" => empty += 1,
            _ => {
                failed_repos.push((outcome.repo.clone(), error.clone()));
                let has_old = cached
                    .get(&outcome.repo)
                    .and_then(|entry| entry.upstream.as_ref())
                    .is_some();
                if !has_old {
                    failed_no_cache += 1;
                }
            }
        }
    }
    println!("  repository gone (deleted/renamed): {gone} (checked again weekly)");
    println!("  no releases or tags       : {empty} (checked again weekly)");
    if !failed_repos.is_empty() {
        println!("  failed (kept old value if any) : {}", failed_repos.len());
        for (repo, error) in failed_repos.iter().take(10) {
            println!("    failed: {repo}: {error}");
        }
    }
    println!("    unresolved              : {}", stats.unresolved);
    println!("  packages behind upstream  : {}", rows.len());
    println!(
        "  skipped by tag filter     : {rejected_by_filter} (prerelease, other component, other major line, other numbering)"
    );
    println!("  on the skip list          : {skip_listed}");
    println!("  tag outside its pattern   : {pattern_review} (review; see debug-csv)");
    for row in rows.iter().take(3) {
        println!(
            "    {}: {} -> {} [{}] ({})",
            row.package_id,
            row.winget_version,
            row.upstream_version,
            row.detection,
            explain_behind(&row.detection)
        );
    }
    println!(
        "  with vanity URL         : {}",
        rows.iter().filter(|row| row.vanity_url).count()
    );
    println!("  new since previous run    : {new_rows}");
    println!("  API quota consumed        : 0");
    println!("  index                     : {index_seconds:.2}s");
    println!(
        "  fetch                     : {:.2}s",
        stats.elapsed_ms as f64 / 1000.0
    );
    println!(
        "  elapsed                   : {:.2}s",
        started.elapsed().as_secs_f64()
    );
    println!(
        "  written                   : {}",
        if written.is_empty() {
            "none (counts only)".to_string()
        } else {
            written
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        }
    );
    for path in &written {
        write_proof_note(
            path,
            serde_json::json!({
                "commit": commit,
                "rows": rows.len(),
                "behind": rows.len(),
                "vanity": rows.iter().filter(|r| r.vanity_url).count(),
                "failed": stats.failed,
                "failed_no_cache": failed_no_cache,
                "gone": gone,
                "empty": empty,
            }),
        );
    }
    for row in rows.iter().take(10) {
        // Rows were explained above; do not repeat all explain text here.
        let _ = row;
    }
    // A few failures are normal (one slow host); many mean an outage, and
    // then the run must fail visibly instead of planning from stale data.
    let outage_limit = 20usize.max(due.len() / 20);
    if failed_no_cache > outage_limit {
        anyhow::bail!(
            "{failed_no_cache} repositories failed with no cached upstream value (limit {outage_limit}): likely a network or GitHub outage"
        );
    }
    Ok(())
}

/// Whether a vanity CSV was made for a different winget-pkgs commit than
/// `commit`, from the `commit` in its `<csv>.prov.json`. `None` when the
/// note is missing or has no commit.
fn csv_commit_is_stale(csv: &std::path::Path, commit: Option<&str>) -> Option<bool> {
    let mut note = csv.as_os_str().to_os_string();
    note.push(".prov.json");
    let text = std::fs::read_to_string(note).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let saved = value.get("commit")?.as_str()?;
    Some(commit.is_some_and(|commit| !commit.is_empty() && saved != commit))
}

#[cfg(test)]
mod csv_commit_tests {
    use super::csv_commit_is_stale;

    #[test]
    fn a_csv_is_stale_only_when_its_note_names_another_commit() {
        let dir = std::env::temp_dir().join(format!("pkgscout-csvnote-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let csv = dir.join("dup.csv");
        assert_eq!(csv_commit_is_stale(&csv, Some("abc")), None);
        std::fs::write(dir.join("dup.csv.prov.json"), r#"{"commit":"abc"}"#).unwrap();
        assert_eq!(csv_commit_is_stale(&csv, Some("abc")), Some(false));
        assert_eq!(csv_commit_is_stale(&csv, Some("def")), Some(true));
        std::fs::remove_dir_all(&dir).ok();
    }
}

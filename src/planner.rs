//! Stage 5: turn upstream candidates into update plan items.
//!
//! Only this stage spends REST quota (one release lookup per candidate, not per
//! repository), because generating manifests needs the real asset URLs. Everything before it
//! is unmetered.

pub use crate::candidate::{CurrentManifest, PlanOptions};
use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

const USER_AGENT: &str = "pkgscout/0.1 (+update planner)";
const ACCEPT: &str = "application/vnd.github+json";

#[derive(Debug, Clone, Deserialize)]
pub struct Candidate {
    #[serde(rename = "PackageIdentifier")]
    pub package_id: String,
    #[serde(rename = "GitHubRepo")]
    pub repo: String,
    #[serde(rename = "WinGetVersion")]
    pub winget_version: String,
    #[serde(rename = "UpstreamVersion")]
    pub upstream_version: String,
    /// Raw upstream tag. Missing in CSVs written before tags were kept;
    /// `UpstreamVersion` then holds the raw tag.
    #[serde(rename = "UpstreamTag", default)]
    pub upstream_tag: String,
    #[serde(rename = "VanityUrl", default)]
    pub vanity_url: bool,
}

impl Candidate {
    pub fn tag(&self) -> &str {
        if self.upstream_tag.is_empty() {
            &self.upstream_version
        } else {
            &self.upstream_tag
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanItem {
    pub package_id: String,
    pub repo: String,
    pub version: String,
    #[serde(default)]
    pub tag: String,
    pub urls: Vec<String>,
    pub command: String,
    #[serde(default)]
    pub vanity_url: bool,
    #[serde(default)]
    pub published_at: Option<String>,
    /// Which checks passed in the shared candidate step. `None` (or an
    /// incomplete record) means unchecked: `apply` refuses the item.
    #[serde(default)]
    pub checks: Option<crate::candidate::Checks>,
    /// Release page for `--release-notes-url`. Set for hosts other than
    /// GitHub only: for GitHub, the engine finds the release notes itself.
    #[serde(default)]
    pub release_notes_url: Option<String>,
}

/// A candidate the plan left out, and why.
#[derive(Debug, Clone, Serialize)]
pub struct Skipped {
    pub package_id: String,
    pub repo: String,
    pub tag: String,
    pub reason: String,
}

pub fn read_candidates(path: &Path) -> Result<Vec<Candidate>> {
    let mut reader =
        csv::Reader::from_path(path).with_context(|| format!("opening {}", path.display()))?;
    let mut candidates = Vec::new();
    for row in reader.deserialize() {
        candidates.push(row?);
    }
    Ok(candidates)
}

/// Seconds to wait after a 403/429. Primary limit: until
/// `x-ratelimit-reset` (capped at 15 minutes). Secondary limit:
/// `Retry-After`, else 60 seconds.
pub fn rate_limit_wait(response: &crate::http::Head) -> u64 {
    if response.header("x-ratelimit-remaining") == Some("0")
        && let Some(reset) = response
            .header("x-ratelimit-reset")
            .and_then(|value| value.parse::<f64>().ok())
    {
        let wait = (reset - crate::now_epoch()).ceil().max(1.0) as u64 + 1;
        return wait.min(900);
    }
    response
        .header("Retry-After")
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(60)
        .min(900)
}

enum JsonError {
    NotFound,
    Other(anyhow::Error),
}

fn get_json(url: &str, token: Option<&str>) -> std::result::Result<serde_json::Value, JsonError> {
    let mut last = anyhow!("no attempt made");
    for attempt in 0..3u32 {
        let mut request = crate::http::get(url)
            .set("User-Agent", USER_AGENT)
            .set("Accept", ACCEPT)
            .timeout(Duration::from_secs(30));
        if let Some(token) = token {
            request = request.set("Authorization", &format!("Bearer {token}"));
        }
        match request.call() {
            Ok(response) => {
                return response
                    .into_json::<serde_json::Value>()
                    .context("parsing GitHub response")
                    .map_err(JsonError::Other);
            }
            Err(crate::http::Error::Status(404, _)) => return Err(JsonError::NotFound),
            Err(crate::http::Error::Status(code, response)) if code == 403 || code == 429 => {
                let wait = rate_limit_wait(&response);
                eprintln!("  rate limited ({code}), sleeping {wait}s");
                std::thread::sleep(Duration::from_secs(wait));
                last = anyhow!("rate limited ({code}): {url}");
            }
            Err(error) => {
                last = anyhow!("{error}");
                std::thread::sleep(Duration::from_millis(1000 * u64::from(attempt + 1)));
            }
        }
    }
    Err(JsonError::Other(last))
}

/// What the plan needs from one GitHub release.
#[derive(Debug, Clone, Default)]
pub struct Release {
    pub assets: Vec<String>,
    /// Size in bytes and upload state (`uploaded`, `open`) per asset URL.
    pub asset_info: HashMap<String, (u64, String)>,
    pub prerelease: bool,
    pub draft: bool,
    pub published_at: Option<String>,
    /// The release's web page (set for non-GitHub hosts).
    pub page_url: Option<String>,
}

fn release_from(value: &serde_json::Value) -> Release {
    let mut assets = Vec::new();
    let mut asset_info = HashMap::new();
    for asset in value
        .get("assets")
        .and_then(|assets| assets.as_array())
        .into_iter()
        .flatten()
    {
        let Some(url) = asset.get("browser_download_url").and_then(|v| v.as_str()) else {
            continue;
        };
        let size = asset.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
        let state = asset
            .get("state")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        asset_info.insert(url.to_string(), (size, state));
        assets.push(url.to_string());
    }
    Release {
        assets,
        asset_info,
        prerelease: value
            .get("prerelease")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        draft: value
            .get("draft")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        published_at: value
            .get("published_at")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        page_url: None,
    }
}

/// Look up one release by tag. Falls back to the recent release list when
/// the tag endpoint 404s (tags containing `/` or renamed tags).
pub fn fetch_release(
    repo: &str,
    tag: &str,
    token: Option<&str>,
    delay: Duration,
) -> Result<Release> {
    let encoded = crate::releases::encode(tag);
    let direct = format!("https://api.github.com/repos/{repo}/releases/tags/{encoded}");
    match get_json(&direct, token) {
        Ok(release) => return Ok(release_from(&release)),
        Err(JsonError::NotFound) => {}
        Err(JsonError::Other(error)) => return Err(error),
    }
    std::thread::sleep(delay);
    let list = format!("https://api.github.com/repos/{repo}/releases?per_page=30");
    let releases = match get_json(&list, token) {
        Ok(value) => value,
        Err(JsonError::NotFound) => return Err(anyhow!("repository not found")),
        Err(JsonError::Other(error)) => return Err(error),
    };
    releases
        .as_array()
        .and_then(|releases| {
            releases
                .iter()
                .find(|release| release.get("tag_name").and_then(|t| t.as_str()) == Some(tag))
        })
        .map(release_from)
        .ok_or_else(|| anyhow!("no GitHub release for tag {tag} (tag without release?)"))
}

/// Last identifier segments that name a pre-release channel package.
const CHANNELS: [&str; 9] = [
    "unstable", "beta", "preview", "nightly", "dev", "insiders", "canary", "alpha", "next",
];

/// (base package id, tag) for every channel package among the candidates:
/// `LilyPond.LilyPond.Unstable` gives (`lilypond.lilypond`, its tag).
fn channel_targets(candidates: &[Candidate]) -> std::collections::HashSet<(String, String)> {
    candidates
        .iter()
        .filter_map(|candidate| {
            let lower = candidate.package_id.to_ascii_lowercase();
            let (base, last) = lower.rsplit_once('.')?;
            CHANNELS
                .contains(&last)
                .then(|| (base.to_string(), candidate.tag().to_string()))
        })
        .collect()
}

/// A failure that may pass on the next try: not saved, so it is retried.
fn is_transient(reason: &str) -> bool {
    reason.starts_with("PR check failed")
        || reason.contains("cannot reach")
        || reason.contains("rate limited")
        || reason.contains("server error")
        || reason.contains("timed out")
}

/// A skip reason that cannot change while the tag stays the same: kept
/// until a new tag appears, however old it is.
fn is_final(reason: &str) -> bool {
    [
        "assets:",
        "review:",
        "tag filter:",
        "merged PR already exists",
        "new installer URL equals",
        "release lookup failed: no GitHub release",
        "release lookup failed: no GitLab release",
        "release lookup failed: no release for",
        "release lookup failed: no SourceForge files",
    ]
    .iter()
    .any(|prefix| reason.starts_with(prefix))
}

/// Releases for many (repo, tag) pairs in a few GraphQL queries (40 per
/// query), keyed `repo@tag`. Pairs whose release is not found are left out;
/// the plan then falls back to the REST lookup for them.
pub fn releases_batch(pairs: &[(String, String)], token: &str) -> HashMap<String, Release> {
    let mut found = HashMap::new();
    for chunk in pairs.chunks(40) {
        let mut query = String::from("query{");
        for (index, (repo, tag)) in chunk.iter().enumerate() {
            let Some((owner, name)) = repo.split_once('/') else {
                continue;
            };
            let quote = |text: &str| serde_json::to_string(text).unwrap_or_default();
            query.push_str(&format!(
                "r{index}:repository(owner:{},name:{}){{release(tagName:{}){{isDraft isPrerelease publishedAt url releaseAssets(first:100){{nodes{{downloadUrl size}}}}}}}}",
                quote(owner),
                quote(name),
                quote(tag)
            ));
        }
        query.push('}');
        let data = match crate::prcheck::graphql(&query, serde_json::Value::Null, token) {
            Ok(data) => data,
            Err(error) => {
                eprintln!("  batched release lookup failed ({error}); using REST for these");
                continue;
            }
        };
        for (index, (repo, tag)) in chunk.iter().enumerate() {
            let Some(node) = data
                .pointer(&format!("/r{index}/release"))
                .filter(|n| !n.is_null())
            else {
                continue;
            };
            let mut release = Release {
                prerelease: node
                    .get("isPrerelease")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                draft: node
                    .get("isDraft")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                published_at: node
                    .get("publishedAt")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                ..Release::default()
            };
            for asset in node
                .pointer("/releaseAssets/nodes")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
            {
                if let Some(url) = asset.get("downloadUrl").and_then(|v| v.as_str()) {
                    let size = asset.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
                    // GraphQL lists uploaded assets only; the file check
                    // still confirms each one is reachable.
                    release
                        .asset_info
                        .insert(url.to_string(), (size, "uploaded".to_string()));
                    release.assets.push(url.to_string());
                }
            }
            found.insert(format!("{repo}@{tag}"), release);
        }
    }
    found
}

/// Build the plan. Returns the items, the candidates left out, and the
/// items planned for the first time in this run.
///
/// 1. Decide per candidate: skip list, a saved result (final skips are
///    kept until a new tag; others for `recheck_hours`), deferred, or check.
/// 2. Fetch the GitHub releases of the candidates to check in batches.
/// 3. Check them in parallel (`plan.parallel`), with shared pacing.
/// 4. Save the results and report in the input order.
pub fn build_plan_with_options(
    candidates: &[Candidate],
    token: Option<&str>,
    mut options: PlanOptions,
    cache: Option<&crate::state::State>,
) -> (Vec<PlanItem>, Vec<Skipped>, Vec<PlanItem>) {
    let run_started = crate::now_epoch();
    let mut items: Vec<(usize, PlanItem)> = Vec::new();
    let mut skipped: Vec<(usize, Skipped)> = Vec::new();
    let limit = options.limit.unwrap_or(usize::MAX);
    let max_checks = options.max_checks.unwrap_or(usize::MAX);
    let fresh_seconds = options.settings.recheck_hours * 3600.0;
    let total = candidates.len();
    let (mut reused, mut deferred) = (0usize, 0usize);
    // A stable package whose .Unstable/.Beta/... sibling gets the same
    // version is most likely being offered a pre-release.
    let channels = channel_targets(candidates);
    let skip_row = |candidate: &Candidate, reason: String| Skipped {
        package_id: candidate.package_id.clone(),
        repo: candidate.repo.clone(),
        tag: candidate.tag().to_string(),
        reason,
    };

    // Most recently detected first, so a fresh release is not stuck behind
    // an old backlog when max_checks cuts a run short.
    // Archived flag, current address and stars of the GitHub repositories
    // (saved for a week; fetched in batches when missing).
    let repo_info = match (cache, options.resolve_urls) {
        (Some(state), true) => {
            let repos: Vec<String> = candidates
                .iter()
                .filter(|candidate| candidate.repo.contains('/'))
                .map(|candidate| candidate.repo.clone())
                .collect();
            crate::repoinfo::get(state, &repos, token)
        }
        _ => HashMap::new(),
    };
    let mut order: Vec<usize> = (0..candidates.len()).collect();
    if let Some(state) = cache {
        let detected = state.emission_times();
        let key = |index: &usize| {
            let candidate = &candidates[*index];
            detected
                .get(&(
                    candidate.package_id.to_ascii_lowercase(),
                    candidate.upstream_version.clone(),
                ))
                .cloned()
                .unwrap_or_default()
        };
        // Packages nobody else updates first, then those only people
        // update, then those an automated account keeps current. Within
        // each: newest detection first, then the most popular.
        let config = crate::settings();
        let my_login = options.my_login.clone();
        let coverage = crate::coverage::load(
            state,
            &crate::coverage::Rules {
                automated_prs: config.coverage.automated_prs,
                automated_packages: config.coverage.automated_packages,
                my_login: my_login.as_deref(),
            },
        );
        order.sort_by_key(|index| {
            let candidate = &candidates[*index];
            let stars = repo_info
                .get(&candidate.repo.to_ascii_lowercase())
                .map(|info| info.stars)
                .unwrap_or(0);
            let class = coverage
                .get(&candidate.package_id.to_ascii_lowercase())
                .copied()
                .unwrap_or(crate::coverage::Coverage::None);
            (
                class,
                std::cmp::Reverse(key(index)),
                std::cmp::Reverse(stars),
            )
        });
    }

    // 1. Decide.
    let mut to_check: Vec<usize> = Vec::new();
    for index in order {
        let candidate = &candidates[index];
        if items.len() + to_check.len() >= limit {
            break;
        }
        let tag = candidate.tag().to_string();
        // The skip list wins over everything, saved results included. Not
        // saved: removing the entry brings the package back at once.
        if let Some(reason) = crate::settings().skip_reason(&candidate.package_id) {
            skipped.push((index, skip_row(candidate, format!("skip list: {reason}"))));
            continue;
        }
        // An archived project gets no updates from us; not saved, so
        // unarchiving brings the package back at once.
        if repo_info
            .get(&candidate.repo.to_ascii_lowercase())
            .is_some_and(|info| info.archived)
        {
            skipped.push((
                index,
                skip_row(
                    candidate,
                    "review: the GitHub repository is archived".into(),
                ),
            ));
            continue;
        }
        let saved = cache
            .filter(|_| options.resolve_urls && !options.force)
            .and_then(|state| state.plan_result(&candidate.package_id, &tag))
            .filter(|(status, _, reason, at)| {
                (status == "skipped" && is_final(reason)) || crate::now_epoch() - at < fresh_seconds
            });
        if let Some((status, item_json, reason, _)) = saved {
            if status == "planned" {
                if let Ok(item) = serde_json::from_str::<PlanItem>(&item_json) {
                    reused += 1;
                    items.push((index, item));
                    continue;
                }
            } else {
                reused += 1;
                skipped.push((index, skip_row(candidate, reason)));
                continue;
            }
        }
        if options.resolve_urls && to_check.len() >= max_checks {
            deferred += 1;
            skipped.push((
                index,
                skip_row(
                    candidate,
                    "deferred: not checked yet (max-checks reached this run)".into(),
                ),
            ));
            continue;
        }
        to_check.push(index);
    }

    if to_check.is_empty() && deferred == 0 {
        eprintln!("plan: nothing new to check; saved results reused, no network calls");
    }

    // 2a. All open PRs once, for local duplicate checks (only if needed).
    if options.resolve_urls
        && !to_check.is_empty()
        && options.fetch_open_prs
        && options.open_prs.is_none()
        && let Some(token) = token
    {
        let started = std::time::Instant::now();
        match crate::prcheck::open_prs(&options.target_repo, token) {
            Ok(list) => {
                eprintln!(
                    "plan: {} open PRs in {} fetched in {:.1}s",
                    list.len(),
                    options.target_repo,
                    started.elapsed().as_secs_f64()
                );
                options.open_prs = Some(list);
            }
            Err(error) => {
                eprintln!("warning: open PR list failed ({error}); searching per package")
            }
        }
    }

    // 2b. Batch the GitHub release lookups.
    if options.resolve_urls
        && let Some(token) = token
    {
        let pairs: Vec<(String, String)> = to_check
            .iter()
            .map(|index| &candidates[*index])
            .filter(|candidate| candidate.repo.contains('/'))
            .filter(|candidate| {
                !options.fixed_releases.contains_key(&format!(
                    "{}@{}",
                    candidate.repo,
                    candidate.tag()
                ))
            })
            .map(|candidate| (candidate.repo.clone(), candidate.tag().to_string()))
            .collect();
        if !pairs.is_empty() {
            let started = std::time::Instant::now();
            let found = releases_batch(&pairs, token);
            eprintln!(
                "plan: {} of {} GitHub releases fetched in batches in {:.1}s",
                found.len(),
                pairs.len(),
                started.elapsed().as_secs_f64()
            );
            options.fixed_releases.extend(found);
        }
    }

    // 3. Check in parallel.
    let workers = options.settings.parallel.max(1);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()
        .expect("thread pool");
    let options_ref = &options;
    let channels_ref = &channels;
    let results: Vec<(usize, Result<PlanItem, String>)> = pool.install(|| {
        use rayon::prelude::*;
        to_check
            .par_iter()
            .map(|&index| {
                let candidate = &candidates[index];
                let tag = candidate.tag().to_string();
                let clash = channels_ref.contains(&(candidate.package_id.to_ascii_lowercase(), tag.clone()));
                let result = if clash {
                    Err(format!(
                        "review: a pre-release channel package ({}.<channel>) gets the same version {tag}; it is likely not a stable release",
                        candidate.package_id
                    ))
                } else {
                    crate::candidate::check(candidate, token, options_ref)
                };
                match &result {
                    Ok(item) => eprintln!(
                        "[{}/{total}] ok   {} {} ({} URL)",
                        index + 1,
                        item.package_id,
                        item.version,
                        item.urls.len()
                    ),
                    Err(reason) => {
                        eprintln!("[{}/{total}] skip {} {tag}: {reason}", index + 1, candidate.package_id)
                    }
                }
                (index, result)
            })
            .collect()
    });

    // 4. Save and report.
    let checked = results.len();
    for (index, result) in results {
        let candidate = &candidates[index];
        let tag = candidate.tag().to_string();
        match result {
            Ok(item) => {
                if let (Some(state), true) = (cache, options.resolve_urls)
                    && let Ok(json) = serde_json::to_string(&item)
                {
                    let _ =
                        state.save_plan_result(&candidate.package_id, &tag, "planned", &json, "");
                }
                items.push((index, item));
            }
            Err(reason) => {
                if let (Some(state), true) = (cache, options.resolve_urls)
                    && !is_transient(&reason)
                {
                    let _ =
                        state.save_plan_result(&candidate.package_id, &tag, "skipped", "", &reason);
                }
                skipped.push((index, skip_row(candidate, reason)));
            }
        }
    }
    eprintln!(
        "plan: {checked} checked now ({workers} at a time), {reused} reused from earlier runs, {deferred} deferred to the next run"
    );
    items.sort_by_key(|(index, _)| *index);
    skipped.sort_by_key(|(index, _)| *index);
    items.truncate(limit);
    let items: Vec<PlanItem> = items.into_iter().map(|(_, item)| item).collect();
    let skipped: Vec<Skipped> = skipped.into_iter().map(|(_, row)| row).collect();
    // New since the last run: planned for the first time during this run.
    let new_items: Vec<PlanItem> = match cache {
        Some(state) => items
            .iter()
            .filter(|item| {
                state
                    .first_planned(&item.package_id, &item.tag)
                    .map(|first| first >= run_started)
                    .unwrap_or(false)
            })
            .cloned()
            .collect(),
        None => Vec::new(),
    };
    (items, skipped, new_items)
}

/// Commands that are new since the last run, in `plan_new.txt`.
pub fn write_new(items: &[PlanItem], out_dir: &Path) -> Result<std::path::PathBuf> {
    std::fs::create_dir_all(out_dir)?;
    let path = out_dir.join("plan_new.txt");
    let body: String = items
        .iter()
        .map(|item| format!("{}\n", item.command))
        .collect();
    crate::write_file_atomic(&path, body)?;
    // The same items as a plan file, for `apply --plan plan_new.json`.
    crate::write_file_atomic(
        &out_dir.join("plan_new.json"),
        serde_json::to_string_pretty(items)?,
    )?;
    Ok(path)
}

pub fn write_skipped(skipped: &[Skipped], out_dir: &Path) -> Result<std::path::PathBuf> {
    std::fs::create_dir_all(out_dir)?;
    let path = out_dir.join("skipped.csv");
    let mut writer = csv::Writer::from_path(crate::tmp_sibling(&path))?;
    for row in skipped {
        writer.serialize(row)?;
    }
    writer.flush()?;
    drop(writer);
    crate::commit_tmp(&path)?;
    Ok(path)
}

pub fn write_plan(
    items: &[PlanItem],
    out_dir: &Path,
) -> Result<(std::path::PathBuf, std::path::PathBuf)> {
    std::fs::create_dir_all(out_dir)?;
    let json_path = out_dir.join("plan.json");
    let text_path = out_dir.join("plan.txt");
    crate::write_file_atomic(&json_path, serde_json::to_string_pretty(items)?)?;
    let body = items
        .iter()
        .map(|item| item.command.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    crate::write_file_atomic(&text_path, format!("{body}\n"))?;
    Ok((json_path, text_path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(id: &str, tag: &str) -> Candidate {
        Candidate {
            package_id: id.to_string(),
            repo: "gitlab".to_string(),
            winget_version: "1.0".to_string(),
            upstream_version: tag.to_string(),
            upstream_tag: tag.to_string(),
            vanity_url: false,
        }
    }

    #[test]
    fn final_reasons_wait_for_a_new_tag() {
        assert!(is_final("assets: matched 0 of 1 installers"));
        assert!(is_final("review: version style differs"));
        assert!(is_final(
            "release lookup failed: no GitHub release for tag v1 (tag without release?)"
        ));
        // These can change with time: rechecked after recheck_hours.
        assert!(!is_final("GitHub marks the release as a prerelease"));
        assert!(!is_final("open PR already exists: https://x"));
        assert!(!is_final(
            "maintained by @bot: the last 3 updates were all theirs"
        ));
        assert!(!is_final(
            "release is 2.0h old, younger than min_release_age_hours"
        ));
    }

    #[test]
    fn only_passing_problems_are_retried() {
        assert!(is_transient(
            "release lookup failed: cannot reach https://x: timed out"
        ));
        assert!(is_transient(
            "PR check failed (not submitting blind): search rate limited (403)"
        ));
        assert!(!is_transient(
            "release lookup failed: no SourceForge files found for 1.2 in the project feed"
        ));
        assert!(!is_transient(
            "release lookup failed: no GitLab release for v1 (not found (404): https://x)"
        ));
    }

    #[test]
    fn stable_package_sharing_a_channel_version_is_flagged() {
        let list = vec![
            candidate("LilyPond.LilyPond", "v2.27.6"),
            candidate("LilyPond.LilyPond.Unstable", "v2.27.6"),
            candidate("Foo.App", "v2.0"),
            candidate("Foo.App.Beta", "v2.1-beta"),
        ];
        let targets = channel_targets(&list);
        assert!(targets.contains(&("lilypond.lilypond".to_string(), "v2.27.6".to_string())));
        assert!(!targets.contains(&("foo.app".to_string(), "v2.0".to_string())));
    }
}

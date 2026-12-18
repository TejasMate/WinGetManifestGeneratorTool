//! The shared candidate step: every check a row must pass before submission.
//! `plan` runs [`check`] once per candidate and records the result in
//! [`Checks`]; `apply` runs [`verify_before_submit`] right before each
//! submission, so an unchecked or stale row never reaches submission.
//!
//! Checks, in order: vanity flag, tag filter and version clean-up
//! (`tagpick`), GitHub release (draft, prerelease, age), one-to-one asset
//! match (`assets`), current-URL reuse, existing update PR (`prcheck`).

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::Duration;

/// What the shared step verified for one plan item.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Checks {
    pub tag: bool,
    pub release: bool,
    /// Matched over needed installers, for example `3/3`.
    pub assets: String,
    pub current_urls: bool,
    /// New files exist, are fully uploaded and have a plausible size.
    /// Missing in plans made before this check: such plans must be redone.
    #[serde(default)]
    pub files: bool,
    /// The version matches the style WinGet uses for this package.
    #[serde(default)]
    pub version_style: bool,
    /// When the update-PR search ran; `None` when it was turned off.
    pub pr_checked_at: Option<String>,
    pub checked_at: String,
}

impl Checks {
    /// Every check that decides whether a submission is safe passed.
    pub fn complete(&self) -> bool {
        let assets_ok = self
            .assets
            .split_once('/')
            .map(|(got, need)| got == need && need != "0")
            .unwrap_or(false);
        self.tag && self.release && assets_ok && self.files && self.version_style
    }
}

/// Last check before manifest generation runs: the item went through [`check`],
/// and no open or merged PR has appeared since. A failed search blocks the item.
pub fn verify_before_submit(
    item: &crate::planner::PlanItem,
    token: Option<&str>,
    settings: &crate::config::PlanConfig,
    target_repo: &str,
) -> Result<(), String> {
    let Some(checks) = &item.checks else {
        return Err(
            "unchecked: plan was made without --urls or by an older version; run plan --urls again"
                .into(),
        );
    };
    if !checks.complete() {
        return Err(format!(
            "checks incomplete ({checks:?}); run plan --urls again"
        ));
    }
    if item.urls.is_empty() {
        return Err("no installer URLs".into());
    }
    if settings.file_check {
        crate::filecheck::still_available(&item.urls)?;
    }
    if settings.pr_check {
        let hits = crate::prcheck::update_prs(target_repo, &item.package_id, &item.version, token)
            .map_err(|error| format!("PR check failed (not submitting blind): {error}"))?;
        if let Some(hit) = hits.first() {
            return Err(format!("{} PR already exists: {}", hit.status(), hit.url));
        }
    }
    Ok(())
}

/// Age in hours of an ISO-8601 UTC time such as `2024-05-01T12:00:00Z`.
fn age_hours(published_at: &str) -> Option<f64> {
    let parsed = chrono::NaiveDateTime::parse_from_str(
        published_at.trim_end_matches('Z'),
        "%Y-%m-%dT%H:%M:%S",
    )
    .ok()?;
    let published = parsed.and_utc().timestamp() as f64;
    Some((crate::now_epoch() - published) / 3600.0)
}

/// Newest WinGet version of a package and its installer entries.
pub type CurrentManifest = (String, Vec<crate::assets::CurrentInstaller>);

pub struct PlanOptions {
    pub resolve_urls: bool,
    pub limit: Option<usize>,
    pub allow_vanity: bool,
    pub check_current_urls: bool,
    /// Keyed by lower-case package identifier.
    pub current: HashMap<String, CurrentManifest>,
    pub settings: crate::config::PlanConfig,
    pub target_repo: String,
    /// Check at most this many candidates over the network this run; the
    /// rest wait for the next run. Reused results do not count.
    pub max_checks: Option<usize>,
    /// Ignore saved plan results and check everything again.
    pub force: bool,
    /// Non-GitHub source per lower-case package id (`gitlab:<url>` etc.),
    /// from the index.
    pub extra_sources: HashMap<String, String>,
    /// Your GitHub login, to tell your PRs from others' in the history.
    pub my_login: Option<String>,
    /// Releases by `repo@tag`, used instead of a REST lookup when present:
    /// filled by the batched GraphQL lookup, or saved data in tests.
    pub fixed_releases: HashMap<String, crate::planner::Release>,
    /// Every open PR of the target repository, fetched once per run.
    /// `None` when it could not be fetched (then each package is searched).
    pub open_prs: Option<Vec<crate::prcheck::PrHit>>,
    /// Fetch the open-PR list inside the plan when `open_prs` is empty and
    /// at least one candidate needs checking.
    pub fetch_open_prs: bool,
    /// Shared pacing for parallel checks.
    pub pacer: Pacer,
}

pub fn update_command(
    package_id: &str,
    version: &str,
    urls: &[String],
    release_notes_url: Option<&str>,
) -> String {
    let mut command = format!("pkgscout update {package_id} --version {version}");
    if !urls.is_empty() {
        // pkgscout update takes `--urls <URLS>...` as separate arguments, not a list.
        command.push_str(&format!(" --urls {}", urls.join(" ")));
    }
    if let Some(url) = release_notes_url {
        command.push_str(&format!(" --release-notes-url {url}"));
    }
    command.push_str(" --submit");
    command
}

/// Spaces out GitHub calls across parallel checks: each kind of call waits
/// for its own turn, at least `gap` after the previous one.
#[derive(Debug, Default)]
pub struct Pacer {
    rest: std::sync::Mutex<Option<std::time::Instant>>,
    search: std::sync::Mutex<Option<std::time::Instant>>,
}

impl Pacer {
    fn wait(slot: &std::sync::Mutex<Option<std::time::Instant>>, gap: Duration) {
        let now = std::time::Instant::now();
        let start = {
            let mut next = slot.lock().unwrap();
            let start = next.map(|at| at.max(now)).unwrap_or(now);
            *next = Some(start + gap);
            start
        };
        if start > now {
            std::thread::sleep(start - now);
        }
    }

    pub fn rest(&self, gap: Duration) {
        Self::wait(&self.rest, gap);
    }

    pub fn search(&self, gap: Duration) {
        Self::wait(&self.search, gap);
    }
}

/// Check one candidate and, when it passes, build its plan item.
pub fn check(
    candidate: &crate::planner::Candidate,
    token: Option<&str>,
    options: &PlanOptions,
) -> std::result::Result<crate::planner::PlanItem, String> {
    if candidate.vanity_url && !options.allow_vanity {
        return Err("vanity URL: one installer URL is reused across versions with different hashes (use --allow-vanity)".into());
    }
    let tag = candidate.tag().to_string();
    let version = crate::tagpick::judge(
        &tag,
        &candidate.package_id,
        &candidate.winget_version,
        false,
    )
    .map_err(|reason| format!("tag filter: {reason:?}"))?;
    let version = crate::tagpick::fit_style(&version, &candidate.winget_version)
        .map_err(|why| format!("review: {why}"))?;

    if !options.resolve_urls {
        return Ok(crate::planner::PlanItem {
            package_id: candidate.package_id.clone(),
            repo: candidate.repo.clone(),
            command: update_command(&candidate.package_id, &version, &[], None),
            version,
            tag,
            urls: Vec::new(),
            vanity_url: candidate.vanity_url,
            published_at: None,
            // Nothing beyond the tag was checked: apply refuses this item.
            checks: None,
            release_notes_url: None,
        });
    }

    let is_github = candidate.repo.contains('/');
    // Duplicate check against the open-PR list first: it costs nothing and
    // saves the release lookup for packages that already have a PR.
    if let Some(open) = &options.open_prs
        && let Some(hit) = crate::prcheck::open_duplicate(open, &candidate.package_id, &version)
    {
        return Err(format!("open PR already exists: {}", hit.url));
    }
    let Some((current_version, installers)) = options
        .current
        .get(&candidate.package_id.to_ascii_lowercase())
    else {
        return Err("current manifest not found in winget-pkgs".into());
    };
    if installers.is_empty() {
        return Err("current manifest has no InstallerUrl entries".into());
    }

    let delay = Duration::from_millis(options.settings.rest_delay_ms);
    let fixed = options
        .fixed_releases
        .get(&format!("{}@{tag}", candidate.repo))
        .cloned();
    let release = if let Some(release) = fixed {
        Ok(release)
    } else if is_github {
        options.pacer.rest(delay);
        crate::planner::fetch_release(&candidate.repo, &tag, token, delay)
    } else {
        let source = options
            .extra_sources
            .get(&candidate.package_id.to_ascii_lowercase())
            .ok_or_else(|| format!("{} source: package not in the index", candidate.repo))?;
        let (kind, url) = source.split_once(':').unwrap_or(("", ""));
        crate::releases::fetch(kind, url, &tag, &version)
    }
    .map_err(|error| format!("release lookup failed: {error}"))?;
    if release.draft {
        return Err("release is a draft".into());
    }
    if release.prerelease && !options.settings.allow_prerelease {
        return Err("GitHub marks the release as a prerelease".into());
    }
    if options.settings.min_release_age_hours > 0.0
        && let Some(age) = release.published_at.as_deref().and_then(age_hours)
        && age < options.settings.min_release_age_hours
    {
        return Err(format!(
            "release is {age:.1}h old, younger than min_release_age_hours"
        ));
    }

    // SourceForge lists files for a whole project, where another product
    // can share an extension and architecture: only exact name templates.
    let matched = if candidate.repo == "sourceforge" {
        crate::assets::match_assets_exact(installers, &release.assets, current_version, &version)
    } else if candidate.repo == "rule" {
        crate::assets::match_by_url(installers, &release.assets, current_version, &version)
    } else {
        crate::assets::match_assets(installers, &release.assets, current_version, &version)
    };
    if !matched.complete() {
        let windows_assets = release
            .assets
            .iter()
            .filter(|url| crate::assets::extension_of(url).is_some())
            .count();
        return Err(format!(
            "assets: matched {} of {} installers ({} installer-type assets in release); unmatched: {}",
            matched.urls.len(),
            matched.needed,
            windows_assets,
            matched.unmatched.join(" ")
        ));
    }

    if options.check_current_urls
        && let Some(url) = matched.urls.iter().find(|url| {
            installers
                .iter()
                .any(|old| old.url.eq_ignore_ascii_case(url))
        })
    {
        return Err(format!(
            "new installer URL equals the current one (vanity URL, hash would change): {url}"
        ));
    }

    if options.settings.file_check {
        let pairs: Vec<(String, String)> = matched
            .urls
            .iter()
            .cloned()
            .zip(matched.replaces.iter().cloned())
            .collect();
        crate::filecheck::check(
            &pairs,
            &release.asset_info,
            options.settings.max_size_change,
        )
        .map_err(|why| format!("file check: {why}"))?;
    }
    // Installer type: a new file of another kind (Inno -> NSIS, MSI ->
    // EXE) causes manifest generation to fail or produce a wrong manifest.
    if options.settings.type_check {
        for (new_url, old_url) in matched.urls.iter().zip(matched.replaces.iter()) {
            let current_type = installers
                .iter()
                .find(|installer| installer.url.eq_ignore_ascii_case(old_url))
                .and_then(|installer| installer.installer_type.as_deref());
            if crate::filecheck::comparable(current_type.unwrap_or("")).is_none() {
                continue;
            }
            if let Some(sniffed) = crate::filecheck::sniff_type(new_url)
                && let Some((was, now)) = crate::filecheck::type_change(current_type, sniffed)
            {
                return Err(format!(
                    "review: installer type changed from {was} to {now}: {new_url}"
                ));
            }
        }
    }

    let (matched_count, matched_needed) = (matched.urls.len(), matched.needed);
    // GitHub: the engine fills release notes itself; other hosts need it given.
    let release_notes_url = if is_github {
        None
    } else {
        release.page_url.clone()
    };
    let mut pr_checked_at = None;
    if options.settings.pr_check {
        options
            .pacer
            .search(Duration::from_millis(options.settings.search_delay_ms));
        // One search gives the package's whole PR history: a PR for this
        // version, someone else keeping the package updated, or your own
        // PRs being closed again and again.
        let hits = crate::prcheck::package_prs(&options.target_repo, &candidate.package_id, token)
            .map_err(|error| format!("PR check failed (not submitting blind): {error}"))?;
        let rules = crate::prcheck::HistoryRules {
            my_login: options.my_login.as_deref(),
            maintainer_prs: options.settings.maintainer_prs,
            maintainer_grace_hours: options.settings.maintainer_grace_hours,
            release_age_hours: release.published_at.as_deref().and_then(age_hours),
        };
        match crate::prcheck::judge_history(&hits, &candidate.package_id, &version, &rules) {
            crate::prcheck::History::Clear => {}
            crate::prcheck::History::Duplicate(hit) => {
                return Err(format!("{} PR already exists: {}", hit.status(), hit.url));
            }
            crate::prcheck::History::Maintained { author, count } => {
                return Err(format!(
                    "maintained by @{author}: the last {count} updates were all theirs (publisher bot or maintainer); planned only if they have not submitted after {}h",
                    options.settings.maintainer_grace_hours
                ));
            }
            crate::prcheck::History::YoursRejected { closed, of, latest } => {
                return Err(format!(
                    "review: {closed} of your last {of} PRs for this package were closed without merge (latest {latest})"
                ));
            }
        }
        pr_checked_at = Some(crate::now_iso());
    }

    Ok(crate::planner::PlanItem {
        package_id: candidate.package_id.clone(),
        repo: candidate.repo.clone(),
        command: update_command(
            &candidate.package_id,
            &version,
            &matched.urls,
            release_notes_url.as_deref(),
        ),
        version,
        tag,
        urls: matched.urls,
        vanity_url: candidate.vanity_url,
        published_at: release.published_at,
        checks: Some(Checks {
            tag: true,
            release: true,
            assets: format!("{}/{}", matched_count, matched_needed),
            current_urls: options.check_current_urls,
            // Off by config counts as accepted, like pr_check.
            files: true,
            version_style: true,
            pr_checked_at,
            checked_at: crate::now_iso(),
        }),
        release_notes_url,
    })
}

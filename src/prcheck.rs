//! Duplicate PR check for removal work.
//!
//! Search GitHub PRs by package identifier in the title, then keep only
//! PRs whose title has the package, the exact version, and a removal word.
//! One search per package covers all its versions.

use std::collections::HashMap;
use std::time::Duration;

const USER_AGENT: &str = "winget-tool/0.1 (+duplicate PR check)";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrHit {
    pub number: u64,
    pub title: String,
    pub state: String,
    pub author: String,
    pub url: String,
}

impl PrHit {
    /// `open`, `merged`, or `closed`.
    pub fn status(&self) -> &str {
        if self.state == "merged" {
            "merged"
        } else if self.state == "open" {
            "open"
        } else {
            "closed"
        }
    }
}

fn percent_encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn contains_version_token(title_lower: &str, version_lower: &str) -> bool {
    if version_lower.is_empty() {
        return false;
    }
    let mut start = 0;
    while let Some(pos) = title_lower[start..].find(version_lower) {
        let at = start + pos;
        let before_ok = at == 0 || {
            let c = title_lower.as_bytes()[at - 1];
            !(c.is_ascii_digit() || c == b'.')
        };
        let end = at + version_lower.len();
        let after_ok = end >= title_lower.len() || {
            let c = title_lower.as_bytes()[end];
            !(c.is_ascii_digit() || c == b'.')
        };
        if before_ok && after_ok {
            return true;
        }
        start = at + 1;
    }
    false
}

/// True when the title is a removal PR for this package and version.
pub fn is_removal_pr(title: &str, package_id: &str, version: &str) -> bool {
    let lower = title.to_ascii_lowercase();
    if !lower.contains(&package_id.to_ascii_lowercase()) {
        return false;
    }
    if !contains_version_token(&lower, &version.to_ascii_lowercase()) {
        return false;
    }
    ["remove", "removed", "removal", "delete", "deletion"]
        .iter()
        .any(|word| lower.contains(word))
}

pub fn parse_search_body(body: &str) -> Vec<serde_json::Value> {
    let value: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
    value
        .get("items")
        .and_then(|items| items.as_array())
        .cloned()
        .unwrap_or_default()
}

fn hit_from_item(item: &serde_json::Value) -> Option<PrHit> {
    let pull = item.get("pull_request")?;
    let merged = pull
        .get("merged_at")
        .and_then(|value| value.as_str())
        .map(|value| !value.is_empty())
        .unwrap_or(false);
    let raw_state = item
        .get("state")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    let state = if merged {
        "merged".to_string()
    } else {
        raw_state.to_string()
    };
    Some(PrHit {
        number: item
            .get("number")
            .and_then(|value| value.as_u64())
            .unwrap_or(0),
        title: item
            .get("title")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .to_string(),
        state,
        author: item
            .pointer("/user/login")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .to_string(),
        url: item
            .get("html_url")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .to_string(),
    })
}

/// Overall status for one package and version from its PRs.
pub fn overall_status(hits: &[PrHit]) -> &str {
    if hits.iter().any(|hit| hit.status() == "open") {
        "open"
    } else if hits.iter().any(|hit| hit.status() == "merged") {
        "merged"
    } else if hits.iter().any(|hit| hit.status() == "closed") {
        "closed"
    } else {
        "none"
    }
}

#[derive(Debug, Clone)]
pub struct PrCheckRow {
    pub package_id: String,
    pub version: String,
    pub folder: String,
    pub status: String,
    pub pr_numbers: Vec<u64>,
    pub pr_urls: Vec<String>,
    pub error: String,
    pub cache_age_hours: Option<f64>,
}

/// Check each removal row. One GitHub search per package; rows of the
/// same package reuse that search result.
/// When `state` is given and `use_cache` is true, a saved search body is
/// reused with no network call. `force` always refetches.
/// `max_age_hours` limits the age of a saved body. None means no limit.
#[allow(clippy::too_many_arguments)]
pub fn check_rows_cached(
    rows: &[crate::vanity::RemovalRow],
    repo: &str,
    token: Option<&str>,
    limit: Option<usize>,
    state: Option<&crate::state::State>,
    use_cache: bool,
    force: bool,
    max_age_hours: Option<f64>,
) -> Vec<PrCheckRow> {
    let take = limit.unwrap_or(rows.len());
    let rows = &rows[..take.min(rows.len())];
    let mut by_package: HashMap<String, Vec<crate::vanity::RemovalRow>> = HashMap::new();
    for row in rows {
        by_package
            .entry(row.package_id.to_ascii_lowercase())
            .or_default()
            .push(row.clone());
    }
    let mut packages: Vec<String> = by_package.keys().cloned().collect();
    packages.sort();

    let mut out = Vec::new();
    let total_packages = packages.len();
    for (idx, package_lower) in packages.iter().enumerate() {
        let group = &by_package[package_lower];
        let package_id = group[0].package_id.clone();
        eprintln!(
            "pr-check: {}/{total_packages} {package_id} ({} rows)",
            idx + 1,
            group.len()
        );
        let cached_hits = if use_cache && !force {
            state
                .and_then(|s| s.pr_cached_entry(repo, package_lower))
                .and_then(|(body, checked)| {
                    let age_hours = checked.map(|t| ((crate::now_epoch() - t) / 3600.0).max(0.0));
                    if let (Some(limit), Some(age)) = (max_age_hours, age_hours) {
                        if age > limit {
                            eprintln!(
                                "pr-check: {package_id}: saved result is {age:.1}h old; refetching"
                            );
                            return None;
                        }
                    }
                    let mut hits: Vec<PrHit> = parse_search_body(&body)
                        .iter()
                        .filter_map(hit_from_item)
                        .collect();
                    hits.sort_by_key(|hit| hit.number);
                    hits.dedup_by_key(|hit| hit.number);
                    Some((hits, age_hours))
                })
        } else {
            None
        };
        let fetched: anyhow::Result<(Vec<PrHit>, Option<f64>)> = if let Some((hits, age)) = cached_hits {
            eprintln!("pr-check: {package_id}: from database cache");
            Ok((hits, age))
        } else {
            match fetch_with_retry(repo, &package_id, token) {
                Ok((hits, body)) => {
                    if let Some(s) = state {
                        s.save_pr_body(repo, package_lower, &body);
                    }
                    Ok((hits, None))
                }
                Err(error) => Err(error),
            }
        };
        match fetched {
            Ok((all_hits, cache_age_hours)) => {
                for row in group {
                    let hits: Vec<PrHit> = all_hits
                        .iter()
                        .filter(|hit| is_removal_pr(&hit.title, &row.package_id, &row.version))
                        .cloned()
                        .collect();
                    out.push(PrCheckRow {
                        package_id: row.package_id.clone(),
                        version: row.version.clone(),
                        folder: row.folder.clone(),
                        status: overall_status(&hits).to_string(),
                        pr_numbers: hits.iter().map(|hit| hit.number).collect(),
                        pr_urls: hits.iter().map(|hit| hit.url.clone()).collect(),
                        error: String::new(),
                        cache_age_hours,
                    });
                }
            }
            Err(error) => {
                for row in group {
                    out.push(PrCheckRow {
                        package_id: row.package_id.clone(),
                        version: row.version.clone(),
                        folder: row.folder.clone(),
                        status: "error".to_string(),
                        pr_numbers: Vec::new(),
                        pr_urls: Vec::new(),
                        error: error.to_string(),
                        cache_age_hours: None,
                    });
                }
            }
        }
    }
    out.sort_by(|a, b| {
        a.package_id
            .to_ascii_lowercase()
            .cmp(&b.package_id.to_ascii_lowercase())
            .then_with(|| crate::version::compare_versions(&a.version, &b.version))
    });
    out
}

fn fetch_with_retry(
    repo: &str,
    package_id: &str,
    token: Option<&str>,
) -> anyhow::Result<(Vec<PrHit>, String)> {
    let mut last_error = None;
    for attempt in 0..2u32 {
        match search_package_titles(repo, package_id, token) {
            Ok(result) => return Ok(result),
            Err(error) => {
                last_error = Some(error);
                if attempt == 0 {
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
        }
    }
    Err(last_error.unwrap())
}

fn search_package_titles(
    repo: &str,
    package_id: &str,
    token: Option<&str>,
) -> anyhow::Result<(Vec<PrHit>, String)> {
    // Version filter is done by the caller; fetch all title matches.
    let query = format!(r#"repo:{repo} is:pr "{package_id}" in:title"#);
    let url = format!(
        "https://api.github.com/search/issues?q={}&per_page=100",
        percent_encode(&query)
    );
    let mut request = ureq::get(&url)
        .set("User-Agent", USER_AGENT)
        .set("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(30));
    if let Some(token) = token.filter(|value| !value.trim().is_empty()) {
        request = request.set("Authorization", &format!("Bearer {token}"));
    }
    let body = request.call()?.into_string()?;
    let mut hits: Vec<PrHit> = parse_search_body(&body)
        .iter()
        .filter_map(hit_from_item)
        .collect();
    hits.sort_by_key(|hit| hit.number);
    hits.dedup_by_key(|hit| hit.number);
    Ok((hits, body))
}

/// The identifier appears as a whole: `Foo.Bar` is not found in `Foo.BarBaz`
/// or `Foo.Bar.Beta`.
fn contains_id_token(title_lower: &str, id_lower: &str) -> bool {
    let bytes = title_lower.as_bytes();
    let mut start = 0;
    while let Some(pos) = title_lower[start..].find(id_lower) {
        let at = start + pos;
        let end = at + id_lower.len();
        let part = |c: u8| c.is_ascii_alphanumeric() || c == b'.' || c == b'-' || c == b'_';
        let before_ok = at == 0 || !part(bytes[at - 1]);
        // A trailing dot is fine when a space or the end follows (sentence end).
        let after_ok = end >= bytes.len()
            || !part(bytes[end])
            || (bytes[end] == b'.' && (end + 1 >= bytes.len() || bytes[end + 1] == b' '));
        if before_ok && after_ok {
            return true;
        }
        start = at + 1;
    }
    false
}

/// True when the title is an update or new-version PR for this package and
/// version: it names both, and it is not a removal PR.
pub fn is_update_pr(title: &str, package_id: &str, version: &str) -> bool {
    let lower = title.to_ascii_lowercase();
    contains_id_token(&lower, &package_id.to_ascii_lowercase())
        && contains_version_token(&lower, &version.to_ascii_lowercase())
        && !is_removal_pr(title, package_id, version)
}

/// Open or merged PRs in `target_repo` that already add this version.
/// An error is returned when the search fails, so the caller can skip the
/// package instead of treating a failure as "no PR".
pub fn update_prs(
    target_repo: &str,
    package_id: &str,
    version: &str,
    token: Option<&str>,
) -> anyhow::Result<Vec<PrHit>> {
    let query = format!(r#"repo:{target_repo} is:pr "{package_id}" "{version}" in:title"#);
    let url = format!(
        "https://api.github.com/search/issues?q={}&per_page=100",
        percent_encode(&query)
    );
    let mut last_error = None;
    for attempt in 0..3u32 {
        let mut request = ureq::get(&url)
            .set("User-Agent", USER_AGENT)
            .set("Accept", "application/vnd.github+json")
            .timeout(Duration::from_secs(30));
        if let Some(token) = token.filter(|value| !value.trim().is_empty()) {
            request = request.set("Authorization", &format!("Bearer {token}"));
        }
        match request.call() {
            Ok(response) => {
                let body = response.into_string()?;
                let value: serde_json::Value = serde_json::from_str(&body)?;
                let items = value
                    .get("items")
                    .and_then(|items| items.as_array())
                    .ok_or_else(|| anyhow::anyhow!("search answer has no items"))?;
                return Ok(items
                    .iter()
                    .filter_map(hit_from_item)
                    .filter(|hit| is_update_pr(&hit.title, package_id, version))
                    .filter(|hit| hit.status() != "closed")
                    .collect());
            }
            Err(ureq::Error::Status(code, response)) if code == 403 || code == 429 => {
                let wait = crate::komac::rate_limit_wait(&response);
                eprintln!("  search rate limited ({code}), sleeping {wait}s");
                std::thread::sleep(Duration::from_secs(wait));
                last_error = Some(anyhow::anyhow!("search rate limited ({code})"));
            }
            Err(error) => {
                last_error = Some(anyhow::anyhow!("{error}"));
                std::thread::sleep(Duration::from_millis(1000 * u64::from(attempt + 1)));
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("search failed")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_our_removal_title() {
        assert!(is_removal_pr(
            "Remove version: AAAInternetPublishing.WTFast version 5.6.3.0",
            "AAAInternetPublishing.WTFast",
            "5.6.3.0"
        ));
    }

    #[test]
    fn matches_wingetbot_deletion_title() {
        assert!(is_removal_pr(
            "Automatic deletion of AAAInternetPublishing.WTFast 5.6.3.0",
            "AAAInternetPublishing.WTFast",
            "5.6.3.0"
        ));
    }

    #[test]
    fn update_pr_titles() {
        assert!(is_update_pr("New version: Foo.Bar version 1.2.3", "Foo.Bar", "1.2.3"));
        assert!(is_update_pr("Foo.Bar 1.2.3", "foo.bar", "1.2.3"));
        assert!(!is_update_pr("New version: Foo.Bar version 1.2.30", "Foo.Bar", "1.2.3"));
        assert!(!is_update_pr("Remove version: Foo.Bar version 1.2.3", "Foo.Bar", "1.2.3"));
        assert!(!is_update_pr("New version: Foo.BarBaz 1.2.3", "Foo.Bar", "1.2.3"));
        assert!(!is_update_pr("New version: Foo.Bar.Beta 1.2.3", "Foo.Bar", "1.2.3"));
    }

    #[test]
    fn rejects_update_and_other_version() {
        assert!(!is_removal_pr(
            "Automatic update of AAAInternetPublishing.WTFast 5.6.3.0",
            "AAAInternetPublishing.WTFast",
            "5.6.3.0"
        ));
        assert!(!is_removal_pr(
            "Automatic deletion of AAAInternetPublishing.WTFast 5.6.0.0",
            "AAAInternetPublishing.WTFast",
            "5.6.3.0"
        ));
        assert!(!is_removal_pr(
            "Remove version: AAAInternetPublishing.WTFast version 5.6.3.0",
            "AAAInternetPublishing.WTFast",
            "5.6.3"
        ));
    }

    #[test]
    fn parses_search_items() {
        let body = r#"{"items":[{"number":496369,"title":"Automatic deletion of AAAInternetPublishing.WTFast 5.6.3.0","state":"open","html_url":"https://github.com/microsoft/winget-pkgs/pull/496369","user":{"login":"wingetbot"},"pull_request":{"merged_at":null}},{"number":503090,"title":"Remove version: AAAInternetPublishing.WTFast version 5.6.3.0","state":"closed","html_url":"https://github.com/microsoft/winget-pkgs/pull/503090","user":{"login":"TejasMate"},"pull_request":{"merged_at":"2026-12-11T00:00:00Z"}}]}"#;
        let items = parse_search_body(body);
        let hits: Vec<PrHit> = items.iter().filter_map(hit_from_item).collect();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].status(), "open");
        assert_eq!(hits[1].status(), "merged");
        assert_eq!(overall_status(&hits), "open");
    }
}

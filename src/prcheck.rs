//! Duplicate PR check for removal work.
//!
//! Search GitHub PRs by package identifier in the title, then keep only
//! PRs whose title has the package, the exact version, and a removal word.
//! One search per package covers all its versions.

use std::collections::HashMap;
use std::time::Duration;

const USER_AGENT: &str = "pkgscout/0.1 (+duplicate PR check)";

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
    if !contains_id_token(&lower, &package_id.to_ascii_lowercase()) {
        return false;
    }
    if !contains_version_token(&lower, &version.to_ascii_lowercase()) {
        return false;
    }
    ["remove", "removed", "removal", "delete", "deletion"]
        .iter()
        .any(|word| lower.contains(word))
}

/// The items of a search answer. A body that is not a search answer, or one
/// GitHub marks as incomplete, is an error: reading it as "no PRs" would make
/// a failed search look like a package nobody has touched.
pub fn parse_search_body(body: &str) -> anyhow::Result<Vec<serde_json::Value>> {
    let value: serde_json::Value = serde_json::from_str(body)
        .map_err(|error| anyhow::anyhow!("search answer is not JSON ({error})"))?;
    if value
        .get("incomplete_results")
        .and_then(|flag| flag.as_bool())
        == Some(true)
    {
        anyhow::bail!("search answer is incomplete (GitHub timed out)");
    }
    value
        .get("items")
        .and_then(|items| items.as_array())
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("search answer has no items"))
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
                    if let (Some(limit), Some(age)) = (max_age_hours, age_hours)
                        && age > limit
                    {
                        eprintln!(
                            "pr-check: {package_id}: saved result is {age:.1}h old; refetching"
                        );
                        return None;
                    }
                    let items = parse_search_body(&body).ok()?;
                    let mut hits: Vec<PrHit> = items.iter().filter_map(hit_from_item).collect();
                    hits.sort_by_key(|hit| hit.number);
                    hits.dedup_by_key(|hit| hit.number);
                    Some((hits, age_hours))
                })
        } else {
            None
        };
        let fetched: anyhow::Result<(Vec<PrHit>, Option<f64>)> =
            if let Some((hits, age)) = cached_hits {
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

/// Search results are read at most this many pages deep (100 PRs a page).
const MAX_SEARCH_PAGES: u32 = 3;

/// One search request, waiting out rate limits. Returns the raw body.
fn search_page(url: &str, token: Option<&str>) -> anyhow::Result<String> {
    let token = token.filter(|value| !value.trim().is_empty());
    let mut last_error = None;
    for attempt in 0..3u32 {
        let mut request = crate::http::get(url)
            .set("User-Agent", USER_AGENT)
            .set("Accept", "application/vnd.github+json")
            .timeout(Duration::from_secs(30));
        if let Some(token) = token {
            request = request.set("Authorization", &format!("Bearer {token}"));
        }
        let outcome = request.call();
        // The search API allows 30 requests a minute with a token and 10
        // without: keep under that so a long list does not run into 403s.
        std::thread::sleep(Duration::from_millis(if token.is_some() {
            2100
        } else {
            6500
        }));
        match outcome {
            Ok(response) => return Ok(response.into_string()?),
            Err(crate::http::Error::Status(code, response)) if code == 403 || code == 429 => {
                let wait = crate::planner::rate_limit_wait(&response);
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

fn search_package_titles(
    repo: &str,
    package_id: &str,
    token: Option<&str>,
) -> anyhow::Result<(Vec<PrHit>, String)> {
    // Version filter is done by the caller; fetch all title matches, newest first,
    // reading further pages while a page is full.
    let query = format!(r#"repo:{repo} is:pr "{package_id}" in:title"#);
    let mut items: Vec<serde_json::Value> = Vec::new();
    for page in 1..=MAX_SEARCH_PAGES {
        let url = format!(
            "https://api.github.com/search/issues?q={}&sort=created&order=desc&per_page=100&page={page}",
            percent_encode(&query)
        );
        let body = search_page(&url, token)?;
        let page_items = parse_search_body(&body)?;
        let full = page_items.len() >= 100;
        items.extend(page_items);
        if !full {
            break;
        }
    }
    let mut hits: Vec<PrHit> = items.iter().filter_map(hit_from_item).collect();
    hits.sort_by_key(|hit| hit.number);
    hits.dedup_by_key(|hit| hit.number);
    // Keep the merged answer in the form the saved-result reader expects.
    let body = serde_json::json!({ "items": items }).to_string();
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

/// Every PR in `target_repo` with the package identifier in its title,
/// newest first (at most 100: plenty for the latest versions). An error is
/// returned when the search fails, so callers can skip the package instead
/// of treating a failure as "no PR".
pub fn package_prs(
    target_repo: &str,
    package_id: &str,
    token: Option<&str>,
) -> anyhow::Result<Vec<PrHit>> {
    let query = format!(r#"repo:{target_repo} is:pr "{package_id}" in:title"#);
    let url = format!(
        "https://api.github.com/search/issues?q={}&sort=created&order=desc&per_page=100",
        percent_encode(&query)
    );
    let mut last_error = None;
    for attempt in 0..3u32 {
        let mut request = crate::http::get(&url)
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
                let mut hits: Vec<PrHit> = items.iter().filter_map(hit_from_item).collect();
                hits.sort_by_key(|hit| std::cmp::Reverse(hit.number));
                return Ok(hits);
            }
            Err(crate::http::Error::Status(code, response)) if code == 403 || code == 429 => {
                let wait = crate::planner::rate_limit_wait(&response);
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

/// POST one GraphQL query; returns the `data` object. Needs a token.
pub fn graphql(
    query: &str,
    variables: serde_json::Value,
    token: &str,
) -> anyhow::Result<serde_json::Value> {
    let mut last_error = None;
    for attempt in 0..3u32 {
        let result = crate::http::post("https://api.github.com/graphql")
            .set("User-Agent", USER_AGENT)
            .set("Authorization", &format!("Bearer {token}"))
            .timeout(Duration::from_secs(60))
            .send_json(serde_json::json!({ "query": query, "variables": variables }));
        match result {
            Ok(response) => {
                let value: serde_json::Value = response.into_json()?;
                if let Some(errors) = value.get("errors").filter(|e| !e.is_null()) {
                    // Partial data (for example one missing repository) is
                    // still useful; only a missing `data` is a failure.
                    if value.get("data").map(|d| d.is_null()).unwrap_or(true) {
                        anyhow::bail!("GraphQL error: {errors}");
                    }
                }
                return Ok(value.get("data").cloned().unwrap_or_default());
            }
            Err(crate::http::Error::Status(code, response))
                if code == 403 || code == 429 || code >= 500 =>
            {
                let wait = crate::planner::rate_limit_wait(&response).min(120);
                eprintln!("  GraphQL {code}, waiting {wait}s");
                std::thread::sleep(Duration::from_secs(wait));
                last_error = Some(anyhow::anyhow!("GraphQL HTTP {code}"));
            }
            Err(error) => {
                last_error = Some(anyhow::anyhow!("{error}"));
                std::thread::sleep(Duration::from_secs(2 * u64::from(attempt + 1)));
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("GraphQL failed")))
}

/// Every open PR of `target_repo` (title, author, link), fetched once per
/// run with GraphQL, 100 per page. Duplicates are then found locally instead
/// of with one search per package. Merged PRs need no list: a fresh
/// winget-pkgs clone already contains their manifests.
pub fn open_prs(target_repo: &str, token: &str) -> anyhow::Result<Vec<PrHit>> {
    let (owner, name) = target_repo
        .split_once('/')
        .ok_or_else(|| anyhow::anyhow!("target_repo must be owner/name"))?;
    let query = "query($owner:String!,$name:String!,$after:String){repository(owner:$owner,name:$name){pullRequests(states:OPEN,first:100,after:$after){nodes{number title url author{login}}pageInfo{hasNextPage endCursor}}}}";
    let mut hits = Vec::new();
    let mut after = serde_json::Value::Null;
    loop {
        let data = graphql(
            query,
            serde_json::json!({ "owner": owner, "name": name, "after": after }),
            token,
        )?;
        let page = data
            .pointer("/repository/pullRequests")
            .ok_or_else(|| anyhow::anyhow!("no pullRequests in answer"))?;
        for node in page
            .get("nodes")
            .and_then(|n| n.as_array())
            .into_iter()
            .flatten()
        {
            hits.push(PrHit {
                number: node.get("number").and_then(|v| v.as_u64()).unwrap_or(0),
                title: node
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                state: "open".to_string(),
                author: node
                    .pointer("/author/login")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                url: node
                    .get("url")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
            });
        }
        let more = page
            .pointer("/pageInfo/hasNextPage")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !more {
            break;
        }
        after = page
            .pointer("/pageInfo/endCursor")
            .cloned()
            .unwrap_or_default();
    }
    Ok(hits)
}

/// An open PR (from [`open_prs`]) that already adds this version.
pub fn open_duplicate<'a>(open: &'a [PrHit], package_id: &str, version: &str) -> Option<&'a PrHit> {
    open.iter()
        .find(|hit| is_update_pr(&hit.title, package_id, version))
}

/// Open or merged PRs that already add this version.
pub fn update_prs(
    target_repo: &str,
    package_id: &str,
    version: &str,
    token: Option<&str>,
) -> anyhow::Result<Vec<PrHit>> {
    Ok(package_prs(target_repo, package_id, token)?
        .into_iter()
        .filter(|hit| is_update_pr(&hit.title, package_id, version))
        .filter(|hit| hit.status() != "closed")
        .collect())
}

/// A PR that adds or updates this package, any version (not a removal).
pub fn is_update_pr_any_version(title: &str, package_id: &str) -> bool {
    let lower = title.to_ascii_lowercase();
    contains_id_token(&lower, &package_id.to_ascii_lowercase())
        && lower.chars().any(|c| c.is_ascii_digit())
        && !["remove", "removed", "removal", "delete", "deletion"]
            .iter()
            .any(|word| lower.contains(word))
}

/// The version a PR title names after the package identifier:
/// `New version: Foo.Bar version 1.2.3` and `Update Foo.Bar to v1.2.3`
/// both give `1.2.3`.
pub fn title_version(title: &str, package_id: &str) -> Option<String> {
    let lower = title.to_ascii_lowercase();
    let at = lower.find(&package_id.to_ascii_lowercase())? + package_id.len();
    title[at..]
        .split(|c: char| c.is_whitespace() || c == '(' || c == ')' || c == ',')
        .map(|word| word.trim_matches(|c: char| c == '"' || c == '\'' || c == '`'))
        .map(|word| {
            word.strip_prefix(['v', 'V'])
                .filter(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
                .unwrap_or(word)
        })
        .find(|word| word.starts_with(|c: char| c.is_ascii_digit()))
        .map(|word| word.trim_end_matches('.').to_string())
}

/// Your open update PRs for this package with an older version than
/// `new_version`: the ones a new submission makes useless.
pub fn superseded<'a>(
    hits: &'a [PrHit],
    package_id: &str,
    new_version: &str,
    my_login: &str,
    new_pr: Option<u64>,
) -> Vec<&'a PrHit> {
    hits.iter()
        .filter(|hit| hit.state == "open" && hit.author.eq_ignore_ascii_case(my_login))
        .filter(|hit| Some(hit.number) != new_pr)
        .filter(|hit| is_update_pr_any_version(&hit.title, package_id))
        .filter(|hit| {
            title_version(&hit.title, package_id)
                .map(|old| {
                    crate::version::compare_versions(&old, new_version) == std::cmp::Ordering::Less
                })
                .unwrap_or(false)
        })
        .collect()
}

/// Send one write request to the GitHub REST API.
fn github_write(
    method: &str,
    url: &str,
    body: serde_json::Value,
    token: &str,
) -> anyhow::Result<()> {
    let request = if method == "PATCH" {
        crate::http::patch(url)
    } else {
        crate::http::post(url)
    };
    request
        .set("User-Agent", USER_AGENT)
        .set("Accept", "application/vnd.github+json")
        .set("Authorization", &format!("Bearer {token}"))
        .timeout(Duration::from_secs(30))
        .send_json(body)?;
    Ok(())
}

/// Close your older open PRs for a package after a newer version was
/// submitted, each with a comment pointing at the new PR. Returns the URLs
/// closed.
pub fn close_superseded(
    target_repo: &str,
    package_id: &str,
    new_version: &str,
    new_pr_url: &str,
    my_login: &str,
    token: &str,
) -> anyhow::Result<Vec<String>> {
    let new_pr = new_pr_url
        .rsplit('/')
        .next()
        .and_then(|n| n.parse::<u64>().ok());
    let hits = package_prs(target_repo, package_id, Some(token))?;
    let mut closed = Vec::new();
    for hit in superseded(&hits, package_id, new_version, my_login, new_pr) {
        let api = format!("https://api.github.com/repos/{target_repo}");
        github_write(
            "POST",
            &format!("{api}/issues/{}/comments", hit.number),
            serde_json::json!({ "body": format!("Superseded by {new_pr_url} (version {new_version}).") }),
            token,
        )?;
        github_write(
            "PATCH",
            &format!("{api}/pulls/{}", hit.number),
            serde_json::json!({ "state": "closed" }),
            token,
        )?;
        closed.push(hit.url.clone());
    }
    Ok(closed)
}

/// What the package's PR history says about planning this version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum History {
    /// Nothing against it.
    Clear,
    /// An open or merged PR already adds this version.
    Duplicate(PrHit),
    /// The last `count` merged updates all came from one other account
    /// (the publisher's bot or a regular maintainer).
    Maintained { author: String, count: usize },
    /// Several of your own recent PRs for the package were closed unmerged.
    YoursRejected {
        closed: usize,
        of: usize,
        latest: String,
    },
}

/// Settings for [`judge_history`].
pub struct HistoryRules<'a> {
    pub my_login: Option<&'a str>,
    /// How many latest merged updates by one account mean "maintained";
    /// 0 turns the check off.
    pub maintainer_prs: usize,
    /// Plan anyway when the release is older than this and the maintainer
    /// has not submitted it.
    pub maintainer_grace_hours: f64,
    pub release_age_hours: Option<f64>,
}

pub fn judge_history(
    hits: &[PrHit],
    package_id: &str,
    version: &str,
    rules: &HistoryRules,
) -> History {
    if let Some(hit) = hits
        .iter()
        .find(|hit| is_update_pr(&hit.title, package_id, version) && hit.status() != "closed")
    {
        return History::Duplicate(hit.clone());
    }
    let mine = |hit: &&PrHit| {
        rules
            .my_login
            .map(|login| hit.author.eq_ignore_ascii_case(login))
            .unwrap_or(false)
    };
    let updates: Vec<&PrHit> = hits
        .iter()
        .filter(|hit| is_update_pr_any_version(&hit.title, package_id))
        .collect();

    // Your own recent PRs: closed without merge again and again.
    let my_recent: Vec<&&PrHit> = updates.iter().filter(|hit| mine(hit)).take(3).collect();
    let my_closed = my_recent
        .iter()
        .filter(|hit| hit.status() == "closed")
        .count();
    if my_recent.len() >= 2 && my_closed >= 2 {
        return History::YoursRejected {
            closed: my_closed,
            of: my_recent.len(),
            latest: my_recent[0].url.clone(),
        };
    }

    // Someone else keeps the package up to date.
    if rules.maintainer_prs > 0 {
        let merged: Vec<&&PrHit> = updates
            .iter()
            .filter(|hit| hit.status() == "merged")
            .take(rules.maintainer_prs)
            .collect();
        let late = rules
            .release_age_hours
            .map(|age| age > rules.maintainer_grace_hours)
            .unwrap_or(false);
        if merged.len() == rules.maintainer_prs && !late {
            let author = &merged[0].author;
            let same = merged
                .iter()
                .all(|hit| hit.author.eq_ignore_ascii_case(author));
            if same && !author.is_empty() && !mine(merged[0]) {
                return History::Maintained {
                    author: author.clone(),
                    count: merged.len(),
                };
            }
        }
    }
    History::Clear
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_from_pr_titles() {
        assert_eq!(
            title_version("New version: Foo.Bar version 1.2.3", "Foo.Bar").as_deref(),
            Some("1.2.3")
        );
        assert_eq!(
            title_version("Update Foo.Bar to v1.2.3", "Foo.Bar").as_deref(),
            Some("1.2.3")
        );
        assert_eq!(
            title_version("Foo.Bar 2.0 (#123)", "Foo.Bar").as_deref(),
            Some("2.0")
        );
        assert_eq!(title_version("Remove Foo.Bar", "Foo.Bar"), None);
    }

    #[test]
    fn only_my_older_open_prs_are_superseded() {
        let hit = |number: u64, title: &str, state: &str, author: &str| PrHit {
            number,
            title: title.into(),
            state: state.into(),
            author: author.into(),
            url: format!("https://github.com/o/r/pull/{number}"),
        };
        let hits = vec![
            hit(9, "New version: Foo.Bar version 1.3.0", "open", "me"),
            hit(8, "New version: Foo.Bar version 1.2.0", "open", "me"),
            hit(7, "New version: Foo.Bar version 1.1.0", "open", "someone"),
            hit(6, "New version: Foo.Bar version 1.0.0", "closed", "me"),
            hit(5, "Remove version: Foo.Bar version 0.9", "open", "me"),
            hit(4, "New version: Foo.Bar.Beta version 1.0.0", "open", "me"),
            hit(3, "New version: Foo.Bar version 1.4.0", "open", "Me"),
        ];
        let found: Vec<u64> = superseded(&hits, "Foo.Bar", "1.3.0", "me", Some(9))
            .iter()
            .map(|h| h.number)
            .collect();
        assert_eq!(found, vec![8]);
    }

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

    fn hit(number: u64, title: &str, state: &str, author: &str) -> PrHit {
        PrHit {
            number,
            title: title.to_string(),
            state: state.to_string(),
            author: author.to_string(),
            url: format!("https://github.com/microsoft/winget-pkgs/pull/{number}"),
        }
    }

    #[test]
    fn history_decides_duplicates_maintainers_and_rejections() {
        let rules = HistoryRules {
            my_login: Some("Me"),
            maintainer_prs: 3,
            maintainer_grace_hours: 72.0,
            release_age_hours: Some(10.0),
        };
        let bot = vec![
            hit(30, "New version: Foo.Bar version 1.3", "merged", "foo-bot"),
            hit(20, "New version: Foo.Bar version 1.2", "merged", "foo-bot"),
            hit(10, "New version: Foo.Bar version 1.1", "merged", "foo-bot"),
        ];
        assert_eq!(
            judge_history(&bot, "Foo.Bar", "1.4", &rules),
            History::Maintained {
                author: "foo-bot".into(),
                count: 3
            }
        );
        // The bot is late: past the grace period, plan anyway.
        let late = HistoryRules {
            release_age_hours: Some(100.0),
            ..rules
        };
        assert_eq!(judge_history(&bot, "Foo.Bar", "1.4", &late), History::Clear);
        // Mixed authors: nobody owns it.
        let mut mixed = bot.clone();
        mixed[1].author = "someone".into();
        assert_eq!(
            judge_history(&mixed, "Foo.Bar", "1.4", &late),
            History::Clear
        );
        // A PR for this version exists.
        let mut open = bot.clone();
        open.insert(0, hit(40, "New version: Foo.Bar version 1.4", "open", "x"));
        assert!(matches!(
            judge_history(&open, "Foo.Bar", "1.4", &late),
            History::Duplicate(_)
        ));
        // Your own PRs keep getting closed.
        let mine = vec![
            hit(50, "New version: Foo.Bar version 1.3", "closed", "Me"),
            hit(40, "New version: Foo.Bar version 1.2", "closed", "me"),
            hit(30, "New version: Foo.Bar version 1.1", "merged", "Me"),
        ];
        assert!(matches!(
            judge_history(&mine, "Foo.Bar", "1.4", &late),
            History::YoursRejected {
                closed: 2,
                of: 3,
                ..
            }
        ));
        // Removal PRs by a bot do not make it a maintainer.
        let removals = vec![
            hit(
                3,
                "Automatic deletion of Foo.Bar 1.0",
                "merged",
                "wingetbot",
            ),
            hit(
                2,
                "Remove version: Foo.Bar version 0.9",
                "merged",
                "wingetbot",
            ),
            hit(
                1,
                "Remove version: Foo.Bar version 0.8",
                "merged",
                "wingetbot",
            ),
        ];
        assert_eq!(
            judge_history(&removals, "Foo.Bar", "1.4", &rules),
            History::Clear
        );
    }

    #[test]
    fn open_list_finds_duplicates_locally() {
        let open = vec![
            hit(9, "New version: Foo.Bar version 1.4", "open", "x"),
            hit(8, "New version: Foo.BarBaz version 1.4", "open", "y"),
        ];
        assert_eq!(
            open_duplicate(&open, "Foo.Bar", "1.4").map(|h| h.number),
            Some(9)
        );
        assert!(open_duplicate(&open, "Foo.Bar", "1.5").is_none());
        assert!(open_duplicate(&open, "Foo.Baz", "1.4").is_none());
    }

    #[test]
    fn update_pr_titles() {
        assert!(is_update_pr(
            "New version: Foo.Bar version 1.2.3",
            "Foo.Bar",
            "1.2.3"
        ));
        assert!(is_update_pr("Foo.Bar 1.2.3", "foo.bar", "1.2.3"));
        assert!(!is_update_pr(
            "New version: Foo.Bar version 1.2.30",
            "Foo.Bar",
            "1.2.3"
        ));
        assert!(!is_update_pr(
            "Remove version: Foo.Bar version 1.2.3",
            "Foo.Bar",
            "1.2.3"
        ));
        assert!(!is_update_pr(
            "New version: Foo.BarBaz 1.2.3",
            "Foo.Bar",
            "1.2.3"
        ));
        assert!(!is_update_pr(
            "New version: Foo.Bar.Beta 1.2.3",
            "Foo.Bar",
            "1.2.3"
        ));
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
        let items = parse_search_body(body).unwrap();
        let hits: Vec<PrHit> = items.iter().filter_map(hit_from_item).collect();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].status(), "open");
        assert_eq!(hits[1].status(), "merged");
        assert_eq!(overall_status(&hits), "open");
    }

    #[test]
    fn removal_match_needs_the_whole_identifier() {
        assert!(!is_removal_pr(
            "Remove version: Foo.BarBaz version 1.0",
            "Foo.Bar",
            "1.0"
        ));
        assert!(!is_removal_pr(
            "Remove version: Foo.Bar.Beta version 1.0",
            "Foo.Bar",
            "1.0"
        ));
        assert!(is_removal_pr(
            "Remove version: Foo.Bar version 1.0",
            "Foo.Bar",
            "1.0"
        ));
    }

    #[test]
    fn a_bad_search_answer_is_an_error_not_no_prs() {
        assert!(parse_search_body("<html>rate limited</html>").is_err());
        assert!(parse_search_body(r#"{"message":"Validation Failed"}"#).is_err());
        assert!(parse_search_body(r#"{"incomplete_results":true,"items":[]}"#).is_err());
        assert_eq!(
            parse_search_body(r#"{"incomplete_results":false,"items":[]}"#)
                .unwrap()
                .len(),
            0
        );
    }
}

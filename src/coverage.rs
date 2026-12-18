//! Who keeps each package updated: from the merged PRs of the target
//! repository over the last `coverage.days` days.
//!
//! - **automated**: an automated account updated it. An account counts as
//!   automated when it merged at least `automated_prs` PRs across at least
//!   `automated_packages` packages in the window, or its name says `bot`.
//! - **people**: only other accounts (publishers, maintainers) updated it.
//! - **none**: nobody updated it in the window.
//!
//! Your own account (`my_login`) never counts: packages only you update
//! are `none`. The plan checks `none` first, then `people`, then
//! `automated`, so updates nobody else will send go first.
//!
//! The PR list is kept in the database and fetched incrementally: each run
//! asks only for PRs merged since the newest one on record.

use crate::state::State;
use std::collections::{HashMap, HashSet};

const DAY: f64 = 86_400.0;

/// One merged PR, as kept in the database.
#[derive(Debug, Clone, PartialEq)]
pub struct MergedPr {
    pub number: u64,
    pub merged_epoch: f64,
    pub author: String,
    pub title: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Coverage {
    None,
    People,
    Automated,
}

impl Coverage {
    pub fn as_str(self) -> &'static str {
        match self {
            Coverage::None => "none",
            Coverage::People => "people",
            Coverage::Automated => "automated",
        }
    }
}

/// Settings for [`classify`].
#[derive(Debug, Clone)]
pub struct Rules<'a> {
    pub automated_prs: usize,
    pub automated_packages: usize,
    pub my_login: Option<&'a str>,
}

fn parse_epoch(text: &str) -> Option<f64> {
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|time| time.timestamp() as f64)
}

/// Merged PRs in one time window (at most 1,000: the search limit).
fn fetch_window(
    target_repo: &str,
    from: &str,
    to: &str,
    token: &str,
) -> anyhow::Result<Vec<MergedPr>> {
    let query = "query($q:String!,$after:String){search(query:$q,type:ISSUE,first:100,after:$after){pageInfo{hasNextPage endCursor} nodes{... on PullRequest{number title mergedAt author{login}}}}}";
    let search = format!("repo:{target_repo} is:pr is:merged merged:{from}..{to}");
    let mut out = Vec::new();
    let mut after = serde_json::Value::Null;
    loop {
        let data = crate::prcheck::graphql(
            query,
            serde_json::json!({ "q": search, "after": after }),
            token,
        )?;
        let nodes = data
            .pointer("/search/nodes")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        for node in nodes {
            let (Some(number), Some(merged)) = (
                node.get("number").and_then(|v| v.as_u64()),
                node.get("mergedAt")
                    .and_then(|v| v.as_str())
                    .and_then(parse_epoch),
            ) else {
                continue;
            };
            out.push(MergedPr {
                number,
                merged_epoch: merged,
                author: node
                    .pointer("/author/login")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                title: node
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
            });
        }
        if data
            .pointer("/search/pageInfo/hasNextPage")
            .and_then(|v| v.as_bool())
            != Some(true)
        {
            return Ok(out);
        }
        after = data
            .pointer("/search/pageInfo/endCursor")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
    }
}

/// Fetch PRs merged since the newest one on record (or `days` back), in
/// six-hour windows so each stays under the search limit. Returns how many
/// were added.
pub fn refresh(state: &State, target_repo: &str, days: f64, token: &str) -> anyhow::Result<usize> {
    let now = crate::now_epoch();
    let oldest_wanted = now - days * DAY;
    let mut start = state
        .newest_merged_epoch()
        .map(|newest| newest - 3600.0)
        .unwrap_or(oldest_wanted)
        .max(oldest_wanted);
    let mut added = 0;
    let started = std::time::Instant::now();
    while start < now {
        let end = (start + 6.0 * 3600.0).min(now);
        let format = |epoch: f64| {
            chrono::DateTime::from_timestamp(epoch as i64, 0)
                .map(|time| time.format("%Y-%m-%dT%H:%M:%SZ").to_string())
                .unwrap_or_default()
        };
        let prs = fetch_window(target_repo, &format(start), &format(end), token)?;
        added += state.save_merged_prs(&prs)?;
        start = end + 1.0;
        if added > 0 && added % 5000 < prs.len() {
            eprintln!(
                "coverage: {added} PRs fetched ({:.0}s)",
                started.elapsed().as_secs_f64()
            );
        }
    }
    state.prune_merged_prs(oldest_wanted)?;
    Ok(added)
}

/// The package a PR title names: the longest dotted token that is a known
/// package identifier (`New version: Foo.Bar version 1.2` -> `foo.bar`).
pub fn package_of(title: &str, known: &HashSet<String>) -> Option<String> {
    let mut tokens: Vec<String> = title
        .split(|c: char| {
            c.is_whitespace() || matches!(c, ':' | ',' | '(' | ')' | '[' | ']' | '`' | '"' | '\'')
        })
        .map(|token| token.trim_end_matches('.').to_ascii_lowercase())
        .filter(|token| {
            token.contains('.') && token.starts_with(|c: char| c.is_ascii_alphanumeric())
        })
        .collect();
    tokens.sort_by_key(|token| std::cmp::Reverse(token.len()));
    tokens.into_iter().find(|token| known.contains(token))
}

/// Coverage of every package from the stored PRs and the package index.
pub fn load(state: &State, rules: &Rules) -> HashMap<String, Coverage> {
    let known: HashSet<String> = state
        .cached_index()
        .unwrap_or_default()
        .into_iter()
        .map(|package| package.package_id.to_ascii_lowercase())
        .collect();
    classify(&state.merged_prs(), &known, rules)
}

/// Coverage per package (lower-case id) from the PRs in the window.
/// Packages that are not in the map are `None`.
pub fn classify(
    prs: &[MergedPr],
    known: &HashSet<String>,
    rules: &Rules,
) -> HashMap<String, Coverage> {
    let me = rules.my_login.map(str::to_ascii_lowercase);
    let mut by_author: HashMap<String, (usize, HashSet<String>)> = HashMap::new();
    let mut by_package: HashMap<String, HashSet<String>> = HashMap::new();
    for pr in prs {
        let author = pr.author.to_ascii_lowercase();
        if author.is_empty() || Some(&author) == me.as_ref() {
            continue;
        }
        let Some(package) = package_of(&pr.title, known) else {
            continue;
        };
        let entry = by_author.entry(author.clone()).or_default();
        entry.0 += 1;
        entry.1.insert(package.clone());
        by_package.entry(package).or_default().insert(author);
    }
    let automated: HashSet<&String> = by_author
        .iter()
        .filter(|(author, (prs, packages))| {
            author.contains("bot")
                || (*prs >= rules.automated_prs && packages.len() >= rules.automated_packages)
        })
        .map(|(author, _)| author)
        .collect();
    by_package
        .into_iter()
        .map(|(package, authors)| {
            let class = if authors.iter().any(|author| automated.contains(author)) {
                Coverage::Automated
            } else {
                Coverage::People
            };
            (package, class)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pr(number: u64, author: &str, title: &str) -> MergedPr {
        MergedPr {
            number,
            merged_epoch: 0.0,
            author: author.into(),
            title: title.into(),
        }
    }

    #[test]
    fn finds_the_package_in_titles() {
        let known: HashSet<String> = ["foo.bar", "foo.bar.beta", "vendor.app"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            package_of("New version: Foo.Bar.Beta version 1.2.3", &known).as_deref(),
            Some("foo.bar.beta")
        );
        assert_eq!(
            package_of("Update Foo.Bar to 2.0 (#123)", &known).as_deref(),
            Some("foo.bar")
        );
        assert_eq!(
            package_of("New package: Other.Thing version 1.0", &known),
            None
        );
    }

    #[test]
    fn heavy_accounts_are_automated_and_mine_never_counts() {
        let known: HashSet<String> = (0..40)
            .map(|i| format!("pkg.n{i}"))
            .chain(["solo.app".into(), "mine.app".into()])
            .collect();
        let mut prs: Vec<MergedPr> = (0..120)
            .map(|i| {
                pr(
                    i,
                    "busyaccount",
                    &format!("New version: Pkg.N{} version 1.{i}", i % 40),
                )
            })
            .collect();
        prs.push(pr(500, "publisher", "New version: Solo.App version 2.0"));
        prs.push(pr(501, "publisher", "New version: Pkg.N1 version 9.0"));
        prs.push(pr(502, "me", "New version: Mine.App version 1.1"));
        prs.push(pr(503, "release-bot", "New version: Solo.App version 2.1"));
        let rules = Rules {
            automated_prs: 100,
            automated_packages: 30,
            my_login: Some("Me"),
        };
        let map = classify(&prs, &known, &rules);
        assert_eq!(map["pkg.n1"], Coverage::Automated);
        // A name with "bot" is automated however few PRs it has.
        assert_eq!(map["solo.app"], Coverage::Automated);
        assert!(
            !map.contains_key("mine.app"),
            "my own PRs do not cover a package"
        );
        let rules = Rules {
            automated_prs: 1000,
            automated_packages: 30,
            my_login: None,
        };
        let map = classify(&prs[..121], &known, &rules);
        assert_eq!(map["pkg.n1"], Coverage::People);
        assert_eq!(map["solo.app"], Coverage::People);
    }
}

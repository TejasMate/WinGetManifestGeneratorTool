//! Facts about GitHub repositories that GraphQL gives cheaply in batches:
//! archived or not, the current owner/name (renames and transfers), and
//! stars (to check popular packages first). Kept in the database for a week.

use crate::state::State;
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoInfo {
    pub archived: bool,
    /// The repository's current `owner/name`; differs after a rename or
    /// transfer (GitHub redirects the old address).
    pub name_with_owner: String,
    pub stars: u64,
}

impl RepoInfo {
    /// The new address when the repository moved.
    pub fn moved_to(&self, repo: &str) -> Option<&str> {
        (!self.name_with_owner.is_empty() && !self.name_with_owner.eq_ignore_ascii_case(repo))
            .then_some(self.name_with_owner.as_str())
    }
}

const REFRESH_SECONDS: f64 = 7.0 * 24.0 * 3600.0;

/// Info for these repositories: from the database when younger than a
/// week, else fetched in batches of 50 and saved. Without a token only the
/// saved info is returned.
pub fn get(state: &State, repos: &[String], token: Option<&str>) -> HashMap<String, RepoInfo> {
    let mut found = state.repo_infos(REFRESH_SECONDS);
    let missing: Vec<String> = repos
        .iter()
        .map(|repo| repo.to_ascii_lowercase())
        .filter(|repo| repo.contains('/') && !found.contains_key(repo))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let Some(token) = token else { return found };
    if missing.is_empty() {
        return found;
    }
    let started = std::time::Instant::now();
    let mut fetched = 0usize;
    for chunk in missing.chunks(50) {
        let mut query = String::from("query{");
        for (index, repo) in chunk.iter().enumerate() {
            let (owner, name) = repo.split_once('/').unwrap_or(("", ""));
            let quote = |text: &str| serde_json::to_string(text).unwrap_or_default();
            query.push_str(&format!(
                "r{index}:repository(owner:{},name:{}){{isArchived nameWithOwner stargazerCount}}",
                quote(owner),
                quote(name)
            ));
        }
        query.push('}');
        let data = match crate::prcheck::graphql(&query, serde_json::Value::Null, token) {
            Ok(data) => data,
            Err(error) => {
                eprintln!("  repository info batch failed ({error})");
                continue;
            }
        };
        for (index, repo) in chunk.iter().enumerate() {
            let Some(node) = data.get(format!("r{index}")).filter(|n| !n.is_null()) else {
                continue;
            };
            let info = RepoInfo {
                archived: node
                    .get("isArchived")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                name_with_owner: node
                    .get("nameWithOwner")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                stars: node
                    .get("stargazerCount")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
            };
            let _ = state.save_repo_info(repo, &info);
            found.insert(repo.clone(), info);
            fetched += 1;
        }
    }
    eprintln!(
        "repository info: {fetched} fetched for {} repos in {:.1}s ({} from the database)",
        missing.len(),
        started.elapsed().as_secs_f64(),
        found.len() - fetched
    );
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moved_repos() {
        let info = RepoInfo {
            archived: false,
            name_with_owner: "NewOwner/tool".into(),
            stars: 5,
        };
        assert_eq!(info.moved_to("oldowner/tool"), Some("NewOwner/tool"));
        assert_eq!(info.moved_to("newowner/TOOL"), None);
        let unknown = RepoInfo {
            archived: false,
            name_with_owner: String::new(),
            stars: 0,
        };
        assert_eq!(unknown.moved_to("a/b"), None);
    }
}

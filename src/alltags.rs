//! Every tag of every GitHub repository, for learning tag patterns
//! (`patterns`). The release feed shows only the ~10 newest releases; a
//! package's pattern needs its whole history.
//!
//! Tags come from `git ls-remote` (no API quota) and are kept in the
//! database. Each run refreshes the oldest entries within a time budget, so
//! a full pull (~8,000 repos, ~20 minutes) is spread over several runs and
//! each repository is refreshed about once a week.

use crate::state::State;
use rayon::prelude::*;
use std::time::{Duration, Instant};

pub struct Refresh {
    pub fetched: usize,
    pub failed: usize,
    pub left: usize,
    pub seconds: f64,
}

/// Refresh repositories whose stored tags are older than `max_age_days`
/// (never-fetched first, then oldest), `parallel` at a time, stopping new
/// work after `budget`.
pub fn refresh(
    state: &State,
    max_age_days: f64,
    budget: Duration,
    parallel: usize,
) -> anyhow::Result<Refresh> {
    let started = Instant::now();
    let due = state.all_tags_due(max_age_days * 86_400.0)?;
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(parallel.max(1))
        .build()?;
    let mut fetched = 0usize;
    let mut failed = 0usize;
    let mut done = 0usize;
    // Batches keep the budget check close to real time and save progress
    // as it goes.
    for chunk in due.chunks(parallel.max(1) * 8) {
        if started.elapsed() >= budget {
            break;
        }
        let results: Vec<(String, Vec<String>, Option<String>)> = pool.install(|| {
            chunk
                .par_iter()
                .map(|repo| {
                    let (tags, error) = crate::fetch::fetch_tags(repo);
                    (repo.clone(), tags, error)
                })
                .collect()
        });
        for (repo, tags, error) in results {
            done += 1;
            if error.is_some() {
                failed += 1;
                // Stamped anyway, so a gone repository waits a week too.
                state.save_all_tags(&repo, &[])?;
            } else {
                fetched += 1;
                state.save_all_tags(&repo, &tags)?;
            }
        }
    }
    Ok(Refresh {
        fetched,
        failed,
        left: due.len() - done,
        seconds: started.elapsed().as_secs_f64(),
    })
}

/// Tags to learn a pattern from: the stored full list plus the sweep's
/// recent tags (which may be newer than the stored list).
pub fn for_learning(stored: Option<&Vec<String>>, recent: &[String]) -> Vec<String> {
    let mut tags: Vec<String> = recent.to_vec();
    if let Some(stored) = stored {
        let seen: std::collections::HashSet<&str> = recent.iter().map(String::as_str).collect();
        tags.extend(
            stored
                .iter()
                .filter(|tag| !seen.contains(tag.as_str()))
                .cloned(),
        );
    }
    tags
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn learning_tags_merge_without_duplicates() {
        let stored = vec!["v1.0".to_string(), "v1.1".to_string()];
        let recent = vec!["v1.1".to_string(), "v1.2".to_string()];
        assert_eq!(
            for_learning(Some(&stored), &recent),
            vec!["v1.1", "v1.2", "v1.0"]
        );
        assert_eq!(for_learning(None, &recent), recent);
    }

    #[test]
    fn due_repos_oldest_first_and_saved() {
        let dir = std::env::temp_dir().join(format!("wt-alltags-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("alltags.db");
        let _ = std::fs::remove_file(&db);
        let state = State::open(&db).unwrap();
        state
            .save_index(&[
                crate::index::PackageRef {
                    package_id: "A.A".into(),
                    winget_version: "1.0".into(),
                    github_repo: "a/a".into(),
                    manifest_path: "x".into(),
                    extra_source: String::new(),
                    versions: vec!["1.0".into()],
                },
                crate::index::PackageRef {
                    package_id: "B.B".into(),
                    winget_version: "1.0".into(),
                    github_repo: "b/b".into(),
                    manifest_path: "x".into(),
                    extra_source: String::new(),
                    versions: vec!["1.0".into()],
                },
            ])
            .unwrap();
        assert_eq!(state.all_tags_due(86_400.0).unwrap(), vec!["a/a", "b/b"]);
        state.save_all_tags("a/a", &["v1.0".to_string()]).unwrap();
        assert_eq!(state.all_tags_due(86_400.0).unwrap(), vec!["b/b"]);
        assert_eq!(
            state.all_tags().get("a/a").unwrap(),
            &vec!["v1.0".to_string()]
        );
    }
}

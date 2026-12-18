//! `doctor`: one preflight before a batch run. Checks git, the winget-pkgs
//! clone, the database, the GitHub token and its scopes, and the fork.

use crate::state::State;
use serde_json::Value;
use std::path::Path;
use std::time::Duration;

#[derive(Debug, PartialEq, Eq)]
enum Level {
    Ok,
    Warn,
    Fail,
}

struct Check {
    level: Level,
    name: &'static str,
    detail: String,
}

fn check(level: Level, name: &'static str, detail: impl Into<String>) -> Check {
    Check {
        level,
        name,
        detail: detail.into(),
    }
}

/// Run every check, print the results, and return whether none failed.
pub fn run(repo_root: &Path, db: &Path, target_repo: &str, token: Option<&str>) -> bool {
    let mut checks = vec![check_git(), check_repo_root(repo_root), check_database(db)];
    checks.extend(check_github(target_repo, token));

    for item in &checks {
        let mark = match item.level {
            Level::Ok => "ok  ",
            Level::Warn => "warn",
            Level::Fail => "FAIL",
        };
        println!("[{mark}] {:<14} {}", item.name, item.detail);
    }
    let failed = checks.iter().filter(|c| c.level == Level::Fail).count();
    let warned = checks.iter().filter(|c| c.level == Level::Warn).count();
    println!();
    if failed == 0 {
        println!("ready ({warned} warning(s))");
    } else {
        println!("not ready: {failed} check(s) failed");
    }
    failed == 0
}

fn check_git() -> Check {
    match std::process::Command::new("git").arg("--version").output() {
        Ok(output) if output.status.success() => check(
            Level::Ok,
            "git",
            String::from_utf8_lossy(&output.stdout).trim().to_string(),
        ),
        _ => check(Level::Fail, "git", "git was not found on PATH"),
    }
}

fn check_repo_root(repo_root: &Path) -> Check {
    if repo_root.join("manifests").is_dir() {
        check(
            Level::Ok,
            "winget-pkgs",
            format!("{} (manifests folder found)", repo_root.display()),
        )
    } else {
        check(
            Level::Fail,
            "winget-pkgs",
            format!(
                "no manifests folder in {}; set repo_root or --repo-root",
                repo_root.display()
            ),
        )
    }
}

fn check_database(db: &Path) -> Check {
    if !db.exists() {
        return check(
            Level::Warn,
            "database",
            format!(
                "no database at {}; run `pkgscout index` first",
                db.display()
            ),
        );
    }
    match State::open_read_only(db) {
        Ok(state) => {
            let packages = state.cached_index().map(|v| v.len()).unwrap_or(0);
            if packages == 0 {
                check(
                    Level::Warn,
                    "database",
                    format!(
                        "{} opens but the index is empty; run `pkgscout index`",
                        db.display()
                    ),
                )
            } else {
                check(
                    Level::Ok,
                    "database",
                    format!("{} ({packages} packages indexed)", db.display()),
                )
            }
        }
        Err(error) => check(
            Level::Fail,
            "database",
            format!("{} cannot be opened: {error}", db.display()),
        ),
    }
}

fn github_get(url: &str, token: &str) -> Result<(Value, Option<String>), String> {
    let response = crate::http::get(url)
        .set(
            "User-Agent",
            concat!("pkgscout/", env!("CARGO_PKG_VERSION")),
        )
        .set("Accept", "application/vnd.github+json")
        .set("Authorization", &format!("Bearer {token}"))
        .timeout(Duration::from_secs(20))
        .call()
        .map_err(|error| match error {
            crate::http::Error::Status(code, _) => format!("HTTP {code}"),
            other => other.to_string(),
        })?;
    let scopes = response.header("X-OAuth-Scopes").map(str::to_string);
    let value = response.into_json::<Value>().map_err(|e| e.to_string())?;
    Ok((value, scopes))
}

/// Whether the scopes of a classic token let it open pull requests from a
/// fork. `None` means the token reports no scopes (fine-grained or app).
fn scopes_allow_pull_requests(scopes: &str) -> bool {
    scopes
        .split(',')
        .map(str::trim)
        .any(|scope| scope == "repo" || scope == "public_repo")
}

fn check_github(target_repo: &str, token: Option<&str>) -> Vec<Check> {
    let Some(token) = token else {
        return vec![check(
            Level::Fail,
            "token",
            "no GitHub token: set GITHUB_TOKEN or run `pkgscout token update`",
        )];
    };
    let (user, scopes) = match github_get("https://api.github.com/user", token) {
        Ok(found) => found,
        Err(error) => {
            return vec![check(
                Level::Fail,
                "token",
                format!("GitHub rejected the token or could not be reached ({error})"),
            )];
        }
    };
    let login = user
        .get("login")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut checks = Vec::new();
    match scopes.as_deref() {
        Some(scopes) if scopes_allow_pull_requests(scopes) => checks.push(check(
            Level::Ok,
            "token",
            format!("valid for {login} (scopes: {scopes})"),
        )),
        Some(scopes) => checks.push(check(
            Level::Fail,
            "token",
            format!("valid for {login}, but scopes `{scopes}` lack `public_repo` or `repo`"),
        )),
        None => checks.push(check(
            Level::Ok,
            "token",
            format!("valid for {login} (fine-grained or app token: scopes are not shown)"),
        )),
    }

    let name = target_repo.split('/').nth(1).unwrap_or("winget-pkgs");
    let fork_url = format!("https://api.github.com/repos/{login}/{name}");
    match github_get(&fork_url, token) {
        Ok((fork, _)) => {
            let is_fork = fork.get("fork").and_then(Value::as_bool).unwrap_or(false);
            let branch = fork
                .get("default_branch")
                .and_then(Value::as_str)
                .unwrap_or("master");
            if !is_fork {
                checks.push(check(
                    Level::Warn,
                    "fork",
                    format!("{login}/{name} exists but is not a fork of {target_repo}"),
                ));
            } else {
                let compare = format!(
                    "https://api.github.com/repos/{target_repo}/compare/{branch}...{login}:{branch}"
                );
                match github_get(&compare, token) {
                    Ok((diff, _)) => {
                        let behind = diff.get("behind_by").and_then(Value::as_u64).unwrap_or(0);
                        if behind == 0 {
                            checks.push(check(
                                Level::Ok,
                                "fork",
                                format!("{login}/{name} is level with {target_repo}"),
                            ));
                        } else {
                            checks.push(check(
                                Level::Warn,
                                "fork",
                                format!(
                                    "{login}/{name} is {behind} commit(s) behind; run `pkgscout sync`"
                                ),
                            ));
                        }
                    }
                    Err(error) => checks.push(check(
                        Level::Warn,
                        "fork",
                        format!("exists; sync status could not be read ({error})"),
                    )),
                }
            }
        }
        Err(error) if error == "HTTP 404" => checks.push(check(
            Level::Fail,
            "fork",
            format!("{login}/{name} does not exist; fork {target_repo} on GitHub first"),
        )),
        Err(error) => checks.push(check(
            Level::Warn,
            "fork",
            format!("could not read {login}/{name} ({error})"),
        )),
    }

    if let Ok((limit, _)) = github_get("https://api.github.com/rate_limit", token) {
        let core = &limit["resources"]["core"];
        if let (Some(remaining), Some(total)) = (
            core.get("remaining").and_then(Value::as_u64),
            core.get("limit").and_then(Value::as_u64),
        ) {
            let level = if remaining < 100 {
                Level::Warn
            } else {
                Level::Ok
            };
            checks.push(check(
                level,
                "rate limit",
                format!("{remaining} of {total} REST calls left this hour"),
            ));
        }
    }
    checks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classic_scopes_need_repo_or_public_repo() {
        assert!(scopes_allow_pull_requests("repo, workflow"));
        assert!(scopes_allow_pull_requests("public_repo"));
        assert!(!scopes_allow_pull_requests("read:user, gist"));
        assert!(!scopes_allow_pull_requests(""));
    }

    #[test]
    fn missing_repo_root_and_database_are_reported() {
        let dir = std::env::temp_dir().join(format!("pkgscout-doctor-{}", std::process::id()));
        let root = check_repo_root(&dir);
        assert_eq!(root.level, Level::Fail);
        let db = check_database(&dir.join("none.db"));
        assert_eq!(db.level, Level::Warn);
        assert!(db.detail.contains("pkgscout index"));
    }

    #[test]
    fn without_a_token_the_github_checks_fail_once() {
        let checks = check_github("microsoft/winget-pkgs", None);
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].level, Level::Fail);
    }
}

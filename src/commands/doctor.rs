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

/// The checks as one JSON object, for a CI preflight step.
fn report_json(checks: &[Check]) -> Value {
    let status = |level: &Level| match level {
        Level::Ok => "ok",
        Level::Warn => "warn",
        Level::Fail => "fail",
    };
    let failed = checks.iter().filter(|c| c.level == Level::Fail).count();
    let warned = checks.iter().filter(|c| c.level == Level::Warn).count();
    serde_json::json!({
        "ready": failed == 0,
        "failed": failed,
        "warnings": warned,
        "checks": checks
            .iter()
            .map(|c| serde_json::json!({
                "name": c.name,
                "status": status(&c.level),
                "detail": c.detail,
            }))
            .collect::<Vec<_>>(),
    })
}

/// Run every check, print the results, and return whether none failed.
pub fn run(
    repo_root: &Path,
    db: &Path,
    target_repo: &str,
    token: Option<&str>,
    json: bool,
) -> bool {
    let mut checks = vec![check_git(), check_repo_root(repo_root), check_database(db)];
    checks.extend(check_github(target_repo, token));

    if json {
        let report = report_json(&checks);
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_default()
        );
        return report["ready"].as_bool().unwrap_or(false);
    }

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
        checks.extend(rate_limit_checks(&limit));
    }
    checks
}

/// One check per quota in a `/rate_limit` answer: REST (`core`) and GraphQL.
/// Below 100 left is a warning; none left fails, since `apply` and the
/// duplicate-PR checks would stop part-way.
fn rate_limit_checks(limit: &Value) -> Vec<Check> {
    [
        ("core", "rate limit", "REST calls"),
        ("graphql", "graphql limit", "GraphQL points"),
    ]
    .into_iter()
    .filter_map(|(key, name, unit)| {
        let quota = &limit["resources"][key];
        let remaining = quota.get("remaining").and_then(Value::as_u64)?;
        let total = quota.get("limit").and_then(Value::as_u64)?;
        let level = match remaining {
            0 => Level::Fail,
            1..100 => Level::Warn,
            _ => Level::Ok,
        };
        Some(check(
            level,
            name,
            format!("{remaining} of {total} {unit} left this hour"),
        ))
    })
    .collect()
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

    #[test]
    fn rate_limits_cover_rest_and_graphql() {
        let limit = serde_json::json!({"resources": {
            "core": {"limit": 5000, "remaining": 4000},
            "graphql": {"limit": 5000, "remaining": 40},
        }});
        let checks = rate_limit_checks(&limit);
        assert_eq!(checks.len(), 2);
        assert_eq!(checks[0].level, Level::Ok);
        assert_eq!(checks[1].name, "graphql limit");
        assert_eq!(checks[1].level, Level::Warn);
        let spent = serde_json::json!({"resources": {
            "graphql": {"limit": 5000, "remaining": 0},
        }});
        let checks = rate_limit_checks(&spent);
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].level, Level::Fail);
    }

    #[test]
    fn json_report_counts_failures_and_warnings() {
        let checks = vec![
            check(Level::Ok, "git", "fine"),
            check(Level::Warn, "database", "none"),
            check(Level::Fail, "token", "missing"),
        ];
        let report = report_json(&checks);
        assert_eq!(report["ready"], false);
        assert_eq!(report["failed"], 1);
        assert_eq!(report["warnings"], 1);
        assert_eq!(report["checks"][2]["status"], "fail");
        assert_eq!(report["checks"][0]["name"], "git");
    }
}

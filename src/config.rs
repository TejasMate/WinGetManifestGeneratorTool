//! Settings file, `pkgscout.toml` by default.
//!
//! Every value has a built-in default, so the file is optional and may hold
//! only the keys you want to change. A command-line flag wins over the file.
//!
//! ```toml
//! repo_root = "../winget-pkgs"
//! db = "data/upstream_state.db"
//! token_env = "GITHUB_TOKEN"
//! target_repo = "microsoft/winget-pkgs"
//! my_login = "your-github-login"  # tells your PRs from others'; env PKGSCOUT_MY_LOGIN wins
//!
//! [plan]
//! rest_delay_ms = 750          # pause between GitHub REST calls
//! search_delay_ms = 2500       # pause between GitHub search calls (30/min limit)
//! min_release_age_hours = 0.0  # skip releases younger than this (assets still uploading)
//! allow_prerelease = false     # GitHub's prerelease flag
//! pr_check = true              # skip when an open or merged PR has this version
//! file_check = true            # HEAD each new installer, compare size with the current one
//! max_size_change = 4.0        # allowed size factor either way
//! recheck_hours = 24.0         # reuse a saved result for the same package and tag
//! maintainer_prs = 3           # last N merged updates by one other account: leave it to them
//! maintainer_grace_hours = 72  # ...unless they have not submitted after this long
//! parallel = 4                 # candidates checked at the same time
//! type_check = true            # review when a new installer's type changed
//!
//! [[skip]]                     # packages never to update; `*` matches anything
//! id = "Example.Package.*"
//! reason = "publisher submits updates itself"
//!
//! [apply]
//! pause_seconds = 0            # wait between PR submissions
//! retries = 2                  # extra tries after a temporary failure
//! retry_wait_seconds = 30      # first wait; doubles for each later try
//! ```

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const DEFAULT_FILE: &str = "pkgscout.toml";

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub repo_root: PathBuf,
    pub db: PathBuf,
    pub token_env: String,
    pub target_repo: String,
    /// Your GitHub login (the account submitting PRs). Used to tell
    /// your PRs from others'. The PKGSCOUT_MY_LOGIN variable wins.
    pub my_login: Option<String>,
    pub plan: PlanConfig,
    pub apply: ApplyConfig,
    pub dead_urls: DeadUrlConfig,
    pub coverage: CoverageConfig,
    pub download: DownloadConfig,
    /// Folder of `*.toml` source rules for packages on ordinary websites.
    pub rules_dir: PathBuf,
    /// Packages never to update, each with the reason.
    pub skip: Vec<SkipRule>,
}

/// One skip-list entry. `id` is a package identifier; `*` matches any
/// characters (`BtbN.FFmpeg.*`). Case does not matter.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SkipRule {
    pub id: String,
    pub reason: String,
}

/// Case-insensitive match where `*` stands for any run of characters.
pub fn glob_matches(pattern: &str, text: &str) -> bool {
    let pattern = pattern.to_ascii_lowercase();
    let text = text.to_ascii_lowercase();
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if !text.starts_with(first) || !text.ends_with(last) || text.len() < first.len() + last.len() {
        return false;
    }
    let mut rest = &text[first.len()..text.len() - last.len()];
    for part in &parts[1..parts.len() - 1] {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    true
}

impl Config {
    /// Your GitHub login: PKGSCOUT_MY_LOGIN, else `my_login`.
    pub fn my_login(&self) -> Option<String> {
        std::env::var("PKGSCOUT_MY_LOGIN")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .or_else(|| self.my_login.clone())
    }

    /// The reason a package is on the skip list, if it is.
    pub fn skip_reason(&self, package_id: &str) -> Option<&str> {
        self.skip
            .iter()
            .find(|rule| glob_matches(&rule.id, package_id))
            .map(|rule| rule.reason.as_str())
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlanConfig {
    pub rest_delay_ms: u64,
    pub search_delay_ms: u64,
    pub min_release_age_hours: f64,
    pub allow_prerelease: bool,
    pub pr_check: bool,
    /// HEAD each new installer and compare its size with the current one.
    pub file_check: bool,
    /// Largest allowed size change, as a factor either way (4.0 = a quarter
    /// to four times the current file).
    pub max_size_change: f64,
    /// Reuse a saved plan result for the same package and tag for this many
    /// hours. Applies to both planned and skipped results.
    pub recheck_hours: f64,
    /// When the last N merged updates of a package all came from one other
    /// account (the publisher's bot or a maintainer), leave it to them.
    /// 0 turns this off.
    pub maintainer_prs: usize,
    /// ...unless the release is older than this and they have not
    /// submitted it yet.
    pub maintainer_grace_hours: f64,
    /// Read the first 2 MB of each new installer and send the package to
    /// review when its type differs from the manifest (Inno -> NSIS, ...).
    pub type_check: bool,
    /// Candidates checked at the same time. GitHub calls stay spaced by
    /// rest_delay_ms and search_delay_ms however many run at once.
    pub parallel: usize,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ApplyConfig {
    pub pause_seconds: u64,
    /// Extra tries after a temporary failure (network,
    /// rate limit, server error). 0 turns retries off.
    pub retries: u32,
    /// Wait before the first retry; doubles for each later one.
    pub retry_wait_seconds: u64,
    /// After a submission, close your older open PRs for the same package
    /// (needs `my_login`).
    pub close_superseded: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            repo_root: PathBuf::from("../winget-pkgs"),
            db: PathBuf::from("data/upstream_state.db"),
            token_env: "GITHUB_TOKEN".to_string(),
            target_repo: "microsoft/winget-pkgs".to_string(),
            my_login: None,
            plan: PlanConfig::default(),
            apply: ApplyConfig::default(),
            dead_urls: DeadUrlConfig::default(),
            rules_dir: PathBuf::from("rules"),
            coverage: CoverageConfig::default(),
            download: DownloadConfig::default(),
            skip: Vec::new(),
        }
    }
}

/// `download`: limits on installer downloads, so a CI run cannot hang on a
/// stalled server or fill the disk with an oversized file. 0 turns a limit off.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct DownloadConfig {
    /// Refuse an installer larger than this many megabytes (checked against
    /// the announced size, and again while reading).
    pub max_download_mb: u64,
    /// Give up on one installer after this many seconds, retries included.
    pub download_timeout_secs: u64,
}

impl Default for DownloadConfig {
    fn default() -> Self {
        Self {
            max_download_mb: 4096,
            download_timeout_secs: 1800,
        }
    }
}

/// `coverage`: who keeps each package updated, from merged PRs.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct CoverageConfig {
    /// Days of merged PRs to look at.
    pub days: f64,
    /// An account with at least this many merged PRs ...
    pub automated_prs: usize,
    /// ... across at least this many packages counts as automated.
    pub automated_packages: usize,
}

impl Default for CoverageConfig {
    fn default() -> Self {
        Self {
            days: 120.0,
            automated_prs: 100,
            automated_packages: 30,
        }
    }
}

/// `dead-urls`: when an installer URL counts as dead, and how hard to check.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct DeadUrlConfig {
    /// Days from the first failure to the latest one before a URL is
    /// reported. Any success in between starts over.
    pub fail_days: f64,
    /// Different days with a failure, at least.
    pub min_failed_days: i64,
    /// Recheck a URL that is failing after this many hours.
    pub failing_hours: f64,
    /// Recheck a working URL after this many days.
    pub healthy_days: f64,
    /// Requests at the same time, and at most this many to one host.
    pub workers: usize,
    pub per_host: usize,
    pub timeout_seconds: u64,
}

impl Default for DeadUrlConfig {
    fn default() -> Self {
        Self {
            fail_days: 30.0,
            min_failed_days: 4,
            failing_hours: 20.0,
            healthy_days: 14.0,
            workers: 16,
            per_host: 4,
            timeout_seconds: 30,
        }
    }
}

impl Default for ApplyConfig {
    fn default() -> Self {
        Self {
            pause_seconds: 0,
            retries: 2,
            retry_wait_seconds: 30,
            close_superseded: true,
        }
    }
}

impl Default for PlanConfig {
    fn default() -> Self {
        Self {
            rest_delay_ms: 750,
            search_delay_ms: 2500,
            min_release_age_hours: 0.0,
            allow_prerelease: false,
            pr_check: true,
            file_check: true,
            max_size_change: 4.0,
            recheck_hours: 24.0,
            maintainer_prs: 3,
            maintainer_grace_hours: 72.0,
            parallel: 4,
            type_check: true,
        }
    }
}

impl Config {
    /// Load `explicit` (must exist), else `pkgscout.toml` in the current
    /// folder when present, else the built-in defaults.
    pub fn load(explicit: Option<&Path>) -> Result<Self> {
        let Some(path) = Self::locate(explicit) else {
            return Ok(Self::default());
        };
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading config {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("parsing config {}", path.display()))
    }

    /// The settings file [`load`](Self::load) would read: `explicit`, else
    /// `pkgscout.toml` in the current folder if it exists, else none.
    pub fn locate(explicit: Option<&Path>) -> Option<PathBuf> {
        match explicit {
            Some(path) => Some(path.to_path_buf()),
            None => {
                let default = PathBuf::from(DEFAULT_FILE);
                default.exists().then_some(default)
            }
        }
    }

    pub fn parse(text: &str) -> Result<Self> {
        Ok(toml::from_str(text)?)
    }

    /// The GitHub token from the configured environment variable, falling back
    /// to the OS credential store (`pkgscout token update`) outside `CI=true`.
    pub fn token(&self) -> Option<String> {
        let from_env = std::env::var(&self.token_env).ok();
        #[cfg(not(test))]
        let fallback = crate::engine::token::TokenManager::stored_token;
        #[cfg(test)]
        let fallback = || None;
        resolve_token(from_env, fallback)
    }
}

/// The starter file `config init` writes.
const STARTER: &str = include_str!("../pkgscout.example.toml");

/// Write the starter settings file to `path`. An existing file is kept
/// unless `force` is set.
pub fn init_file(path: &Path, force: bool) -> Result<()> {
    if path.exists() && !force {
        anyhow::bail!("{} exists; use --force to replace it", path.display());
    }
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, STARTER).with_context(|| format!("writing {}", path.display()))
}

/// Where the settings in effect came from, for `config show`.
pub struct ShowContext<'a> {
    /// The settings file read, if any.
    pub file: Option<&'a Path>,
    /// `--repository` or PKGSCOUT_REPOSITORY, if given.
    pub repository_override: Option<&'a str>,
    /// Value of the token variable, if set (never printed).
    pub token_from_env: Option<&'a str>,
    /// Whether the credential store holds a token.
    pub token_in_store: bool,
}

impl Config {
    /// The settings in effect, as text: where they came from, the token
    /// status (never the token), then every value as TOML.
    pub fn show(&self, context: &ShowContext) -> Result<String> {
        let mut out = String::new();
        match context.file {
            Some(path) => out.push_str(&format!("settings file : {}\n", path.display())),
            None => out.push_str(&format!(
                "settings file : none ({DEFAULT_FILE} not found; built-in defaults)\n"
            )),
        }
        match context.repository_override {
            Some(repo) => out.push_str(&format!(
                "target repo   : {repo} (--repository or PKGSCOUT_REPOSITORY)\n"
            )),
            None => out.push_str(&format!("target repo   : {}\n", self.target_repo)),
        }
        let env_set = context
            .token_from_env
            .is_some_and(|value| !value.trim().is_empty());
        let token = if env_set {
            format!("set in {}", self.token_env)
        } else if context.token_in_store {
            format!(
                "{} not set; using the token in the credential store",
                self.token_env
            )
        } else {
            format!(
                "not set ({} is empty and the credential store has none)",
                self.token_env
            )
        };
        out.push_str(&format!("token         : {token}\n"));
        match (
            std::env::var("PKGSCOUT_MY_LOGIN")
                .ok()
                .filter(|v| !v.trim().is_empty()),
            &self.my_login,
        ) {
            (Some(login), _) => {
                out.push_str(&format!("my login      : {login} (PKGSCOUT_MY_LOGIN)\n"))
            }
            (None, Some(login)) => out.push_str(&format!("my login      : {login}\n")),
            (None, None) => out.push_str("my login      : not set\n"),
        }
        out.push_str("\n# Values in effect (defaults filled in)\n");
        out.push_str(&toml::to_string_pretty(self).context("writing settings as TOML")?);
        Ok(out)
    }
}

fn resolve_token<F>(from_env: Option<String>, keyring_fallback: F) -> Option<String>
where
    F: FnOnce() -> Option<String>,
{
    if let Some(value) = from_env.filter(|value| !value.trim().is_empty()) {
        return Some(value);
    }
    keyring_fallback().filter(|value| !value.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_file_gives_defaults() {
        let config = Config::parse("").unwrap();
        assert_eq!(config.repo_root, PathBuf::from("../winget-pkgs"));
        assert_eq!(config.target_repo, "microsoft/winget-pkgs");
        assert!(config.plan.pr_check);
        assert_eq!(config.plan.search_delay_ms, 2500);
    }

    #[test]
    fn partial_file_overrides_only_given_keys() {
        let config = Config::parse(
            "token_env = \"MY_TOKEN\"\n[plan]\nrest_delay_ms = 100\n[apply]\npause_seconds = 30\n",
        )
        .unwrap();
        assert_eq!(config.token_env, "MY_TOKEN");
        assert_eq!(config.plan.rest_delay_ms, 100);
        assert_eq!(config.plan.search_delay_ms, 2500);
        assert_eq!(config.apply.pause_seconds, 30);
        assert_eq!(config.db, PathBuf::from("data/upstream_state.db"));
    }

    #[test]
    fn skip_list_matches_patterns() {
        let config = Config::parse(
            "[[skip]]\nid = \"BtbN.FFmpeg.*\"\nreason = \"hand-maintained\"\n\n[[skip]]\nid = \"Foo.Bar\"\nreason = \"publisher bot\"\n",
        )
        .unwrap();
        assert_eq!(
            config.skip_reason("btbn.ffmpeg.GPL.7.1"),
            Some("hand-maintained")
        );
        assert_eq!(config.skip_reason("Foo.Bar"), Some("publisher bot"));
        assert_eq!(config.skip_reason("Foo.BarBaz"), None);
        assert!(glob_matches("*.Beta", "Mozilla.Firefox.Beta"));
        assert!(glob_matches(
            "Microsoft.*.Preview",
            "Microsoft.Edge.Preview"
        ));
        assert!(!glob_matches("Microsoft.*.Preview", "Microsoft.Edge"));
    }

    #[test]
    fn unknown_key_is_an_error() {
        assert!(Config::parse("repo_rot = \"x\"").is_err());
    }

    #[test]
    fn token_prefers_env_and_falls_back_to_keyring() {
        assert_eq!(
            resolve_token(Some("ghp_env".into()), || Some("ghp_keyring".into())).as_deref(),
            Some("ghp_env")
        );
        assert_eq!(
            resolve_token(Some("   ".into()), || Some("ghp_keyring".into())).as_deref(),
            Some("ghp_keyring")
        );
        assert_eq!(
            resolve_token(None, || Some("ghp_keyring".into())).as_deref(),
            Some("ghp_keyring")
        );
        assert_eq!(resolve_token(None, || None), None);
    }

    #[test]
    fn show_lists_values_and_never_the_token() {
        let config = Config::parse("target_repo = \"me/winget\"\n[plan]\nparallel = 7\n").unwrap();
        let text = config
            .show(&ShowContext {
                file: Some(Path::new("pkgscout.toml")),
                repository_override: None,
                token_from_env: Some("ghp_secretvalue"),
                token_in_store: false,
            })
            .unwrap();
        assert!(text.contains("settings file : pkgscout.toml"));
        assert!(text.contains("target repo   : me/winget"));
        assert!(text.contains("set in GITHUB_TOKEN"));
        assert!(!text.contains("ghp_secretvalue"));
        assert!(text.contains("parallel = 7"));
        assert!(
            text.contains("rest_delay_ms = 750"),
            "defaults are filled in:\n{text}"
        );
    }

    #[test]
    fn show_without_file_or_token_says_so() {
        let text = Config::default()
            .show(&ShowContext {
                file: None,
                repository_override: Some("a/b"),
                token_from_env: None,
                token_in_store: false,
            })
            .unwrap();
        assert!(text.contains("none (pkgscout.toml not found"));
        assert!(text.contains("a/b (--repository or PKGSCOUT_REPOSITORY)"));
        assert!(text.contains("token         : not set"));
    }

    #[test]
    fn shown_settings_parse_back() {
        let text = toml::to_string_pretty(&Config::default()).unwrap();
        let again = Config::parse(&text).unwrap();
        assert_eq!(again.plan.parallel, Config::default().plan.parallel);
    }

    #[test]
    fn the_starter_file_is_valid_settings() {
        Config::parse(STARTER).expect("pkgscout.example.toml parses");
    }

    #[test]
    fn init_keeps_an_existing_file_unless_forced() {
        let dir = std::env::temp_dir().join(format!("pkgscout-init-{}", std::process::id()));
        let path = dir.join("pkgscout.toml");
        init_file(&path, false).unwrap();
        assert!(init_file(&path, false).is_err());
        std::fs::write(&path, "x").unwrap();
        init_file(&path, true).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), STARTER);
        std::fs::remove_dir_all(&dir).ok();
    }
}

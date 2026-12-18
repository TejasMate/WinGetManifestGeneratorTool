//! A one-line notice when a newer PkgScout release exists.
//!
//! Runs only in an interactive terminal (not under `CI=true`), at most once
//! a day, with a short timeout, and never changes the exit code. Set
//! `PKGSCOUT_NO_UPDATE_CHECK=1` to turn it off.

use std::io::IsTerminal;
use std::path::PathBuf;
use std::time::Duration;

const RELEASES_URL: &str = "https://api.github.com/repos/TejasMate/PkgScout/releases/latest";
const CHECK_EVERY_SECONDS: f64 = 24.0 * 3600.0;

/// Start the check in the background; call `finish` with the handle after
/// the command ends.
pub fn start() -> Option<std::thread::JoinHandle<Option<String>>> {
    if !enabled() {
        return None;
    }
    Some(std::thread::spawn(newer_release))
}

/// Print the notice if the check found a newer release.
pub fn finish(handle: Option<std::thread::JoinHandle<Option<String>>>) {
    if let Some(Some(latest)) = handle.and_then(|handle| handle.join().ok()) {
        eprintln!(
            "\nA newer PkgScout is available: {latest} (this is {}). See https://github.com/TejasMate/PkgScout/releases",
            env!("CARGO_PKG_VERSION")
        );
    }
}

fn enabled() -> bool {
    std::env::var_os("PKGSCOUT_NO_UPDATE_CHECK").is_none()
        && std::env::var("CI")
            .map(|value| value != "true")
            .unwrap_or(true)
        && std::io::stderr().is_terminal()
}

/// The notice's cache file in the user's own cache folder
/// (`%LOCALAPPDATA%\pkgscout`, `$XDG_CACHE_HOME/pkgscout` or
/// `~/.cache/pkgscout`), never in a shared temporary folder. `None` when
/// the user has no such folder.
fn cache_path() -> Option<PathBuf> {
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_CACHE_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|value| !value.is_empty())
                    .map(|home| PathBuf::from(home).join(".cache"))
            })
    }?;
    base.is_absolute()
        .then(|| base.join("pkgscout").join("update-check"))
}

/// The latest version when it is newer than this build, else `None`.
fn newer_release() -> Option<String> {
    let path = cache_path()?;
    let now = crate::now_epoch();
    let cached = std::fs::read_to_string(&path).ok().and_then(|text| {
        let (time, version) = text.split_once(' ')?;
        Some((time.parse::<f64>().ok()?, version.trim().to_string()))
    });
    let latest = match cached {
        Some((time, version)) if now - time < CHECK_EVERY_SECONDS => version,
        _ => {
            let version = fetch_latest().unwrap_or_default();
            let _ = crate::write_file_atomic(&path, format!("{now} {version}"));
            version
        }
    };
    is_newer(&latest, env!("CARGO_PKG_VERSION")).then_some(latest)
}

fn fetch_latest() -> Option<String> {
    let response = crate::http::get(RELEASES_URL)
        .set(
            "User-Agent",
            concat!("pkgscout/", env!("CARGO_PKG_VERSION")),
        )
        .set("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(3))
        .call()
        .ok()?;
    let value: serde_json::Value = response.into_json().ok()?;
    let tag = value.get("tag_name")?.as_str()?;
    Some(tag.trim_start_matches('v').to_string())
}

/// `latest` is a higher dotted number than `current`. Anything that is not
/// plain numbers (a pre-release, an empty string) is never "newer".
fn is_newer(latest: &str, current: &str) -> bool {
    fn parts(text: &str) -> Option<Vec<u64>> {
        text.split('.').map(|part| part.parse().ok()).collect()
    }
    match (parts(latest), parts(current)) {
        (Some(latest), Some(current)) => latest > current,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::is_newer;

    #[test]
    fn compares_dotted_numbers() {
        assert!(is_newer("0.2.0", "0.1.0"));
        assert!(is_newer("0.10.0", "0.9.0"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("0.1.0", "0.2.0"));
        assert!(!is_newer("", "0.1.0"));
        assert!(!is_newer("0.2.0-beta", "0.1.0"));
    }
}

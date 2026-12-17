//! Download-file check: each new installer must exist, be fully uploaded,
//! and have a size close to the file it replaces.
//!
//! Uses the asset `state`/`size` from the GitHub release (already fetched,
//! no extra quota) and a HEAD request per file (download hosts, no API
//! quota). Hosts that refuse HEAD get a one-byte ranged GET instead.

use std::time::Duration;

const USER_AGENT: &str = "winget-tool/0.1 (+file check)";
/// Smaller than this is an error page or a stub, not an installer.
const MIN_BYTES: u64 = 1024;

/// Size of the file at `url` in bytes, if the server tells. Errors when the
/// file is missing or the host cannot be reached.
pub fn remote_size(url: &str) -> Result<Option<u64>, String> {
    let head = ureq::head(url)
        .set("User-Agent", USER_AGENT)
        .timeout(Duration::from_secs(30))
        .call();
    match head {
        Ok(response) => {
            return Ok(response
                .header("Content-Length")
                .and_then(|value| value.parse::<u64>().ok()));
        }
        Err(ureq::Error::Status(code, _)) if code == 404 || code == 410 => {
            return Err(format!("file not found ({code}): {url}"));
        }
        // Some hosts refuse HEAD (403/405/501): ask for one byte instead.
        Err(ureq::Error::Status(_, _)) => {}
        Err(error) => return Err(format!("cannot reach {url}: {error}")),
    }
    match ureq::get(url)
        .set("User-Agent", USER_AGENT)
        .set("Range", "bytes=0-0")
        .timeout(Duration::from_secs(30))
        .call()
    {
        Ok(response) => {
            let total = response
                .header("Content-Range")
                .and_then(|value| value.rsplit('/').next())
                .and_then(|value| value.parse::<u64>().ok());
            Ok(total.or_else(|| {
                response
                    .header("Content-Length")
                    .and_then(|value| value.parse::<u64>().ok())
                    .filter(|length| *length > 1)
            }))
        }
        Err(ureq::Error::Status(code, _)) => Err(format!("file not available ({code}): {url}")),
        Err(error) => Err(format!("cannot reach {url}: {error}")),
    }
}

/// Judge sizes: the new file must be at least `MIN_BYTES`, and when the old
/// size is known, within `max_change` times of it in either direction.
pub fn judge_size(new: u64, old: Option<u64>, max_change: f64) -> Result<(), String> {
    if new < MIN_BYTES {
        return Err(format!("new file is only {new} bytes"));
    }
    if let Some(old) = old.filter(|old| *old >= MIN_BYTES) {
        let ratio = new as f64 / old as f64;
        if ratio > max_change || ratio < 1.0 / max_change {
            return Err(format!(
                "size changed too much: {:.1} MB -> {:.1} MB",
                old as f64 / 1_048_576.0,
                new as f64 / 1_048_576.0
            ));
        }
    }
    Ok(())
}

/// Check every new file against the release data and the file it replaces.
/// `pairs` holds (new URL, current URL); `asset_info` maps URL to the
/// release's (size, state).
pub fn check(
    pairs: &[(String, String)],
    asset_info: &std::collections::HashMap<String, (u64, String)>,
    max_change: f64,
) -> Result<(), String> {
    for (new_url, old_url) in pairs {
        let (api_size, api_state) = asset_info
            .get(new_url)
            .cloned()
            .unwrap_or((0, String::new()));
        if !api_state.is_empty() && api_state != "uploaded" {
            return Err(format!("asset still uploading (state {api_state}): {new_url}"));
        }
        let new_size = remote_size(new_url)?
            .or((api_size > 0).then_some(api_size))
            .ok_or_else(|| format!("size unknown: {new_url}"))?;
        // The old file may be gone already (or be a vanity URL); then only
        // the minimum size applies.
        let old_size = remote_size(old_url).ok().flatten();
        judge_size(new_size, old_size, max_change).map_err(|why| format!("{why}: {new_url}"))?;
    }
    Ok(())
}

/// Before submitting: each file still answers.
pub fn still_available(urls: &[String]) -> Result<(), String> {
    for url in urls {
        if let Some(size) = remote_size(url)? {
            if size < MIN_BYTES {
                return Err(format!("file is only {size} bytes: {url}"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_rules() {
        assert!(judge_size(10_000_000, Some(9_000_000), 4.0).is_ok());
        assert!(judge_size(10_000_000, None, 4.0).is_ok());
        assert!(judge_size(500, None, 4.0).is_err());
        assert!(judge_size(1_000_000, Some(9_000_000), 4.0).is_err());
        assert!(judge_size(50_000_000, Some(9_000_000), 4.0).is_err());
        // An old size that is itself tiny (error page) is ignored.
        assert!(judge_size(9_000_000, Some(300), 4.0).is_ok());
    }

    #[test]
    #[ignore]
    fn live_github_asset_size() {
        let size = remote_size(
            "https://github.com/cli/cli/releases/download/v2.40.0/gh_2.40.0_windows_amd64.msi",
        )
        .unwrap();
        assert!(size.unwrap_or(0) > 1_000_000, "{size:?}");
        assert!(remote_size("https://github.com/cli/cli/releases/download/v0.0.0/nope.msi").is_err());
    }
}

//! Download-file check: each new installer must exist, be fully uploaded,
//! and have a size close to the file it replaces.
//!
//! Uses the asset `state`/`size` from the GitHub release (already fetched,
//! no extra quota) and a HEAD request per file (download hosts, no API
//! quota). Hosts that refuse HEAD get a one-byte ranged GET instead.

use std::time::Duration;

const USER_AGENT: &str = "pkgscout/0.1 (+file check)";
/// Smaller than this is an error page or a stub, not an installer.
const MIN_BYTES: u64 = 1024;

/// Size of the file at `url` in bytes, if the server tells. Errors when the
/// file is missing or the host cannot be reached.
pub fn remote_size(url: &str) -> Result<Option<u64>, String> {
    let head = crate::http::head(url)
        .set("User-Agent", USER_AGENT)
        .timeout(Duration::from_secs(30))
        .call();
    match head {
        Ok(response) => {
            return Ok(response
                .header("Content-Length")
                .and_then(|value| value.parse::<u64>().ok()));
        }
        Err(crate::http::Error::Status(code, _)) if code == 404 || code == 410 => {
            return Err(format!("file not found ({code}): {url}"));
        }
        // Some hosts refuse HEAD (403/405/501): ask for one byte instead.
        Err(crate::http::Error::Status(_, _)) => {}
        Err(error) => return Err(format!("cannot reach {url}: {error}")),
    }
    match crate::http::get(url)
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
        Err(crate::http::Error::Status(code, _)) => {
            Err(format!("file not available ({code}): {url}"))
        }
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
            return Err(format!(
                "asset still uploading (state {api_state}): {new_url}"
            ));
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
        if let Some(size) = remote_size(url)?
            && size < MIN_BYTES
        {
            return Err(format!("file is only {size} bytes: {url}"));
        }
    }
    Ok(())
}

/// What the first bytes of an installer say it is: `msi`, `msix`, `zip`,
/// `inno`, `nullsoft`, `burn`, or `exe` when an `.exe` shows no known
/// marker. Only the first 2 MB are downloaded (a range request).
pub fn sniff_type(url: &str) -> Option<&'static str> {
    use std::io::Read;
    let response = crate::http::get(url)
        .set("User-Agent", USER_AGENT)
        .set("Range", "bytes=0-2097151")
        .timeout(Duration::from_secs(60))
        .call()
        .ok()?;
    let mut head = Vec::new();
    response
        .into_reader()
        .take(2 * 1024 * 1024)
        .read_to_end(&mut head)
        .ok()?;
    Some(classify(&head))
}

/// Classify an installer from its first bytes.
pub fn classify(head: &[u8]) -> &'static str {
    let contains = |needle: &[u8]| head.windows(needle.len()).any(|window| window == needle);
    if head.starts_with(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]) {
        "msi"
    } else if head.starts_with(b"PK\x03\x04") {
        if contains(b"AppxManifest.xml")
            || contains(b"AppxBlockMap.xml")
            || contains(b"AppxBundleManifest")
        {
            "msix"
        } else {
            "zip"
        }
    } else if head.starts_with(b"MZ") {
        if contains(b"Inno Setup") || contains(b"rDlPtS") {
            "inno"
        } else if contains(b"NullsoftInst") {
            "nullsoft"
        } else if contains(b".wixburn") {
            "burn"
        } else {
            "exe"
        }
    } else {
        "unknown"
    }
}

/// Map a manifest InstallerType to what [`classify`] can tell apart.
/// `None` for types the first bytes cannot confirm (exe, portable, ...).
pub fn comparable(installer_type: &str) -> Option<&'static str> {
    match installer_type {
        "msi" | "wix" => Some("msi"),
        "msix" | "appx" => Some("msix"),
        "zip" => Some("zip"),
        "inno" => Some("inno"),
        "nullsoft" => Some("nullsoft"),
        "burn" => Some("burn"),
        _ => None,
    }
}

/// The type change between the current installer and the new file, when
/// both are known and differ: (current, new).
pub fn type_change(current: Option<&str>, sniffed: &str) -> Option<(String, String)> {
    let current = comparable(current?)?;
    if ["exe", "unknown"].contains(&sniffed) || current == sniffed {
        return None;
    }
    Some((current.to_string(), sniffed.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_installer_heads() {
        let mut msi = vec![0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
        msi.extend_from_slice(&[0; 16]);
        assert_eq!(classify(&msi), "msi");
        assert_eq!(classify(b"PK\x03\x04....AppxManifest.xml"), "msix");
        assert_eq!(classify(b"PK\x03\x04....readme.txt"), "zip");
        assert_eq!(
            classify(b"MZ....This installation was built with Inno Setup."),
            "inno"
        );
        assert_eq!(classify(b"MZ........NullsoftInst...."), "nullsoft");
        assert_eq!(classify(b"MZ.....wixburn..."), "burn");
        assert_eq!(classify(b"MZ.....nothing"), "exe");
        // Known and different: a change. Unclear: never.
        assert_eq!(
            type_change(Some("inno"), "nullsoft"),
            Some(("inno".into(), "nullsoft".into()))
        );
        assert_eq!(type_change(Some("wix"), "msi"), None);
        assert_eq!(type_change(Some("inno"), "exe"), None);
        assert_eq!(type_change(Some("exe"), "inno"), None);
        assert_eq!(type_change(None, "msi"), None);
    }

    #[test]
    #[ignore]
    fn live_sniff_known_installers() {
        // Inno (Git for Windows), NSIS (Notepad++), MSI (GitHub CLI).
        assert_eq!(
            sniff_type(
                "https://github.com/git-for-windows/git/releases/download/v2.47.0.windows.1/Git-2.47.0-64-bit.exe"
            ),
            Some("inno")
        );
        assert_eq!(
            sniff_type(
                "https://github.com/notepad-plus-plus/notepad-plus-plus/releases/download/v8.7/npp.8.7.Installer.x64.exe"
            ),
            Some("nullsoft")
        );
        assert_eq!(
            sniff_type(
                "https://github.com/cli/cli/releases/download/v2.40.0/gh_2.40.0_windows_amd64.msi"
            ),
            Some("msi")
        );
    }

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
        assert!(
            remote_size("https://github.com/cli/cli/releases/download/v0.0.0/nope.msi").is_err()
        );
    }
}

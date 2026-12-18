//! Release files on hosts other than GitHub, for the plan stage.
//!
//! Each lookup returns a [`Release`] like the GitHub one, so the shared
//! candidate checks (asset matching, file check, PR search) work the same:
//!
//! - GitLab (gitlab.com and self-hosted `gitlab.<domain>`): the releases API,
//!   `assets.links` with their permanent `/-/releases/<tag>/downloads/` URLs.
//! - Gitea / Forgejo / Codeberg: `/api/v1/repos/{owner}/{repo}/releases/tags/{tag}`.
//! - SourceForge: the project's file RSS feed, keeping files whose path
//!   holds the new version, written in the URL style the manifest uses.
//!
//! All are public, read-only and need no token.

use crate::planner::Release;
use anyhow::{Result, anyhow};
use std::collections::HashMap;
use std::time::Duration;

const USER_AGENT: &str = "pkgscout/0.1 (+release lookup)";

fn get(url: &str, accept: &str) -> Result<String> {
    let mut last = anyhow!("no attempt");
    for attempt in 0..3u32 {
        match crate::http::get(url)
            .set("User-Agent", USER_AGENT)
            .set("Accept", accept)
            .timeout(Duration::from_secs(30))
            .call()
        {
            Ok(response) => return Ok(response.into_string()?),
            Err(crate::http::Error::Status(404, _)) => {
                return Err(anyhow!("not found (404): {url}"));
            }
            Err(crate::http::Error::Status(code, _)) if code == 429 || code >= 500 => {
                last = anyhow!("server error ({code}): {url}");
            }
            Err(crate::http::Error::Status(code, _)) => return Err(anyhow!("HTTP {code}: {url}")),
            Err(error) => last = anyhow!("cannot reach {url}: {error}"),
        }
        std::thread::sleep(Duration::from_secs(2 * u64::from(attempt + 1)));
    }
    Err(last)
}

/// Percent-encode one path or query component.
pub(crate) fn encode(value: &str) -> String {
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

/// Release files for one package on a non-GitHub source. `kind` and `url`
/// come from the index (`gitlab:<installer url>` etc.).
pub fn fetch(kind: &str, url: &str, tag: &str, version: &str) -> Result<Release> {
    match kind {
        "gitlab" => gitlab(url, tag),
        "forge" => forge(url, tag),
        "sourceforge" => sourceforge(url, tag, version),
        "rule" => crate::rules::release(url, tag),
        other => Err(anyhow!(
            "{other} source: release files cannot be looked up automatically"
        )),
    }
}

// ---------------------------------------------------------------- GitLab

/// (host, project path) from `https://host/path.git`.
fn gitlab_parts(url: &str) -> Option<(String, String)> {
    let repo = crate::extra_sources::gitlab_project(url)?;
    let rest = repo.strip_prefix("https://")?;
    let (host, path) = rest.split_once('/')?;
    Some((host.to_string(), path.trim_end_matches(".git").to_string()))
}

pub fn gitlab_release_from(value: &serde_json::Value) -> Release {
    let mut release = Release::default();
    if let Some(links) = value.pointer("/assets/links").and_then(|v| v.as_array()) {
        for link in links {
            // The permanent `/-/releases/<tag>/downloads/<file>` URL when the
            // link has a file path, else the link itself.
            let url = link
                .get("direct_asset_url")
                .and_then(|v| v.as_str())
                .or_else(|| link.get("url").and_then(|v| v.as_str()));
            if let Some(url) = url {
                release.assets.push(url.to_string());
            }
        }
    }
    // An upcoming release is announced but not out yet.
    release.draft = value
        .get("upcoming_release")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    release.published_at = value
        .get("released_at")
        .and_then(|v| v.as_str())
        .map(|text| text.chars().take(19).collect::<String>() + "Z");
    release.page_url = value
        .pointer("/_links/self")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    release
}

fn gitlab(url: &str, tag: &str) -> Result<Release> {
    let (host, path) =
        gitlab_parts(url).ok_or_else(|| anyhow!("not a GitLab project URL: {url}"))?;
    let api = format!(
        "https://{host}/api/v4/projects/{}/releases/{}",
        encode(&path),
        encode(tag)
    );
    let body = get(&api, "application/json")
        .map_err(|error| anyhow!("no GitLab release for {tag} ({error})"))?;
    let value: serde_json::Value = serde_json::from_str(&body)?;
    Ok(gitlab_release_from(&value))
}

// ------------------------------------------------- Gitea / Forgejo / Codeberg

pub fn forge_release_from(value: &serde_json::Value) -> Release {
    let mut release = Release {
        prerelease: value
            .get("prerelease")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        draft: value
            .get("draft")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        published_at: value
            .get("published_at")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        page_url: value
            .get("html_url")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        ..Release::default()
    };
    for asset in value
        .get("assets")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
    {
        if let Some(url) = asset.get("browser_download_url").and_then(|v| v.as_str()) {
            let size = asset.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
            release
                .asset_info
                .insert(url.to_string(), (size, "uploaded".to_string()));
            release.assets.push(url.to_string());
        }
    }
    release
}

fn forge(url: &str, tag: &str) -> Result<Release> {
    let (host, owner, repo) = crate::extra_sources::forge_repo(url)
        .ok_or_else(|| anyhow!("not a Gitea/Forgejo repo URL: {url}"))?;
    let api = format!(
        "https://{host}/api/v1/repos/{owner}/{repo}/releases/tags/{}",
        encode(tag)
    );
    let body = get(&api, "application/json")
        .map_err(|error| anyhow!("no release for {tag} on {host} ({error})"))?;
    let value: serde_json::Value = serde_json::from_str(&body)?;
    Ok(forge_release_from(&value))
}

// ------------------------------------------------------------ SourceForge

/// File paths (relative to the project's files root) and sizes from the
/// project RSS feed, for example `/artha/1.0.5/artha_1.0.5.0.exe`.
pub fn sourceforge_rss_files(xml: &str) -> Vec<(String, u64)> {
    let item = regex::Regex::new(r"(?s)<item>(.*?)</item>").expect("item regex");
    let title = regex::Regex::new(r"(?s)<title>(?:<!\[CDATA\[)?(.*?)(?:\]\]>)?</title>")
        .expect("title regex");
    let size = regex::Regex::new(r#"filesize="(\d+)""#).expect("size regex");
    let mut files = Vec::new();
    for captures in item.captures_iter(xml) {
        let block = &captures[1];
        let Some(path) = title.captures(block).map(|c| c[1].trim().to_string()) else {
            continue;
        };
        let bytes = size
            .captures(block)
            .and_then(|c| c[1].parse::<u64>().ok())
            .unwrap_or(0);
        files.push((path, bytes));
    }
    files
}

/// True when a path segment, or the file name, holds the version.
fn path_has_version(path: &str, version: &str) -> bool {
    let version = version.trim_start_matches(['v', 'V']);
    if version.is_empty() {
        return false;
    }
    path.split('/').any(|segment| {
        let segment = segment.to_ascii_lowercase();
        let version = version.to_ascii_lowercase();
        segment == version
            || segment.trim_start_matches('v') == version
            || segment
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '.'))
                .any(|piece| piece == version || piece.trim_start_matches('v') == version)
    })
}

/// A SourceForge download URL for `path`, in the same style as `current`.
pub fn sourceforge_url(project: &str, path: &str, current: &str) -> String {
    let encoded: String = path
        .trim_start_matches('/')
        .split('/')
        .map(|segment| segment.replace(' ', "%20"))
        .collect::<Vec<_>>()
        .join("/");
    let lower = current.to_ascii_lowercase();
    if lower.contains("downloads.sourceforge.net/project/") {
        format!("https://downloads.sourceforge.net/project/{project}/{encoded}")
    } else if lower.contains("prdownloads.sourceforge.net/") {
        format!("https://prdownloads.sourceforge.net/{project}/{encoded}")
    } else if lower.ends_with("/download") {
        format!("https://sourceforge.net/projects/{project}/files/{encoded}/download")
    } else {
        format!("https://sourceforge.net/projects/{project}/files/{encoded}")
    }
}

fn sourceforge(url: &str, tag: &str, version: &str) -> Result<Release> {
    let project = crate::extra_sources::sourceforge_project(url)
        .ok_or_else(|| anyhow!("not a SourceForge URL: {url}"))?;
    // The feed lists the most recent files (about 100) under a path: the
    // package's own product folder, so other products of the project
    // (GnuWin32's grep vs make) stay out.
    let folder = crate::extra_sources::sourceforge_folder(url);
    let path: String = folder
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(encode)
        .collect::<Vec<_>>()
        .join("/");
    let feed = format!("https://sourceforge.net/projects/{project}/rss?path=/{path}");
    let xml = get(&feed, "application/rss+xml, application/xml")?;
    let mut release = Release::default();
    let mut sizes: HashMap<String, (u64, String)> = HashMap::new();
    for (path, bytes) in sourceforge_rss_files(&xml) {
        if !(path_has_version(&path, tag) || path_has_version(&path, version)) {
            continue;
        }
        let asset = sourceforge_url(&project, &path, url);
        sizes.insert(asset.clone(), (bytes, String::new()));
        release.assets.push(asset);
    }
    if release.assets.is_empty() {
        return Err(anyhow!(
            "no SourceForge files found for {version} in the project feed"
        ));
    }
    release.asset_info = sizes;
    Ok(release)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gitlab_release_links() {
        let value: serde_json::Value = serde_json::from_str(
            r#"{"tag_name":"v1.140.0","released_at":"2026-12-01T10:00:00.000Z","upcoming_release":false,
                "_links":{"self":"https://gitlab.com/gitlab-org/cli/-/releases/v1.140.0"},
                "assets":{"links":[
                  {"name":"glab_1.140.0_Windows_x86_64_installer.exe","url":"https://gitlab.com/x/uploads/abc/glab.exe",
                   "direct_asset_url":"https://gitlab.com/gitlab-org/cli/-/releases/v1.140.0/downloads/glab_1.140.0_Windows_x86_64_installer.exe"}]}}"#,
        )
        .unwrap();
        let release = gitlab_release_from(&value);
        assert_eq!(
            release.assets,
            vec![
                "https://gitlab.com/gitlab-org/cli/-/releases/v1.140.0/downloads/glab_1.140.0_Windows_x86_64_installer.exe"
            ]
        );
        assert_eq!(
            release.page_url.as_deref(),
            Some("https://gitlab.com/gitlab-org/cli/-/releases/v1.140.0")
        );
        assert_eq!(
            release.published_at.as_deref(),
            Some("2026-12-01T10:00:00Z")
        );
        assert!(!release.draft);
    }

    #[test]
    fn forge_release_assets() {
        let value: serde_json::Value = serde_json::from_str(
            r#"{"tag_name":"v0.20.0","prerelease":false,"draft":false,"html_url":"https://codeberg.org/mergiraf/mergiraf/releases/tag/v0.20.0",
                "assets":[{"name":"m.zip","size":5000000,"browser_download_url":"https://codeberg.org/mergiraf/mergiraf/releases/download/v0.20.0/mergiraf_x86_64-pc-windows-gnu.zip"}]}"#,
        )
        .unwrap();
        let release = forge_release_from(&value);
        assert_eq!(release.assets.len(), 1);
        assert_eq!(release.asset_info.values().next().unwrap().0, 5_000_000);
        assert!(release.page_url.unwrap().ends_with("/releases/tag/v0.20.0"));
    }

    #[test]
    fn sourceforge_feed_and_url_style() {
        let xml = r#"<rss><channel>
          <item><title><![CDATA[/artha/1.0.5/artha_1.0.5.0.exe]]></title><media:content filesize="2048000"/></item>
          <item><title><![CDATA[/artha/1.0.3/artha_1.0.3.0.exe]]></title><media:content filesize="2000000"/></item>
        </channel></rss>"#;
        let files = sourceforge_rss_files(xml);
        assert_eq!(
            files[0],
            ("/artha/1.0.5/artha_1.0.5.0.exe".to_string(), 2_048_000)
        );
        assert!(path_has_version(&files[0].0, "1.0.5"));
        assert!(!path_has_version(&files[1].0, "1.0.5"));
        assert_eq!(
            sourceforge_url(
                "artha",
                &files[0].0,
                "https://sourceforge.net/projects/artha/files/artha/1.0.3/artha_1.0.3.0.exe/download"
            ),
            "https://sourceforge.net/projects/artha/files/artha/1.0.5/artha_1.0.5.0.exe/download"
        );
        assert_eq!(
            sourceforge_url(
                "xampp",
                "/XAMPP Windows/8.1.26/x.exe",
                "https://downloads.sourceforge.net/project/xampp/XAMPP%20Windows/8.1.25/x.exe"
            ),
            "https://downloads.sourceforge.net/project/xampp/XAMPP%20Windows/8.1.26/x.exe"
        );
    }
}

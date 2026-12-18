//! GitLab, Codeberg/Gitea/Forgejo, Bitbucket, and SourceForge fetchers.
//!
//! GitLab tags are read with `git ls-remote`, so no token or API quota is
//! needed. Codeberg, gitea.com, and other Gitea/Forgejo sites expose the
//! same `/api/v1/repos/{owner}/{repo}/releases/latest` endpoint as GitHub
//! has under `/repos/.../releases/latest`; tags are the fallback there.
//! Bitbucket has no releases, so its tag list comes from
//! `/2.0/repositories/{workspace}/{slug}/refs/tags`.
//! SourceForge reads the public JSON API for the latest-version file.
//! All return the best version by WinGet order, or `None`.

use crate::version::{compare_versions, max_version};
use std::collections::HashSet;
use std::time::Duration;

const USER_AGENT: &str = "pkgscout/0.1 (+extra-sources fetcher)";

fn git_tags(url: &str) -> Vec<String> {
    // Timeout and no prompts: a private repo must fail fast, not hang.
    let mut command = std::process::Command::new("git");
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        // Ask git itself to give up on a slow connection too.
        .args([
            "-c",
            "credential.interactive=false",
            "-c",
            "http.lowSpeedLimit=1",
            "-c",
            "http.lowSpeedTime=10",
            "ls-remote",
            "--tags",
            "--refs",
            url,
        ]);
    let output = crate::run_with_timeout(&mut command, Duration::from_secs(20));
    match output {
        Ok(output) if output.status.success() => {
            let text = String::from_utf8_lossy(&output.stdout);
            text.lines()
                .filter_map(|line| line.split('\t').nth(1))
                .filter_map(|reference| reference.strip_prefix("refs/tags/"))
                .map(|tag| tag.replace("%2B", "+").trim_end_matches("^{}").to_string())
                .filter(|tag| tag.chars().any(|c| c.is_ascii_digit()))
                .collect()
        }
        _ => Vec::new(),
    }
}

/// True for GitLab hosts: `gitlab.com` and self-hosted `gitlab.<domain>`
/// (`gitlab.gnome.org`, `gitlab.freedesktop.org`). `*.gitlab.io` serves
/// Pages sites, not projects, so it is excluded.
fn is_gitlab_host(host: &str) -> bool {
    host == "gitlab.com"
        || (host.starts_with("gitlab.") && host != "gitlab.io" && !host.ends_with(".gitlab.io"))
}

/// Extract a GitLab project from an installer URL, for example
/// `https://gitlab.com/owner/project/-/releases/...` or a self-hosted
/// `https://gitlab.gnome.org/GNOME/app/-/package_files/...`. With the `/-/`
/// marker the whole path before it is the project, so subgroups work.
pub fn gitlab_project(url: &str) -> Option<String> {
    let rest = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    let (host, path) = rest.split_once('/')?;
    let host = host.to_ascii_lowercase();
    if !is_gitlab_host(&host) {
        return None;
    }
    let path = path.split(['?', '#']).next().unwrap_or("");
    let project_path = match path.split_once("/-/") {
        Some((before, _)) => before.to_string(),
        None => {
            let parts: Vec<&str> = path.split('/').collect();
            if parts.len() < 2 {
                return None;
            }
            format!("{}/{}", parts[0], parts[1])
        }
    };
    let project_path = project_path.trim_matches('/');
    let project_path = project_path.strip_suffix(".git").unwrap_or(project_path);
    let parts: Vec<&str> = project_path.split('/').collect();
    if parts.len() < 2 || parts.iter().any(|part| part.is_empty()) {
        return None;
    }
    Some(format!("https://{host}/{project_path}.git"))
}

pub fn gitlab_latest(url: &str) -> Option<String> {
    let repo_url = gitlab_project(url)?;
    let tags = git_tags(&repo_url);
    max_version(tags.iter().map(String::as_str))
}

/// Hosts that run Gitea or Forgejo and share the `/api/v1` release API.
/// Codeberg runs Forgejo. `code.forgejo.org` is the Forgejo project's own
/// site. Self-hosted sites are recognised by a host name that contains
/// `gitea` or `forgejo` (for example `dl.gitea.com` download links only
/// count when the first two path parts look like a repo; see below).
const FORGE_HOSTS: [&str; 3] = ["codeberg.org", "gitea.com", "code.forgejo.org"];

/// Reserved first path segments on Gitea/Forgejo sites. Attachment and
/// download URLs start with these and are not repos.
const FORGE_RESERVED: [&str; 8] = [
    "attachments",
    "api",
    "assets",
    "avatar",
    "explore",
    "issues",
    "org",
    "user",
];

/// A Codeberg/Gitea/Forgejo repo as (host, owner, repo), from any URL on
/// that host. Returns `None` for download-host URLs such as
/// `dl.gitea.com/gitea/...` when the host is not a known forge host and
/// does not look like a forge host, and for non-repo paths such as
/// `codeberg.org/attachments/<id>`.
pub fn forge_repo(url: &str) -> Option<(String, String, String)> {
    let lower = url.to_ascii_lowercase();
    let after_scheme = lower.split("://").nth(1)?;
    let mut parts = after_scheme.split('/');
    let host = parts.next()?.trim_end_matches(['?', '#', ':']);
    let host = host.split(':').next().unwrap_or(host);
    let is_forge_host = FORGE_HOSTS.contains(&host)
        || host.contains("forgejo")
        || host == "forgejo.org"
        || (host.contains("gitea") && !host.starts_with("dl."));
    if !is_forge_host {
        return None;
    }
    // Use the original-case URL for owner/repo, but lower-case both:
    // Gitea/Forgejo paths are case-insensitive, like GitHub.
    let original_after = url.split("://").nth(1)?;
    let segments: Vec<&str> = original_after.split('/').collect();
    if segments.len() < 3 {
        return None;
    }
    let owner = segments[1].split(['?', '#']).next().unwrap_or("").trim();
    let repo_raw = segments[2].split(['?', '#']).next().unwrap_or("").trim();
    let repo = repo_raw.strip_suffix(".git").unwrap_or(repo_raw);
    if owner.is_empty() || repo.is_empty() {
        return None;
    }
    let owner_lower = owner.to_ascii_lowercase();
    if FORGE_RESERVED.contains(&owner_lower.as_str()) {
        return None;
    }
    // A repo segment must not be a file name from a download path.
    if repo.contains('.') && !repo.chars().any(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    Some((host.to_string(), owner_lower, repo.to_ascii_lowercase()))
}

/// Latest release tag from `/api/v1/repos/{owner}/{repo}/releases/latest`.
/// Two tries, like the GitHub tag fetch. A 404 means no release exists;
/// the caller then falls back to tags.
pub fn forge_latest_release(host: &str, owner: &str, repo: &str) -> Option<String> {
    let url = format!("https://{host}/api/v1/repos/{owner}/{repo}/releases/latest");
    for attempt in 0..2u32 {
        let request = crate::http::get(&url)
            .set("User-Agent", USER_AGENT)
            .set("Accept", "application/json")
            .timeout(Duration::from_secs(20));
        match request.call() {
            Ok(response) => {
                let body = response.into_string().ok()?;
                let value: serde_json::Value = serde_json::from_str(&body).ok()?;
                let tag = value.get("tag_name")?.as_str()?.trim();
                if !tag.is_empty() {
                    return Some(tag.to_string());
                }
                return None;
            }
            Err(crate::http::Error::Status(404, _)) => return None,
            Err(_) => {
                if attempt == 0 {
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
        }
    }
    None
}

/// Tag fallback for a forge repo: `git ls-remote` on the repo URL.
/// Works on any Git host, so it covers self-hosted sites too.
pub fn forge_latest(url: &str) -> Option<String> {
    let (host, owner, repo) = forge_repo(url)?;
    if let Some(tag) = forge_latest_release(&host, &owner, &repo) {
        return Some(tag);
    }
    let repo_url = format!("https://{host}/{owner}/{repo}.git");
    let tags = git_tags(&repo_url);
    max_version(tags.iter().map(String::as_str))
}

/// A Bitbucket Cloud repo as (workspace, slug), from any URL on
/// `bitbucket.org`. Download URLs look like
/// `https://bitbucket.org/<workspace>/<slug>/downloads/<file>`.
/// `www.bitbucket.org` is accepted too. Both parts are lower-cased;
/// Bitbucket paths are case-insensitive.
pub fn bitbucket_repo(url: &str) -> Option<(String, String)> {
    let lower = url.to_ascii_lowercase();
    let after_scheme = lower.split("://").nth(1)?;
    let mut parts = after_scheme.split('/');
    let host = parts.next()?;
    let host = host.split(':').next().unwrap_or(host);
    if host != "bitbucket.org" && host != "www.bitbucket.org" {
        return None;
    }
    let original_after = url.split("://").nth(1)?;
    let segments: Vec<&str> = original_after.split('/').collect();
    if segments.len() < 3 {
        return None;
    }
    let workspace = segments[1].split(['?', '#']).next().unwrap_or("").trim();
    let slug_raw = segments[2].split(['?', '#']).next().unwrap_or("").trim();
    let slug = slug_raw.strip_suffix(".git").unwrap_or(slug_raw);
    if workspace.is_empty() || slug.is_empty() {
        return None;
    }
    Some((workspace.to_ascii_lowercase(), slug.to_ascii_lowercase()))
}

/// All tag names from one Bitbucket tags page JSON body.
/// Shape: `{"values": [{"name": "v1.2.3", ...}, ...], "next": "..."}`.
/// Split out so tests need no network.
pub fn bitbucket_tags_from_json(body: &str) -> Vec<String> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return Vec::new();
    };
    let Some(values) = value.get("values").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    values
        .iter()
        .filter_map(|entry| entry.get("name").and_then(|n| n.as_str()))
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty() && name.chars().any(|c| c.is_ascii_digit()))
        .collect()
}

/// Next page URL from a Bitbucket tags page, if any.
fn bitbucket_next_page(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    value
        .get("next")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Best tag from the Bitbucket refs/tags API. Bitbucket has no releases,
/// so tags are the only version signal. Pages are followed via `next`
/// (at most 5 pages, 50 tags each) so a long tag list cannot hide the
/// newest version. Two tries per page, like the other fetchers.
/// A 404 returns `None`; the caller then falls back to `git ls-remote`.
pub fn bitbucket_latest_from_api(workspace: &str, slug: &str) -> Option<String> {
    let mut url = format!(
        "https://api.bitbucket.org/2.0/repositories/{workspace}/{slug}/refs/tags?pagelen=50"
    );
    let mut all_tags: Vec<String> = Vec::new();
    for _page in 0..5 {
        let mut body: Option<String> = None;
        for attempt in 0..2u32 {
            let request = crate::http::get(&url)
                .set("User-Agent", USER_AGENT)
                .set("Accept", "application/json")
                .timeout(Duration::from_secs(20));
            match request.call() {
                Ok(response) => {
                    body = response.into_string().ok();
                    break;
                }
                Err(crate::http::Error::Status(404, _)) => return None,
                Err(_) => {
                    if attempt == 0 {
                        std::thread::sleep(Duration::from_millis(500));
                    }
                }
            }
        }
        let body = body?;
        let next = bitbucket_next_page(&body);
        all_tags.extend(bitbucket_tags_from_json(&body));
        match next {
            Some(next_url) => url = next_url,
            None => break,
        }
    }
    max_version(all_tags.iter().map(String::as_str))
}

/// Latest Bitbucket version: refs/tags API first, `git ls-remote` tags
/// as fallback (for private or moved repos the API cannot read).
pub fn bitbucket_latest(url: &str) -> Option<String> {
    let (workspace, slug) = bitbucket_repo(url)?;
    if let Some(tag) = bitbucket_latest_from_api(&workspace, &slug) {
        return Some(tag);
    }
    let repo_url = format!("https://bitbucket.org/{workspace}/{slug}.git");
    let tags = git_tags(&repo_url);
    max_version(tags.iter().map(String::as_str))
}

/// A SourceHut repo as a clone URL, from any URL on `git.sr.ht`.
/// SourceHut paths look like `https://git.sr.ht/~owner/repo/...` (the
/// tilde is canonical) but bare `/owner/repo` is accepted too. Returns the
/// canonical clone URL `https://git.sr.ht/~owner/repo`, or `None` when the
/// URL is not on git.sr.ht or has no repo segment.
pub fn sourcehut_project(url: &str) -> Option<String> {
    let lower = url.to_ascii_lowercase();
    let marker = "git.sr.ht/";
    let start = lower.find(marker)? + marker.len();
    let rest = &url[start..];
    let mut segments = rest.split('/');
    let owner_raw = segments
        .next()?
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim();
    if owner_raw.is_empty() {
        return None;
    }
    let owner = owner_raw.trim_start_matches('~');
    if owner.is_empty() {
        return None;
    }
    let repo_raw = segments
        .next()?
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim();
    let repo = repo_raw.strip_suffix(".git").unwrap_or(repo_raw);
    if repo.is_empty() {
        return None;
    }
    Some(format!("https://git.sr.ht/~{}/{}", owner, repo))
}

/// Latest SourceHut version: SourceHut has no release API, so git tags are
/// the only version signal. Reuses the shared `git ls-remote` helper.
pub fn sourcehut_latest(url: &str) -> Option<String> {
    let repo_url = sourcehut_project(url)?;
    let tags = git_tags(&repo_url);
    max_version(tags.iter().map(String::as_str))
}

/// Keep only segments that look like a version: start with a digit and have
/// a dot or are a full number. Folder names like AkelPad-4 are not versions.
pub fn sourceforge_best(files: &[String]) -> Option<String> {
    let mut candidates: HashSet<String> = HashSet::new();
    for file in files {
        for part in file.split('/') {
            let part = part.trim_matches(|c: char| {
                !c.is_ascii_alphanumeric() && c != '.' && c != '-' && c != '_'
            });
            let looks_version = part
                .chars()
                .next()
                .map(|c| c.is_ascii_digit())
                .unwrap_or(false)
                && (part.contains('.') || part.chars().all(|c| c.is_ascii_digit()));
            if looks_version {
                candidates.insert(part.to_string());
            }
        }
    }
    candidates.retain(|value| !value.is_empty());
    let mut list: Vec<String> = candidates.into_iter().collect();
    list.sort_by(|a, b| compare_versions(a, b).then_with(|| a.cmp(b)));
    list.into_iter().last()
}

pub fn sourceforge_project(url: &str) -> Option<String> {
    let lower = url.to_ascii_lowercase();
    for marker in [
        "sourceforge.net/projects/",
        "downloads.sourceforge.net/project/",
        "downloads.sourceforge.net/",
    ] {
        if let Some(start) = lower.find(marker) {
            let rest = &url[start + marker.len()..];
            let mut project = rest.split('/').next().unwrap_or("");
            if project.eq_ignore_ascii_case("project") {
                let after = rest.split('/').nth(1).unwrap_or("");
                project = after;
            }
            if !project.is_empty() {
                let project = project.split(['?', '#']).next().unwrap_or("");
                if !project.is_empty() {
                    return Some(project.to_string());
                }
            }
        }
    }
    if let Some(dot) = lower.find(".sourceforge.net") {
        let host_start = lower[..dot].rfind('/').map(|index| index + 1).unwrap_or(0);
        let project = &url[host_start..dot];
        if !project.is_empty() {
            return Some(project.to_string());
        }
    }
    None
}

/// Decode `%20`-style escapes in a URL path segment.
pub fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let Ok(value) = u8::from_str_radix(&text[index + 1..index + 3], 16)
        {
            out.push(value);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The product folder of a SourceForge installer URL: the folders above
/// the version folder. `.../files/grep/2.5.4/grep-2.5.4-setup.exe/download`
/// gives `grep`; `.../files/XAMPP%20Windows/8.1.25/x.exe` gives
/// `XAMPP Windows`. Empty when the file sits outside any version folder.
pub fn sourceforge_folder(url: &str) -> String {
    let lower = url.to_ascii_lowercase();
    let path = if let Some(at) = lower.find("/files/") {
        &url[at + "/files/".len()..]
    } else if let Some(at) = lower.find("downloads.sourceforge.net/project/") {
        // downloads.sourceforge.net/project/<project>/<folders...>
        let rest = &url[at + "downloads.sourceforge.net/project/".len()..];
        rest.split_once('/').map(|(_, rest)| rest).unwrap_or("")
    } else {
        return String::new();
    };
    let path = path.split(['?', '#']).next().unwrap_or("");
    let mut segments: Vec<String> = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(percent_decode)
        .collect();
    if segments
        .last()
        .map(|s| s.eq_ignore_ascii_case("download"))
        .unwrap_or(false)
    {
        segments.pop();
    }
    segments.pop(); // the file name
    // The deepest folder that looks like a version is the version folder.
    let version_at = segments
        .iter()
        .rposition(|segment| segment.starts_with(|c: char| c.is_ascii_digit()));
    match version_at {
        Some(at) => segments[..at].join("/"),
        None => String::new(),
    }
}

/// Version folder names directly under `folder` in a SourceForge file
/// listing page. Names with spaces or other words are not versions.
pub fn sourceforge_versions_in(html: &str, project: &str, folder: &str) -> Vec<String> {
    static FILES: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = FILES.get_or_init(|| {
        regex::Regex::new(r#"/projects/([^/\"' ]+)/files/([^\"' ]+)"#).expect("files regex")
    });
    let wanted: Vec<String> = folder
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(|segment| segment.to_ascii_lowercase())
        .collect();
    let mut versions = Vec::new();
    for captures in re.captures_iter(html) {
        if !captures[1].eq_ignore_ascii_case(project) {
            continue;
        }
        let segments: Vec<String> = captures[2]
            .split('/')
            .filter(|segment| !segment.is_empty())
            .map(percent_decode)
            .collect();
        if segments.len() <= wanted.len()
            || segments[..wanted.len()]
                .iter()
                .zip(&wanted)
                .any(|(segment, want)| segment.to_ascii_lowercase() != *want)
        {
            continue;
        }
        let name = segments[wanted.len()].trim();
        if !name.contains(' ') {
            versions.push(name.to_string());
        }
    }
    versions
}

pub fn sourceforge_latest(url: &str) -> Option<String> {
    let project = sourceforge_project(url)?;
    // Look inside the package's own folder: one project can hold several
    // products (GnuWin32 has grep, make, zip ... each in its own folder).
    let folder = sourceforge_folder(url);
    let encoded: String = folder
        .split('/')
        .map(|segment| segment.replace(' ', "%20"))
        .collect::<Vec<_>>()
        .join("/");
    let page = if encoded.is_empty() {
        format!("https://sourceforge.net/projects/{project}/files/")
    } else {
        format!("https://sourceforge.net/projects/{project}/files/{encoded}/")
    };
    let request = crate::http::get(&page)
        .set("User-Agent", USER_AGENT)
        .timeout(Duration::from_secs(20));
    let response = request.call().ok()?;
    let body = response.into_string().ok()?;
    sourceforge_best(&sourceforge_versions_in(&body, &project, &folder))
}

/// True when a path segment of the folder holds a version such as `1.2` or `v20.3.2`.
/// The host is left out, as it can hold digits and dots.
fn folder_has_version(folder: &str) -> bool {
    let path = folder.split_once("://").map_or(folder, |(_, rest)| rest);
    let path = path.split_once('/').map_or("", |(_, rest)| rest);
    path.split('/').any(|segment| {
        let bytes = segment.as_bytes();
        bytes
            .windows(3)
            .any(|w| w[0].is_ascii_digit() && w[1] == b'.' && w[2].is_ascii_digit())
    })
}

/// URLs of the version files that sit next to an installer, in the order
/// `latest.yml`, `latest.json`. Electron-builder writes these in the same
/// release folder as the installer.
///
/// A folder named after a version (`/download/v20.3.2/`) holds the files of that
/// release, so its version file describes the same release and can never be newer:
/// no URLs are returned for it.
pub fn version_file_urls(installer_url: &str) -> Vec<String> {
    let base = installer_url
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_end_matches('/');
    let Some(slash) = base.rfind('/') else {
        return Vec::new();
    };
    if !base[..slash].contains("://") || slash + 1 >= base.len() {
        return Vec::new();
    }
    let folder = &base[..=slash];
    if folder_has_version(folder) {
        return Vec::new();
    }
    vec![
        format!("{folder}latest.yml"),
        format!("{folder}latest.json"),
    ]
}

/// Read a version from a `latest.yml` or `latest.json` body.
///
/// The body must look like an update feed, not just contain a version: YAML
/// needs a `files:` or `path:` line next to `version:`, JSON needs `files`,
/// `path` or `platforms` next to `version`. Any other page or file that
/// happens to mention a version is ignored.
/// Split out so tests need no network.
pub fn parse_version_file(body: &str) -> Option<String> {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(body) {
        let feed = ["files", "path", "platforms"]
            .iter()
            .any(|key| value.get(key).is_some());
        let version = value.get("version").and_then(|v| v.as_str()).map(str::trim);
        return match (feed, version) {
            (true, Some(version)) if !version.is_empty() => Some(version.to_string()),
            _ => None,
        };
    }
    let has_feed_key = body
        .lines()
        .any(|line| line.starts_with("files:") || line.starts_with("path:"));
    if !has_feed_key {
        return None;
    }
    for line in body.lines() {
        if let Some(rest) = line.strip_prefix("version:") {
            let value = rest
                .trim()
                .trim_matches('"')
                .trim_matches('\'')
                .split('#')
                .next()
                .unwrap_or("")
                .trim();
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn fetch_version_file(url: &str) -> Option<String> {
    for attempt in 0..2u32 {
        let request = crate::http::get(url)
            .set("User-Agent", USER_AGENT)
            .timeout(Duration::from_secs(10));
        match request.call() {
            Ok(response) => {
                let body = response.into_string().ok()?;
                return parse_version_file(&body);
            }
            // No such file: do not try again.
            Err(crate::http::Error::Status(404, _)) => return None,
            Err(_) => {
                if attempt == 0 {
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
        }
    }
    None
}

/// Version from `latest.yml`, else `latest.json`, next to the installer URL.
pub fn latest_yml(installer_url: &str) -> Option<String> {
    for target in version_file_urls(installer_url) {
        if let Some(version) = fetch_version_file(&target) {
            return Some(version);
        }
    }
    None
}

pub fn source_for(text: &str) -> String {
    let installers = crate::vanity::parse_installers(text);
    for (url, _sha) in &installers {
        if gitlab_project(url).is_some() {
            return format!("gitlab:{url}");
        }
        if forge_repo(url).is_some() {
            return format!("forge:{url}");
        }
        if bitbucket_repo(url).is_some() {
            return format!("bitbucket:{url}");
        }
        if sourceforge_project(url).is_some() {
            return format!("sourceforge:{url}");
        }
        if sourcehut_project(url).is_some() {
            return format!("sourcehut:{url}");
        }
    }
    // Fallback for any other host: Electron-builder apps publish
    // `latest.yml` next to the newest installer. The file name is generic,
    // so this one rule covers many hosts.
    if let Some((url, _sha)) = installers.first() {
        return format!("latestyml:{url}");
    }
    String::new()
}

/// Latest version for one extra source value (`gitlab:<url>` etc.).
/// A version that is not newer than `current` gives `None`.
#[cfg(test)]
pub fn latest_for(source: &str, current: &str) -> Option<String> {
    found_for(source).filter(|version| crate::version::is_newer(version, current))
}

/// Whatever version the source reports, newer or not. `None` means the
/// source had nothing (no version file, no tags, host unreachable).
pub fn found_for(source: &str) -> Option<String> {
    let (kind, url) = source.split_once(':')?;
    match kind {
        "gitlab" => gitlab_latest(url),
        "forge" => forge_latest(url),
        "bitbucket" => bitbucket_latest(url),
        "sourceforge" => sourceforge_latest(url),
        "sourcehut" => sourcehut_latest(url),
        "latestyml" => latest_yml(url),
        "rule" => crate::rules::latest(url),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gitlab_project_from_url() {
        assert_eq!(
            gitlab_project("https://gitlab.com/owner/project/-/releases").as_deref(),
            Some("https://gitlab.com/owner/project.git")
        );
        assert_eq!(gitlab_project("https://example.com/a/b"), None);
        assert_eq!(
            gitlab_project("https://gitlab.gnome.org/GNOME/gimp/-/package_files/1/download")
                .as_deref(),
            Some("https://gitlab.gnome.org/GNOME/gimp.git")
        );
        assert_eq!(
            gitlab_project("https://gitlab.com/group/sub/project/-/releases/v1/downloads/a.exe")
                .as_deref(),
            Some("https://gitlab.com/group/sub/project.git")
        );
        assert_eq!(
            gitlab_project("https://graphviz.gitlab.io/download/a.exe"),
            None
        );
        assert_eq!(
            gitlab_project("https://gitlab-runner-downloads.s3.amazonaws.com/a/b.exe"),
            None
        );
    }

    #[test]
    fn sourceforge_project_from_url() {
        assert_eq!(
            sourceforge_project("https://sourceforge.net/projects/example/files/1.2.3/file.exe")
                .as_deref(),
            Some("example")
        );
        // downloads host uses /<project>/ after the host in some links.
        assert_eq!(
            sourceforge_project("https://downloads.sourceforge.net/example/file.exe").as_deref(),
            Some("example")
        );
    }

    #[test]
    fn forge_repo_from_urls() {
        assert_eq!(
            forge_repo("https://codeberg.org/GramEditor/gram/releases/download/3.7.0/Gram.exe"),
            Some(("codeberg.org".into(), "grameditor".into(), "gram".into()))
        );
        assert_eq!(
            forge_repo("https://gitea.com/gitea/runner/releases/download/v6.2.0/x.exe"),
            Some(("gitea.com".into(), "gitea".into(), "runner".into()))
        );
        assert_eq!(
            forge_repo("https://code.forgejo.org/forgejo/forgejo/src/branch/main"),
            Some((
                "code.forgejo.org".into(),
                "forgejo".into(),
                "forgejo".into()
            ))
        );
        // Attachment links are not repos.
        assert_eq!(
            forge_repo("https://codeberg.org/attachments/6ae9428e-5c1b-4e18-b4f4-017f40f6f1ce"),
            None
        );
        assert_eq!(forge_repo("https://example.com/a/b"), None);
        // Download hosts are not repo hosts.
        assert_eq!(forge_repo("https://dl.gitea.com/tea/0.16.0/tea.exe"), None);
    }

    #[test]
    fn forge_source_roundtrip() {
        let text = "InstallerUrl: https://codeberg.org/tenacityteam/tenacity/releases/download/v1.3.5/tenacity.exe\n  InstallerSha256: ABC\n";
        let source = source_for(text);
        assert!(
            source.starts_with("forge:https://codeberg.org/tenacityteam/tenacity/"),
            "{source}"
        );
        assert_eq!(
            forge_repo(
                "https://codeberg.org/tenacityteam/tenacity/releases/download/v1.3.5/tenacity.exe"
            ),
            Some((
                "codeberg.org".into(),
                "tenacityteam".into(),
                "tenacity".into()
            ))
        );
    }

    #[test]
    fn bitbucket_repo_from_urls() {
        assert_eq!(
            bitbucket_repo("https://bitbucket.org/AshleyStone/defaultaudio/downloads/x.msi"),
            Some(("ashleystone".into(), "defaultaudio".into()))
        );
        assert_eq!(
            bitbucket_repo("https://bitbucket.org/vinay.sajip/pylauncher/downloads/x.msi"),
            Some(("vinay.sajip".into(), "pylauncher".into()))
        );
        assert_eq!(
            bitbucket_repo(
                "https://www.bitbucket.org/gaubert/gmvault-official-download/downloads/x.exe"
            ),
            Some(("gaubert".into(), "gmvault-official-download".into()))
        );
        assert_eq!(bitbucket_repo("https://example.com/a/b"), None);
        assert_eq!(bitbucket_repo("https://bitbucket.org/onlyone"), None);
    }

    #[test]
    fn bitbucket_tags_parse_and_best() {
        let body = r#"{"values":[{"name":"v1.7.4.1"},{"name":"v1.8.0.1"},{"name":"nightly"}],"next":"https://api.bitbucket.org/2.0/repositories/w/x/refs/tags?page=2"}"#;
        let tags = bitbucket_tags_from_json(body);
        assert_eq!(tags, vec!["v1.7.4.1".to_string(), "v1.8.0.1".to_string()]);
        assert_eq!(
            max_version(tags.iter().map(String::as_str)).as_deref(),
            Some("v1.8.0.1")
        );
        assert!(bitbucket_next_page(body).is_some());
        assert!(bitbucket_tags_from_json("{ not json").is_empty());
        assert!(bitbucket_tags_from_json(r#"{"values":[]}"#).is_empty());
    }

    #[test]
    fn bitbucket_source_roundtrip() {
        let text = "InstallerUrl: https://bitbucket.org/michalhavranek/wphfxwin/downloads/wphfxwin.exe\n  InstallerSha256: ABC\n";
        let source = source_for(text);
        assert!(
            source.starts_with("bitbucket:https://bitbucket.org/michalhavranek/wphfxwin/"),
            "{source}"
        );
    }

    #[test]
    fn version_file_urls_share_installer_folder() {
        let urls =
            version_file_urls("https://download.example.org/app/win/App-Setup.exe?download=1");
        assert_eq!(
            urls,
            vec![
                "https://download.example.org/app/win/latest.yml".to_string(),
                "https://download.example.org/app/win/latest.json".to_string(),
            ]
        );
        assert!(version_file_urls("not-a-url").is_empty());
    }

    #[test]
    fn versioned_folders_are_not_probed() {
        // The file in a release folder describes that same release.
        assert!(
            version_file_urls(
                "https://github.com/microsoft/winget-cli/releases/download/v1.12.350/a.exe"
            )
            .is_empty()
        );
        assert!(version_file_urls("https://cdn.example.org/app/2.5/App-Setup.exe").is_empty());
        // Digits and dots in the host do not count.
        assert!(!version_file_urls("https://cdn1.2x.example.org/app/App-Setup.exe").is_empty());
    }

    #[test]
    fn parse_version_file_reads_yaml_and_json() {
        let yaml = "version: 1.144.0\nfiles:\n  - url: app.exe\n";
        assert_eq!(parse_version_file(yaml).as_deref(), Some("1.144.0"));
        let json = r#"{"version":"1.55.0","files":[]}"#;
        assert_eq!(parse_version_file(json).as_deref(), Some("1.55.0"));
        assert_eq!(parse_version_file("files: []"), None);
    }

    #[test]
    fn parse_version_file_ignores_what_is_not_an_update_feed() {
        // A version with no feed keys: some other file or a page.
        assert_eq!(
            parse_version_file("version: 3.1.4\nname: other-tool\n"),
            None
        );
        assert_eq!(
            parse_version_file(r#"{"version":"2.0.0","name":"x"}"#),
            None
        );
        assert_eq!(
            parse_version_file("<html><body>version: 9.9</body></html>"),
            None
        );
        // Updater formats with their own keys.
        assert_eq!(
            parse_version_file(r#"{"version":"1.0.1","platforms":{}}"#).as_deref(),
            Some("1.0.1")
        );
        assert_eq!(
            parse_version_file("version: 1.2.3\npath: App.exe\n").as_deref(),
            Some("1.2.3")
        );
    }

    #[test]
    fn sourceforge_best_uses_winget_order() {
        let files = vec!["1.9.9/file.exe".to_string(), "1.10.0/file.exe".to_string()];
        assert_eq!(sourceforge_best(&files).as_deref(), Some("1.10.0"));
    }

    #[test]
    fn sourcehut_project_from_urls() {
        assert_eq!(
            sourcehut_project("https://git.sr.ht/~sircmpwn/aerc/refs/v0.5.0").as_deref(),
            Some("https://git.sr.ht/~sircmpwn/aerc")
        );
        assert_eq!(
            sourcehut_project("https://git.sr.ht/sircmpwn/aerc").as_deref(),
            Some("https://git.sr.ht/~sircmpwn/aerc")
        );
        assert_eq!(sourcehut_project("https://example.com/a/b"), None);
        assert_eq!(sourcehut_project("https://git.sr.ht/onlyone"), None);
    }

    #[test]
    fn sourcehut_source_roundtrip() {
        let text = "InstallerUrl: https://git.sr.ht/~sircmpwn/aerc/refs/v0.5.0/aerc.tar.gz\n  InstallerSha256: ABC\n";
        let source = source_for(text);
        assert!(
            source.starts_with("sourcehut:https://git.sr.ht/~sircmpwn/aerc/"),
            "{source}"
        );
    }

    #[test]
    fn sourceforge_product_folder_and_versions() {
        assert_eq!(
            sourceforge_folder(
                "https://sourceforge.net/projects/gnuwin32/files/grep/2.5.4/grep-2.5.4-setup.exe/download"
            ),
            "grep"
        );
        assert_eq!(
            sourceforge_folder(
                "https://downloads.sourceforge.net/project/xampp/XAMPP%20Windows/8.2.12/x.exe"
            ),
            "XAMPP Windows"
        );
        assert_eq!(
            sourceforge_folder("http://downloads.sourceforge.net/gnuwin32/m4-1.4.13-setup.exe"),
            ""
        );
        let html = r#"<a href="/projects/gnuwin32/files/grep/2.5.4/">2.5.4</a>
            <a href="/projects/gnuwin32/files/grep/2.5.1/">2.5.1</a>
            <a href="/projects/gnuwin32/files/make/4.2.1/">make</a>
            <a href="/projects/gnuwin32/files/grep/4.%20Developer%20tools/">x</a>"#;
        let versions = sourceforge_versions_in(html, "gnuwin32", "grep");
        assert_eq!(versions, vec!["2.5.4", "2.5.1"]);
        assert_eq!(sourceforge_best(&versions).as_deref(), Some("2.5.4"));
        assert_eq!(percent_decode("XAMPP%20Windows"), "XAMPP Windows");
    }

    #[test]
    fn sourceforge_best_rejects_named_folders() {
        // Folder names with digits ("AkelPad%204") are not versions.
        let files = vec![
            "AkelPad%204/4.9.9/setup.exe".to_string(),
            "dvdstyler/3.2.1/file.dmg".to_string(),
        ];
        assert_eq!(sourceforge_best(&files).as_deref(), Some("4.9.9"));
        let only_named = vec!["AkelPad%204".to_string(), "OldFiles".to_string()];
        assert_eq!(sourceforge_best(&only_named), None);
    }

    // Live network tests: ignored by default; run with `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn live_sourcehut_latest_returns_a_version() {
        let url = "https://git.sr.ht/~sircmpwn/aerc/refs/v0.5.0/aerc.tar.gz";
        let found = sourcehut_latest(url);
        assert!(found.is_some(), "sourcehut tags must yield a version");
        // Equal version is not newer.
        let version = found.unwrap();
        assert!(latest_for(&format!("sourcehut:{url}"), &version).is_none());
    }
}

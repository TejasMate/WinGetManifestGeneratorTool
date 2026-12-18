//! Match new release assets to the installers of the current manifest.
//!
//! Port of the Python tool's URL-pattern idea (`extract_url_patterns`,
//! `extract_arch_ext_pairs`, Filter 8), made stricter: each installer URL in
//! the newest WinGet manifest must map to exactly one asset of the new
//! release, or the package is skipped. Manifest generation then receives one URL per
//! current installer, in the same order, instead of every `.exe`/`.msi` the
//! release happens to carry.
//!
//! A file name becomes a *template*: lower case, versions removed, numbers
//! removed, architecture words normalised. `PowerToysSetup-0.102.3-x64.exe`
//! and `PowerToysSetup-0.103.0-x64.exe` share the template
//! `powertoyssetup x64 .exe`.

use std::collections::HashSet;

/// Extensions the manifest engine accepts. `.zip` is allowed only when the current
/// installer is a zip too (matching needs equal extensions).
const EXTENSIONS: [&str; 7] = [
    ".msixbundle",
    ".appxbundle",
    ".msix",
    ".appx",
    ".msi",
    ".exe",
    ".zip",
];

/// One installer entry of the current manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurrentInstaller {
    pub url: String,
    pub architecture: Option<String>,
    /// `portable`, or a zip whose nested installer is portable.
    pub portable: bool,
    /// The manifest's InstallerType (root default applied), lower case.
    pub installer_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Template {
    pub tokens: Vec<String>,
    pub extension: String,
}

impl Template {
    pub fn architecture(&self) -> Option<&str> {
        self.tokens
            .iter()
            .map(String::as_str)
            .find(|token| ["x64", "x86", "arm64", "arm", "neutral"].contains(token))
    }
}

#[derive(Debug, Clone, Default)]
pub struct MatchResult {
    /// One asset URL per distinct current installer URL, in manifest order.
    pub urls: Vec<String>,
    /// Current installer URLs with no unique match.
    pub unmatched: Vec<String>,
    /// Distinct current installer URLs.
    pub needed: usize,
    /// For each entry of `urls`, the current installer URL it replaces.
    pub replaces: Vec<String>,
}

impl MatchResult {
    pub fn complete(&self) -> bool {
        self.needed > 0 && self.unmatched.is_empty() && self.urls.len() == self.needed
    }
}

fn clean_value(raw: &str) -> String {
    raw.trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim()
        .to_string()
}

fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

/// Installer entries of the current manifest: YAML first, the line reader
/// below for files that are not valid YAML.
pub fn parse_current(text: &str) -> Vec<CurrentInstaller> {
    match crate::manifest::parse(text) {
        Ok(installers) => installers
            .into_iter()
            .map(|installer| CurrentInstaller {
                portable: installer.is_portable(),
                installer_type: installer.installer_type.clone(),
                url: installer.url,
                architecture: installer.architecture,
            })
            .collect(),
        Err(_) => parse_current_lines(text),
    }
}

/// Read (InstallerUrl, Architecture) for each item of `Installers:`. Keys may
/// come in any order inside an item; items are found by indentation.
pub fn parse_current_lines(text: &str) -> Vec<CurrentInstaller> {
    let mut items: Vec<CurrentInstaller> = Vec::new();
    let mut in_installers = false;
    let mut item_indent: Option<usize> = None;
    let mut url: Option<String> = None;
    let mut architecture: Option<String> = None;

    let mut flush = |url: &mut Option<String>, architecture: &mut Option<String>| {
        if let Some(found) = url.take() {
            items.push(CurrentInstaller {
                url: found,
                architecture: architecture.take(),
                portable: false,
                installer_type: None,
            });
        }
        *architecture = None;
    };

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = indent_of(line);
        if indent == 0 && !trimmed.starts_with('-') {
            if in_installers {
                flush(&mut url, &mut architecture);
            }
            in_installers = trimmed.starts_with("Installers:");
            item_indent = None;
            continue;
        }
        if !in_installers {
            continue;
        }
        if trimmed.starts_with("- ") {
            let indent_here = indent;
            match item_indent {
                None => item_indent = Some(indent_here),
                Some(level) if level == indent_here => flush(&mut url, &mut architecture),
                _ => {}
            }
        }
        let body = trimmed.strip_prefix("- ").unwrap_or(trimmed);
        if let Some(value) = body.strip_prefix("InstallerUrl:") {
            if url.is_none() {
                let value = clean_value(value);
                if !value.is_empty() {
                    url = Some(value);
                }
            }
        } else if let Some(value) = body.strip_prefix("Architecture:")
            && architecture.is_none()
        {
            architecture = Some(clean_value(value).to_ascii_lowercase());
        }
    }
    if in_installers {
        flush(&mut url, &mut architecture);
    }
    items
}

fn file_name(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let path = path.trim_end_matches('/');
    // SourceForge links end in `/<file>/download`.
    let path =
        if path.to_ascii_lowercase().ends_with("/download") && path.contains("sourceforge.net") {
            &path[..path.len() - "/download".len()]
        } else {
            path
        };
    let name = path.rsplit('/').next().unwrap_or(path);
    name.replace("%20", " ")
        .replace("%2B", "+")
        .replace("%2b", "+")
        .to_ascii_lowercase()
}

pub fn extension_of(url: &str) -> Option<&'static str> {
    let name = file_name(url);
    EXTENSIONS
        .iter()
        .copied()
        .find(|extension| name.ends_with(extension))
}

fn normalise_architecture(token: &str) -> Option<&'static str> {
    match token {
        // A bare `64`/`32` (`Xray-windows-64.zip`) is an architecture here:
        // versions were removed from the name before tokens are read.
        "x64" | "amd64" | "win64" | "64bit" | "x8664" | "w64" | "64" => Some("x64"),
        // `win32` is left alone: names like `app-win32-x64.zip` use it for
        // "Windows", not for 32-bit.
        "x86" | "i386" | "i686" | "32bit" | "ia32" | "x32" | "32" => Some("x86"),
        "arm64" | "aarch64" | "winarm64" => Some("arm64"),
        "arm" | "armv7" => Some("arm"),
        _ => None,
    }
}

/// Template of an installer URL. `versions` are removed from the name
/// first so a version such as `2.1` does not leave stray tokens behind.
pub fn template(url: &str, versions: &[&str]) -> Option<Template> {
    let extension = extension_of(url)?;
    let name = file_name(url);
    let mut stem = name[..name.len() - extension.len()].to_string();
    for version in versions {
        let version = version.trim().to_ascii_lowercase();
        let version = version.trim_start_matches('v');
        if version.len() >= 2 {
            stem = stem.replace(version, " ");
        }
    }
    let stem = stem
        .replace("x86_64", "x64")
        .replace("x86-64", "x64")
        .replace("64-bit", "64bit")
        .replace("32-bit", "32bit");
    let mut tokens = Vec::new();
    for raw in stem.split(|c: char| !c.is_ascii_alphanumeric()) {
        if raw.is_empty() {
            continue;
        }
        if let Some(architecture) = normalise_architecture(raw) {
            tokens.push(architecture.to_string());
            continue;
        }
        // Version fragments: `1`, `v2`, `3b`, `20240101`.
        let without_v = raw.strip_prefix('v').unwrap_or(raw);
        // A lone `v` is what is left of `v1.2.3` once the version is removed.
        if without_v.is_empty() || without_v.starts_with(|c: char| c.is_ascii_digit()) {
            continue;
        }
        tokens.push(raw.to_string());
    }
    Some(Template {
        tokens,
        extension: extension.to_string(),
    })
}

fn manifest_architecture(value: &Option<String>) -> Option<&'static str> {
    match value.as_deref()? {
        "x64" => Some("x64"),
        "x86" => Some("x86"),
        "arm64" => Some("arm64"),
        "arm" => Some("arm"),
        "neutral" => Some("neutral"),
        _ => None,
    }
}

/// Match one current installer to the assets; `used` holds assets already
/// taken by earlier installers.
fn match_one(
    current: &CurrentInstaller,
    assets: &[(String, Template)],
    versions: &[&str],
    used: &HashSet<usize>,
    exact_only: bool,
) -> Option<usize> {
    let wanted = template(&current.url, versions)?;
    let free = |index: &usize| !used.contains(index);

    // 1. Same template.
    let same: Vec<usize> = assets
        .iter()
        .enumerate()
        .filter(|(index, (_, asset))| free(index) && *asset == wanted)
        .map(|(index, _)| index)
        .collect();
    if same.len() == 1 {
        return Some(same[0]);
    }
    if same.len() > 1 || exact_only {
        return None;
    }

    // 2. Same extension and architecture, and only one such asset. The
    // architecture comes from the name, else from the manifest entry.
    let architecture = wanted
        .architecture()
        .or_else(|| manifest_architecture(&current.architecture));
    let same_kind: Vec<usize> = assets
        .iter()
        .enumerate()
        .filter(|(index, (_, asset))| {
            free(index)
                && asset.extension == wanted.extension
                && match (asset.architecture(), architecture) {
                    (Some(left), Some(right)) => left == right,
                    // Neither name says: an architecture-free installer.
                    (None, _) => wanted.architecture().is_none(),
                    (Some(_), None) => false,
                }
        })
        .map(|(index, _)| index)
        .collect();
    if same_kind.len() == 1 {
        return Some(same_kind[0]);
    }
    // 3. Several assets of that kind: the installer type decides between a
    // setup and a portable build (`App-x64.exe` against `App-portable-x64.exe`).
    if same_kind.len() > 1 {
        let by_type: Vec<usize> = same_kind
            .into_iter()
            .filter(|index| {
                let portable_name = assets[*index]
                    .1
                    .tokens
                    .iter()
                    .any(|token| token == "portable");
                portable_name == current.portable
            })
            .collect();
        if by_type.len() == 1 {
            return Some(by_type[0]);
        }
    }
    None
}

/// Match every distinct current installer URL to one asset.
pub fn match_assets(
    current: &[CurrentInstaller],
    assets: &[String],
    old_version: &str,
    new_version: &str,
) -> MatchResult {
    match_assets_with(current, assets, old_version, new_version, false)
}

/// Like [`match_assets`], but only identical file-name templates count.
/// For file lists that span a whole project (SourceForge), where another
/// product's installer can share the extension and architecture.
pub fn match_assets_exact(
    current: &[CurrentInstaller],
    assets: &[String],
    old_version: &str,
    new_version: &str,
) -> MatchResult {
    match_assets_with(current, assets, old_version, new_version, true)
}

/// Forms of a version that may appear in a URL: as is, without trailing
/// `.0` parts (`1.2.3.0` -> `1.2.3`), and with an `esr`-style suffix cut.
fn url_forms(version: &str) -> Vec<String> {
    let mut forms = vec![version.to_string()];
    let mut short = version.to_string();
    while let Some(stripped) = short.strip_suffix(".0") {
        if stripped.contains('.') {
            short = stripped.to_string();
            forms.push(short.clone());
        } else {
            break;
        }
    }
    forms.sort_by_key(|form| std::cmp::Reverse(form.len()));
    forms.dedup();
    forms
}

/// A URL with every form of `version` replaced by `{v}`, lower case.
fn url_shape(url: &str, version: &str) -> String {
    let mut shape = url.to_ascii_lowercase();
    for form in url_forms(&version.to_ascii_lowercase()) {
        // A bare `1` or `12` would hit unrelated digits.
        if form.contains('.') || form.len() >= 4 {
            shape = shape.replace(&form, "{v}");
        }
    }
    shape
}

/// Match by whole URL: a new URL belongs to a current installer when both
/// are the same address apart from the version. For sources whose URLs are
/// given exactly (source rules), where file names alone can be ambiguous
/// (`win32/.../Setup.msix` and `win64/.../Setup.msix`). Falls back to
/// [`match_assets`] when this does not match every installer.
pub fn match_by_url(
    current: &[CurrentInstaller],
    assets: &[String],
    old_version: &str,
    new_version: &str,
) -> MatchResult {
    let mut seen: HashSet<String> = HashSet::new();
    let mut result = MatchResult::default();
    for installer in current {
        if !seen.insert(installer.url.to_ascii_lowercase()) {
            continue;
        }
        result.needed += 1;
        let wanted = url_shape(&installer.url, old_version);
        let hits: Vec<&String> = assets
            .iter()
            .filter(|url| url_shape(url, new_version) == wanted)
            .collect();
        match hits.as_slice() {
            [only] => {
                result.urls.push((*only).clone());
                result.replaces.push(installer.url.clone());
            }
            _ => result.unmatched.push(installer.url.clone()),
        }
    }
    if result.complete() {
        result
    } else {
        match_assets(current, assets, old_version, new_version)
    }
}

fn match_assets_with(
    current: &[CurrentInstaller],
    assets: &[String],
    old_version: &str,
    new_version: &str,
    exact_only: bool,
) -> MatchResult {
    let versions = [old_version, new_version];
    let candidates: Vec<(String, Template)> = assets
        .iter()
        .filter_map(|url| template(url, &versions).map(|found| (url.clone(), found)))
        .collect();

    let mut seen: HashSet<String> = HashSet::new();
    let mut used: HashSet<usize> = HashSet::new();
    let mut result = MatchResult::default();
    for installer in current {
        if !seen.insert(installer.url.to_ascii_lowercase()) {
            continue;
        }
        result.needed += 1;
        match match_one(installer, &candidates, &versions, &used, exact_only) {
            Some(index) => {
                used.insert(index);
                result.urls.push(candidates[index].0.clone());
                result.replaces.push(installer.url.clone());
            }
            None => result.unmatched.push(installer.url.clone()),
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_url_match_tells_same_names_apart() {
        let current: Vec<CurrentInstaller> = ["win32", "win64", "win64-aarch64"]
            .iter()
            .map(|arch| CurrentInstaller {
                url: format!("https://m.net/firefox/releases/128.6.0esr/{arch}/multi/Firefox%20Setup%20128.6.0esr.msix"),
                architecture: None,
                portable: false,
                installer_type: Some("msix".into()),
            })
            .collect();
        let assets: Vec<String> = ["win64-aarch64", "win32", "win64"]
            .iter()
            .map(|arch| format!("https://m.net/firefox/releases/128.7.0esr/{arch}/multi/Firefox%20Setup%20128.7.0esr.msix"))
            .collect();
        let found = match_by_url(&current, &assets, "128.6.0", "128.7.0");
        assert!(found.complete(), "{found:?}");
        assert!(found.urls[0].contains("/win32/") && found.urls[2].contains("/win64-aarch64/"));
        // `{version}.0` packages: the URL carries the short form.
        let current = vec![CurrentInstaller {
            url: "https://w.com/setup.5.2.1.exe".into(),
            architecture: None,
            portable: false,
            installer_type: None,
        }];
        let found = match_by_url(
            &current,
            &["https://w.com/setup.5.3.exe".into()],
            "5.2.1.0",
            "5.3.0.0",
        );
        assert_eq!(found.urls, vec!["https://w.com/setup.5.3.exe".to_string()]);
    }

    fn installer(url: &str, architecture: Option<&str>) -> CurrentInstaller {
        CurrentInstaller {
            url: url.to_string(),
            architecture: architecture.map(str::to_string),
            portable: false,
            installer_type: None,
        }
    }

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn parses_items_in_any_key_order() {
        let text = "\
PackageIdentifier: Foo.Bar
InstallerType: nullsoft
Installers:
- InstallerUrl: https://e.com/a-x64.exe
  Architecture: x64
  InstallerSha256: AA
  AppsAndFeaturesEntries:
  - DisplayName: Foo
- Architecture: arm64
  InstallerSha256: BB
  InstallerUrl: https://e.com/a-arm64.exe
ManifestType: installer
";
        let with_type = |url: &str, arch: &str| CurrentInstaller {
            installer_type: Some("nullsoft".to_string()),
            ..installer(url, Some(arch))
        };
        assert_eq!(
            parse_current(text),
            vec![
                with_type("https://e.com/a-x64.exe", "x64"),
                with_type("https://e.com/a-arm64.exe", "arm64"),
            ]
        );
    }

    #[test]
    fn template_drops_version_and_normalises_architecture() {
        let found = template(
            "https://github.com/o/r/releases/download/v0.102.3/PowerToysSetup-0.102.3-x86_64.exe",
            &["0.102.3"],
        )
        .unwrap();
        assert_eq!(found.tokens, vec!["powertoyssetup", "x64"]);
        assert_eq!(found.extension, ".exe");
        assert_eq!(template("https://e.com/readme.txt", &[]), None);
    }

    #[test]
    fn matches_each_installer_to_one_asset() {
        let base = "https://github.com/o/r/releases/download";
        let current = vec![
            installer(&format!("{base}/v1.0.0/App-1.0.0-x64.msi"), Some("x64")),
            installer(&format!("{base}/v1.0.0/App-1.0.0-arm64.msi"), Some("arm64")),
            installer(
                &format!("{base}/v1.0.0/AppSetup-1.0.0-x64.exe"),
                Some("x64"),
            ),
        ];
        let assets = strings(&[
            &format!("{base}/v1.1.0/App-1.1.0-x64.msi"),
            &format!("{base}/v1.1.0/App-1.1.0-arm64.msi"),
            &format!("{base}/v1.1.0/AppSetup-1.1.0-x64.exe"),
            &format!("{base}/v1.1.0/AppSetup-1.1.0-x64.exe.blockmap"),
            &format!("{base}/v1.1.0/App-1.1.0-x64.dmg"),
            &format!("{base}/v1.1.0/AppPortable-1.1.0-x64.exe"),
        ]);
        let result = match_assets(&current, &assets, "1.0.0", "1.1.0");
        assert!(result.complete(), "{result:?}");
        assert_eq!(
            result.urls,
            strings(&[
                &format!("{base}/v1.1.0/App-1.1.0-x64.msi"),
                &format!("{base}/v1.1.0/App-1.1.0-arm64.msi"),
                &format!("{base}/v1.1.0/AppSetup-1.1.0-x64.exe"),
            ])
        );
    }

    #[test]
    fn missing_asset_leaves_installer_unmatched() {
        let current = vec![
            installer("https://e.com/1.0/tool-1.0-x64.exe", Some("x64")),
            installer("https://e.com/1.0/tool-1.0-x86.exe", Some("x86")),
        ];
        let assets = strings(&["https://e.com/1.1/tool-1.1-x64.exe"]);
        let result = match_assets(&current, &assets, "1.0", "1.1");
        assert!(!result.complete());
        assert_eq!(
            result.unmatched,
            strings(&["https://e.com/1.0/tool-1.0-x86.exe"])
        );
    }

    #[test]
    fn zip_only_matches_zip() {
        let current = vec![installer(
            "https://e.com/v2/tool-2.0-win64.zip",
            Some("x64"),
        )];
        let assets = strings(&[
            "https://e.com/v2.1/tool-2.1-win64.exe",
            "https://e.com/v2.1/tool-2.1-win64.zip",
        ]);
        let result = match_assets(&current, &assets, "2.0", "2.1");
        assert_eq!(
            result.urls,
            strings(&["https://e.com/v2.1/tool-2.1-win64.zip"])
        );
    }

    #[test]
    fn renamed_asset_falls_back_to_extension_and_architecture() {
        let current = vec![installer("https://e.com/old-name-1.0-x64.msi", Some("x64"))];
        let assets = strings(&[
            "https://e.com/NewName_1.1_x64.msi",
            "https://e.com/NewName_1.1_arm64.msi",
        ]);
        let result = match_assets(&current, &assets, "1.0", "1.1");
        assert_eq!(result.urls, strings(&["https://e.com/NewName_1.1_x64.msi"]));
    }

    #[test]
    fn win32_means_windows_not_x86() {
        let found = template("https://e.com/electron-v43.9.2-win32-x64.zip", &["43.9.2"]).unwrap();
        assert_eq!(found.tokens, vec!["electron", "win32", "x64"]);
        assert_eq!(found.architecture(), Some("x64"));
    }

    #[test]
    fn bare_bitness_is_an_architecture() {
        let current = vec![
            installer("https://e.com/v1/Xray-windows-32.zip", Some("x86")),
            installer("https://e.com/v1/Xray-windows-64.zip", Some("x64")),
        ];
        let assets = strings(&[
            "https://e.com/v2/Xray-windows-64.zip",
            "https://e.com/v2/Xray-windows-32.zip",
            "https://e.com/v2/Xray-linux-64.zip",
        ]);
        let result = match_assets(&current, &assets, "1", "2");
        assert_eq!(
            result.urls,
            strings(&[
                "https://e.com/v2/Xray-windows-32.zip",
                "https://e.com/v2/Xray-windows-64.zip"
            ])
        );
    }

    #[test]
    fn installer_type_picks_setup_or_portable() {
        let mut portable = installer("https://e.com/1.0/Tool-1.0-x64.exe", Some("x64"));
        portable.portable = true;
        let setup = installer("https://e.com/1.0/Tool-1.0-x64.exe", Some("x64"));
        let assets = strings(&[
            "https://e.com/1.1/ToolSetup-1.1-x64.exe",
            "https://e.com/1.1/Tool-portable-1.1-x64.exe",
        ]);
        // Neither name equals the old template, so type decides.
        assert_eq!(
            match_assets(&[portable], &assets, "1.0", "1.1").urls,
            strings(&["https://e.com/1.1/Tool-portable-1.1-x64.exe"])
        );
        assert_eq!(
            match_assets(&[setup], &assets, "1.0", "1.1").urls,
            strings(&["https://e.com/1.1/ToolSetup-1.1-x64.exe"])
        );
    }

    #[test]
    fn sourceforge_download_links_keep_their_file_name() {
        let current = vec![installer(
            "https://sourceforge.net/projects/artha/files/artha/1.0.3/artha_1.0.3.0.exe/download",
            Some("x86"),
        )];
        let assets = strings(&[
            "https://sourceforge.net/projects/artha/files/artha/1.0.5/artha_1.0.5.0.exe/download",
            "https://sourceforge.net/projects/artha/files/artha/1.0.5/artha-1.0.5.tar.bz2/download",
        ]);
        let result = match_assets(&current, &assets, "1.0.3.0", "1.0.5.0");
        assert_eq!(
            result.urls,
            strings(&[
                "https://sourceforge.net/projects/artha/files/artha/1.0.5/artha_1.0.5.0.exe/download"
            ])
        );
    }

    #[test]
    fn exact_mode_does_not_pair_other_products() {
        let current = vec![installer(
            "https://sf.net/gnuwin32/grep-2.5.4-setup.exe",
            None,
        )];
        let assets = strings(&["https://sf.net/gnuwin32/make-4.2.1-setup.exe"]);
        // Loose mode would pair them on extension alone; exact mode refuses.
        assert!(match_assets(&current, &assets, "2.5.4", "4.2.1").complete());
        assert!(!match_assets_exact(&current, &assets, "2.5.4", "4.2.1").complete());
    }

    #[test]
    fn shared_url_counts_once() {
        let current = vec![
            installer("https://e.com/1.0/app-1.0.exe", Some("x64")),
            installer("https://e.com/1.0/app-1.0.exe", Some("x64")),
        ];
        let assets = strings(&["https://e.com/1.1/app-1.1.exe"]);
        let result = match_assets(&current, &assets, "1.0", "1.1");
        assert!(result.complete());
        assert_eq!(result.needed, 1);
    }
}

/// Offline check on real history: for GitHub packages with two versions,
/// treat the older manifest as current and the newer manifest's URLs (plus
/// noise files) as release assets, and count exact reproductions.
/// Run: cargo test --release history_replay -- --ignored --nocapture
#[cfg(test)]
mod history {
    use super::*;
    use std::collections::HashMap;

    #[test]
    #[ignore]
    fn history_replay() {
        let root = std::path::Path::new("../winget-pkgs/manifests");
        let files = crate::filelist::list_files(root, "replay");
        let mut by_package: HashMap<String, Vec<(String, std::path::PathBuf)>> = HashMap::new();
        for (id, version, path) in files {
            by_package.entry(id).or_default().push((version, path));
        }
        let (mut total, mut exact, mut wrong, mut incomplete) = (0, 0, 0, 0);
        let mut samples = Vec::new();
        for (id, mut versions) in by_package {
            if versions.len() < 2 {
                continue;
            }
            versions.sort_by(|a, b| crate::version::compare_versions(&a.0, &b.0));
            let (new_version, new_path) = versions.pop().unwrap();
            let (old_version, old_path) = versions.pop().unwrap();
            let old = parse_current(&std::fs::read_to_string(&old_path).unwrap_or_default());
            let new = parse_current(&std::fs::read_to_string(&new_path).unwrap_or_default());
            let github = |list: &[CurrentInstaller]| {
                !list.is_empty()
                    && list.iter().all(|item| {
                        item.url.contains("github.com/") && item.url.contains("/releases/download/")
                    })
            };
            if !github(&old) || !github(&new) {
                continue;
            }
            let mut expected: Vec<String> = Vec::new();
            for item in &new {
                if !expected
                    .iter()
                    .any(|url| url.eq_ignore_ascii_case(&item.url))
                {
                    expected.push(item.url.clone());
                }
            }
            let distinct_old: HashSet<String> = old
                .iter()
                .map(|item| item.url.to_ascii_lowercase())
                .collect();
            if distinct_old.len() != expected.len() {
                continue; // installer set changed between versions
            }
            let mut assets = expected.clone();
            for url in &expected {
                assets.push(format!("{url}.blockmap"));
                assets.push(format!("{url}.sha256"));
            }
            assets.push(format!("{}-linux-x64.tar.gz", expected[0]));
            total += 1;
            let result = match_assets(&old, &assets, &old_version, &new_version);
            if !result.complete() {
                incomplete += 1;
                if samples.len() < 12 {
                    samples.push(format!(
                        "INCOMPLETE {id}: {:?} vs {:?}",
                        old.iter().map(|i| &i.url).collect::<Vec<_>>(),
                        expected
                    ));
                }
                continue;
            }
            let got: HashSet<String> = result.urls.iter().map(|u| u.to_ascii_lowercase()).collect();
            let want: HashSet<String> = expected.iter().map(|u| u.to_ascii_lowercase()).collect();
            if got == want {
                exact += 1;
            } else {
                wrong += 1;
                if samples.len() < 24 {
                    samples.push(format!(
                        "WRONG {id}: got {:?} want {:?}",
                        result.urls, expected
                    ));
                }
            }
        }
        println!(
            "replay: {total} packages, {exact} exact, {incomplete} skipped (no unique match), {wrong} WRONG"
        );
        for sample in samples {
            println!("  {sample}");
        }
    }
}

//! Per-package choice of an upstream tag, and the version komac receives.
//!
//! A repository's tag list mixes several kinds of tags: `v1.2.3`, prereleases
//! (`v2.0.0-beta.1`), nightlies (`nightly-20240101`), other components of a
//! monorepo (`sdk-v5.0`), and other major lines that WinGet keeps as separate
//! packages (`SapMachine.17` against tag `sapmachine-21.0.1`). The highest
//! tag by WinGet order is often not the right one. This module filters the
//! tags for one package, using its current WinGet version and identifier,
//! and turns the chosen tag into a clean version for `komac --version`.

use crate::version::compare_versions;
use std::cmp::Ordering;

/// Prefixes that carry no meaning: `v1.2`, `release-1.2`, `version 1.2`.
const GENERIC_PREFIXES: [&str; 6] = ["", "v", "r", "rel", "release", "version"];

/// Words that mark a prerelease or a build that is not a stable release.
const UNSTABLE_WORDS: [&str; 15] = [
    "alpha", "beta", "rc", "pre", "preview", "dev", "nightly", "canary", "snapshot", "insider",
    "unstable", "test", "experimental", "edge", "next",
];

/// A tag chosen for one package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pick {
    /// The tag exactly as upstream wrote it. Used to look up the release.
    pub tag: String,
    /// The version to give komac.
    pub version: String,
}

/// Split a tag into its non-numeric prefix and the rest, starting at the
/// first digit. `sdk-v5.0` gives (`sdk-v`, `5.0`).
fn split_prefix(tag: &str) -> (&str, &str) {
    match tag.find(|c: char| c.is_ascii_digit()) {
        Some(index) => (&tag[..index], &tag[index..]),
        None => (tag, ""),
    }
}

/// The meaningful part of a prefix: lower case, without separators and
/// without a trailing `v`. `SDK-v` gives `sdk`, `v` gives ``.
fn prefix_core(prefix: &str) -> String {
    let lower = prefix
        .to_ascii_lowercase()
        .trim_matches(|c: char| !c.is_ascii_alphanumeric())
        .to_string();
    let without_v = lower
        .strip_suffix('v')
        .map(|rest| rest.trim_end_matches(|c: char| !c.is_ascii_alphanumeric()))
        .unwrap_or(&lower);
    without_v.to_string()
}

fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_ascii_alphabetic())
        .filter(|word| !word.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

/// True when the text names a prerelease or unstable build.
pub fn is_unstable(text: &str) -> bool {
    words(text).iter().any(|word| {
        UNSTABLE_WORDS.contains(&word.as_str())
            // `rc1`, `beta2` and `b3` arrive as words `rc`, `beta`, `b`.
            || word == "a"
            || word == "b"
    })
}

/// True when a prefix is acceptable for this package: generic, or a word
/// that appears in the package identifier (`cli-v2.3` for `Foo.FooCli`).
fn prefix_allowed(core: &str, package_id: &str) -> bool {
    if GENERIC_PREFIXES.contains(&core) {
        return true;
    }
    if is_unstable(core) {
        return false;
    }
    let id = package_id.to_ascii_lowercase();
    let squashed: String = core.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    !squashed.is_empty() && id.contains(&squashed)
}

/// Leading integer of a version, as text without leading zeros.
fn major(version: &str) -> Option<String> {
    let digits: String = version.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    let trimmed = digits.trim_start_matches('0');
    Some(if trimmed.is_empty() { "0".to_string() } else { trimmed.to_string() })
}

/// True when the identifier pins a major line, for example
/// `SAP.SapMachine.17.JDK` or `Python.Python.3.12` with version `17.x`/`3.12.x`.
fn id_pins_major(package_id: &str, current_major: &str) -> bool {
    package_id
        .split('.')
        .any(|segment| segment == current_major)
}

/// Clean version text from a tag body: trim leftover separators.
fn clean_body(body: &str) -> String {
    body.trim_matches(|c: char| c == '-' || c == '_' || c == ' ')
        .to_string()
}

/// The version komac should receive for a tag, following the style of the
/// current WinGet version: a `v` is kept only when WinGet's version has one.
pub fn version_for_komac(tag: &str, current: &str) -> String {
    let (_prefix, body) = split_prefix(tag);
    if body.is_empty() {
        return tag.to_string();
    }
    let body = clean_body(body);
    let current_has_v = current
        .chars()
        .next()
        .map(|c| c == 'v' || c == 'V')
        .unwrap_or(false);
    if current_has_v {
        format!("v{body}")
    } else {
        body
    }
}

/// Why a tag was rejected; used in reports and tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reject {
    NoDigits,
    Prefix,
    Unstable,
    MajorLine,
    Shape,
    NotNewer,
}

/// Judge one tag for one package.
pub fn judge(tag: &str, package_id: &str, current: &str, pin_major: bool) -> Result<String, Reject> {
    let (prefix, body) = split_prefix(tag);
    if body.is_empty() {
        return Err(Reject::NoDigits);
    }
    if !prefix_allowed(&prefix_core(prefix), package_id) {
        return Err(Reject::Prefix);
    }
    if is_unstable(body) && !is_unstable(current) {
        return Err(Reject::Unstable);
    }
    let version = version_for_komac(tag, current);
    let (_current_prefix, current_body) = split_prefix(current);
    let tag_major = major(body);
    let current_major = major(current_body);
    if let (Some(tag_major), Some(current_major)) = (&tag_major, &current_major) {
        // A date or build number where WinGet has a short major (or the
        // reverse) is a different numbering scheme, not a newer release:
        // `nightly-20240101` against `3.2.1`.
        let gap = tag_major.len().abs_diff(current_major.len());
        if gap >= 3 {
            return Err(Reject::Shape);
        }
        if pin_major && tag_major != current_major {
            return Err(Reject::MajorLine);
        }
    }
    if compare_versions(&version, current) != Ordering::Greater {
        return Err(Reject::NotNewer);
    }
    Ok(version)
}

/// True when this package must stay on its current major line.
pub fn pins_major(package_id: &str, current: &str, siblings_differ: bool) -> bool {
    match major(split_prefix(current).1) {
        Some(current_major) => siblings_differ || id_pins_major(package_id, &current_major),
        None => false,
    }
}

/// Choose the newest acceptable tag for one package.
///
/// `siblings_differ` is true when other packages fed by the same repository
/// sit on a different major version; then each package stays on its own
/// major line, as it does when the identifier names the major.
pub fn pick(tags: &[String], package_id: &str, current: &str, siblings_differ: bool) -> Option<Pick> {
    let pin_major = pins_major(package_id, current, siblings_differ);
    let mut best: Option<Pick> = None;
    for tag in tags {
        let Ok(version) = judge(tag, package_id, current, pin_major) else {
            continue;
        };
        let better = match &best {
            Some(existing) => compare_versions(&version, &existing.version) == Ordering::Greater,
            None => true,
        };
        if better {
            best = Some(Pick {
                tag: tag.clone(),
                version,
            });
        }
    }
    best
}

/// Leading major of a WinGet version, for comparing sibling packages.
pub fn major_of(current: &str) -> Option<String> {
    major(split_prefix(current).1)
}

/// Separator and letter layout of a version: digits become `9`, letters
/// `a`. `25.0.5.256` gives `9.9.9.9`, `25.0.6+6` gives `9.9.9+9`.
fn style_of(version: &str) -> String {
    let mut out = String::new();
    for c in version.chars() {
        let class = if c.is_ascii_digit() {
            '9'
        } else if c.is_ascii_alphabetic() {
            'a'
        } else {
            c
        };
        if out.ends_with(class) && (class == '9' || class == 'a') {
            continue;
        }
        out.push(class);
    }
    out
}

/// Fit a new version to the style of the current WinGet version.
///
/// - Same layout: kept as is.
/// - WinGet pads with zero parts (`1.25.3131.0`) and upstream does not
///   (`1.26.3133`): padded to `1.26.3133.0`.
/// - Upstream has more dot parts (`2.1` to `2.1.1`): kept, that is normal.
/// - Anything else (`25.0.5.256` against `25.0.6+6`, `1.2.3` against
///   `1.2.4-hotfix`): an error, so the package goes to review instead of
///   being submitted in a style WinGet has never used for it.
pub fn fit_style(new: &str, current: &str) -> Result<String, String> {
    let new_style = style_of(new);
    let current_style = style_of(current);
    if new_style == current_style {
        return Ok(new.to_string());
    }
    let dotted = |style: &str| style.chars().all(|c| c == '9' || c == '.');
    if dotted(&new_style) && dotted(&current_style) {
        let new_parts = new.split('.').count();
        let current_parts: Vec<&str> = current.split('.').collect();
        if new_parts > current_parts.len() {
            return Ok(new.to_string());
        }
        // Pad only when WinGet's extra parts are all zero.
        if current_parts[new_parts..].iter().all(|part| part.trim_start_matches('0').is_empty()) {
            let mut padded = new.to_string();
            for _ in new_parts..current_parts.len() {
                padded.push_str(".0");
            }
            return Ok(padded);
        }
        return Err(format!(
            "version style differs: WinGet uses {} parts ({current}), upstream gives {new}",
            current_parts.len()
        ));
    }
    Err(format!(
        "version style differs: WinGet has {current} ({current_style}), upstream gives {new} ({new_style})"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(list: &[&str]) -> Vec<String> {
        list.iter().map(|tag| tag.to_string()).collect()
    }

    #[test]
    fn strips_v_for_komac() {
        assert_eq!(version_for_komac("v1.2.3", "1.2.2"), "1.2.3");
        assert_eq!(version_for_komac("V1.2.3", "1.2.2"), "1.2.3");
        assert_eq!(version_for_komac("release-2.1", "2.0"), "2.1");
        assert_eq!(version_for_komac("1.2.3", "1.2.2"), "1.2.3");
        // WinGet keeps a `v` for this package, so komac keeps it too.
        assert_eq!(version_for_komac("v1.2.3", "v1.2.2"), "v1.2.3");
    }

    #[test]
    fn rejects_prereleases_unless_current_is_one() {
        assert_eq!(judge("v2.0.0-beta.1", "A.B", "1.9.0", false), Err(Reject::Unstable));
        assert_eq!(judge("v2.0.0-rc1", "A.B", "1.9.0", false), Err(Reject::Unstable));
        assert_eq!(judge("2.0.0b3", "A.B", "1.9.0", false), Err(Reject::Unstable));
        assert_eq!(
            judge("v2.0.0-beta.2", "A.B", "2.0.0-beta.1", false),
            Ok("2.0.0-beta.2".to_string())
        );
    }

    #[test]
    fn rejects_other_components_and_nightlies() {
        assert_eq!(judge("sdk-v5.0", "Foo.App", "1.4.2", false), Err(Reject::Prefix));
        assert_eq!(judge("nightly-20240101", "Foo.App", "3.2.1", false), Err(Reject::Prefix));
        assert_eq!(judge("20240101", "Foo.App", "3.2.1", false), Err(Reject::Shape));
        // A component prefix that names the package is accepted.
        assert_eq!(judge("cli-v2.3", "Foo.FooCli", "2.2", false), Ok("2.3".to_string()));
    }

    #[test]
    fn keeps_major_line_when_pinned() {
        let list = tags(&["sapmachine-17.0.10", "sapmachine-21.0.2", "sapmachine-22.0.1"]);
        let picked = pick(&list, "SAP.SapMachine.17.JDK", "17.0.9", false).unwrap();
        assert_eq!(picked.version, "17.0.10");
        assert_eq!(picked.tag, "sapmachine-17.0.10");
        // Without a pin the newest line wins.
        let free = pick(&tags(&["v1.2", "v2.0"]), "Foo.App", "1.1", false).unwrap();
        assert_eq!(free.version, "2.0");
        // Siblings on other majors pin the line too.
        let sibling = pick(&tags(&["v1.2", "v2.0"]), "Foo.App", "1.1", true).unwrap();
        assert_eq!(sibling.version, "1.2");
    }

    #[test]
    fn picks_newest_acceptable_tag() {
        let list = tags(&[
            "v1.9.0",
            "v2.0.0-beta.1",
            "sdk-v5.0",
            "nightly-20240101",
            "v1.10.0",
            "v1.8.0",
        ]);
        let picked = pick(&list, "Foo.App", "1.9.0", false).unwrap();
        assert_eq!(picked.tag, "v1.10.0");
        assert_eq!(picked.version, "1.10.0");
        assert_eq!(pick(&tags(&["v1.8.0"]), "Foo.App", "1.9.0", false), None);
    }

    #[test]
    fn fits_version_style() {
        assert_eq!(fit_style("1.26.3133", "1.25.3131.0").unwrap(), "1.26.3133.0");
        assert_eq!(fit_style("0.103.3501", "0.102.3101").unwrap(), "0.103.3501");
        assert_eq!(fit_style("2.1.1", "2.1").unwrap(), "2.1.1");
        assert!(fit_style("25.0.6+6", "25.0.5.256").is_err());
        assert!(fit_style("1.3", "1.2.256").is_err());
        assert!(fit_style("1.2.4-hotfix", "1.2.3").is_err());
        assert_eq!(fit_style("v1.3.0", "v1.2.0").unwrap(), "v1.3.0");
        assert_eq!(fit_style("2.0.0-beta.2", "2.0.0-beta.1").unwrap(), "2.0.0-beta.2");
    }

    #[test]
    fn equal_after_cleaning_is_not_newer() {
        assert_eq!(judge("v1.0.0", "A.B", "1.0.0.0", false), Err(Reject::NotNewer));
    }
}

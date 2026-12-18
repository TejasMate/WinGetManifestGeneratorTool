//! Per-package choice of an upstream tag, and the clean WinGet version.
//!
//! A repository's tag list mixes several kinds of tags: `v1.2.3`, prereleases
//! (`v2.0.0-beta.1`), nightlies (`nightly-20240101`), other components of a
//! monorepo (`sdk-v5.0`), and other major lines that WinGet keeps as separate
//! packages (`SapMachine.17` against tag `sapmachine-21.0.1`). The highest
//! tag by WinGet order is often not the right one. This module filters the
//! tags for one package, using its current WinGet version and identifier,
//! and turns the chosen tag into a clean version for `pkgscout update --version`.

use crate::version::compare_versions;
use std::cmp::Ordering;

/// Prefixes that carry no meaning: `v1.2`, `release-1.2`, `version 1.2`.
const GENERIC_PREFIXES: [&str; 6] = ["", "v", "r", "rel", "release", "version"];

/// Words that mark a prerelease or a build that is not a stable release.
const UNSTABLE_WORDS: [&str; 16] = [
    "alpha",
    "beta",
    "rc",
    "pre",
    "preview",
    "dev",
    "nightly",
    "canary",
    "snapshot",
    "insider",
    "unstable",
    "test",
    "experimental",
    "edge",
    "next",
    "prerelease",
];

/// A tag chosen for one package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pick {
    /// The tag exactly as upstream wrote it. Used to look up the release.
    pub tag: String,
    /// Clean version string for manifest generation.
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
    Some(if trimmed.is_empty() {
        "0".to_string()
    } else {
        trimmed.to_string()
    })
}

/// Leading numbers of a version (`8.1.25-0` gives 8, 1, 25), without
/// leading zeros, stopping at the first part that is not a plain number.
fn leading_numbers(version: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in split_prefix(version).1.split('.') {
        let digits: String = part.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            break;
        }
        let trimmed = digits.trim_start_matches('0');
        out.push(if trimmed.is_empty() {
            "0".to_string()
        } else {
            trimmed.to_string()
        });
        if digits.len() != part.len() {
            break;
        }
    }
    out
}

/// How many leading version numbers this package keeps fixed.
///
/// The identifier names a line when it contains the version's leading
/// numbers as consecutive segments: `SAP.SapMachine.17.JDK` (17.x),
/// `Python.Python.3.12` (3.12.x), `ApacheFriends.Xampp.8.1` (8.1.x). Packages
/// that share a repository on different majors keep at least the major.
pub fn pinned_parts(package_id: &str, current: &str, siblings_differ: bool) -> usize {
    let numbers = leading_numbers(current);
    let segments: Vec<&str> = package_id.split('.').collect();
    let mut pinned = 0;
    for length in (1..=numbers.len()).rev() {
        let wanted = &numbers[..length];
        let found = segments.windows(length).any(|window| {
            window
                .iter()
                .zip(wanted)
                .all(|(segment, number)| segment == number)
        });
        if found {
            pinned = length;
            break;
        }
    }
    if siblings_differ && !numbers.is_empty() {
        pinned = pinned.max(1);
    }
    pinned
}

/// Clean version text from a tag body: trim leftover separators.
fn clean_body(body: &str) -> String {
    body.trim_matches(|c: char| c == '-' || c == '_' || c == ' ')
        .to_string()
}

/// Clean version for a tag, following the style of the
/// current WinGet version: a `v` is kept only when WinGet's version has one.
pub fn clean_version(tag: &str, current: &str) -> String {
    let (_prefix, body) = split_prefix(tag);
    if body.is_empty() {
        return tag.to_string();
    }
    with_style_prefix(&clean_body(body), current)
}

/// Add a `v` when WinGet's current version has one.
fn with_style_prefix(body: &str, current: &str) -> String {
    let body = body.to_string();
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

/// Words after a version that only describe the build, not a different
/// product: `v3.0.48-release`, `v1.0.2-windows`. Dropped from the version.
const NEUTRAL_SUFFIXES: [&str; 15] = [
    "stable",
    "release",
    "final",
    "ga",
    "windows",
    "win",
    "win64",
    "win32",
    "x64",
    "x86",
    "amd64",
    "msvc",
    "installer",
    "setup",
    "msi",
];

/// Revision or build counters written after the version (`-r1`, `-build3`,
/// `-m2`, `-p1`, `-u5`): part of the version, not a word.
fn is_revision(word: &str) -> bool {
    let letters: String = word
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect();
    let rest = &word[letters.len()..];
    !rest.is_empty()
        && rest.chars().all(|c| c.is_ascii_digit())
        && ["r", "rev", "build", "b", "m", "p", "patch", "u", "update"].contains(&letters.as_str())
}

/// A trailing word after the version: `3.9.5-Wikivoyage` gives
/// (`3.9.5`, `wikivoyage`). Only a separator followed by a word of two or
/// more letters and digits counts, so `1.2.3a` and `0.14.0b8` are left alone.
fn split_suffix(body: &str) -> (&str, Option<String>) {
    let Some(at) = body.rfind(['-', '_', '+', ' ']) else {
        return (body, None);
    };
    let (core, word) = (&body[..at], &body[at + 1..]);
    let is_word = word.len() >= 2
        && word.starts_with(|c: char| c.is_ascii_alphabetic())
        && word.chars().all(|c| c.is_ascii_alphanumeric());
    if is_word
        && core.ends_with(|c: char| c.is_ascii_digit())
        && !is_revision(&word.to_ascii_lowercase())
    {
        (core, Some(word.to_ascii_lowercase()))
    } else {
        (body, None)
    }
}

/// What a suffix word means for this package.
#[derive(Debug, PartialEq, Eq)]
enum Suffix {
    /// WinGet's own versions carry the same word: keep it.
    Keep,
    /// Describes the build, or names this package (`-cli` for `Foo.FooCli`): drop it.
    Drop,
    /// Names another component or variant (`-cli` for `Foo.App`).
    Other,
}

fn suffix_rule(word: &str, package_id: &str, current: &str) -> Suffix {
    let current_word = split_suffix(split_prefix(current).1).1;
    // Prerelease words (`-beta3`, `-prerelease1`) are part of the version;
    // whether a prerelease is acceptable was decided by the Unstable rule.
    // A word WinGet already uses is kept, counter included (`-stable2`
    // after `-stable1`).
    let stem = |text: &str| {
        text.trim_end_matches(|c: char| c.is_ascii_digit())
            .to_string()
    };
    let same_stem = current_word
        .as_deref()
        .map(|current| stem(current) == stem(word))
        .unwrap_or(false);
    if same_stem || is_unstable(word) {
        return Suffix::Keep;
    }
    let id: String = package_id
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    if NEUTRAL_SUFFIXES.contains(&word) || id.contains(word) {
        Suffix::Drop
    } else {
        Suffix::Other
    }
}

/// Why a tag was rejected; used in reports and tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reject {
    NoDigits,
    Prefix,
    /// A trailing word names another component (`v0.1-cli` for the app).
    Component,
    Unstable,
    MajorLine,
    Shape,
    NotNewer,
}

/// Judge one tag for one package.
///
/// `siblings_differ`: other packages fed by the same repository sit on a
/// different major, so this one keeps its major. Lines named in the
/// identifier are always kept (see [`pinned_parts`]).
pub fn judge(
    tag: &str,
    package_id: &str,
    current: &str,
    siblings_differ: bool,
) -> Result<String, Reject> {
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
    let version = match split_suffix(body) {
        (core, Some(word)) => match suffix_rule(&word, package_id, current) {
            Suffix::Keep => clean_version(tag, current),
            Suffix::Drop => with_style_prefix(&clean_body(core), current),
            Suffix::Other => return Err(Reject::Component),
        },
        (_, None) => clean_version(tag, current),
    };
    judge_version(body, version, package_id, current, siblings_differ)
}

/// The rules that do not depend on the tag's name: numbering scheme,
/// version line and "newer". `body` is the tag from its first digit.
fn judge_version(
    body: &str,
    version: String,
    package_id: &str,
    current: &str,
    siblings_differ: bool,
) -> Result<String, Reject> {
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
    }
    let pinned = pinned_parts(package_id, current, siblings_differ);
    if pinned > 0 {
        let tag_numbers = leading_numbers(&version);
        let current_numbers = leading_numbers(current);
        if tag_numbers.len() < pinned || tag_numbers[..pinned] != current_numbers[..pinned] {
            return Err(Reject::MajorLine);
        }
    }
    if compare_versions(&version, current) != Ordering::Greater {
        return Err(Reject::NotNewer);
    }
    Ok(version)
}

/// Result of picking with a learned pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub pick: Option<Pick>,
    /// Set when the package needs a look instead of an update.
    pub review: Option<String>,
}

/// Pick a tag using the package's learned tag pattern when it has a
/// confident one, else the rules alone ([`pick`]).
///
/// With a pattern, only tags that fit it are considered. The name rules
/// (prefix, suffix words) are replaced by the pattern, so a component tag
/// such as `agntcy-agentbridge-cli-v0.9.0` is accepted for the package
/// whose history uses it, and a sibling component's tag is not. The other
/// rules still apply: prereleases, version line, numbering, newer. When no
/// tag fits but the rules would pick one, the package goes to review.
pub fn pick_with_pattern(
    tags: &[String],
    package_id: &str,
    current: &str,
    siblings_differ: bool,
    pattern: Option<&crate::patterns::Pattern>,
) -> Decision {
    let by_rules = pick(tags, package_id, current, siblings_differ);
    let Some(pattern) = pattern.filter(|pattern| pattern.confident()) else {
        return Decision {
            pick: by_rules,
            review: None,
        };
    };
    let mut best: Option<Pick> = None;
    for tag in tags {
        let Some(value) = pattern.extract(tag) else {
            continue;
        };
        if is_unstable(&value) && !is_unstable(current) {
            continue;
        }
        let version = with_style_prefix(&clean_body(&value), current);
        let Ok(version) = judge_version(&value, version, package_id, current, siblings_differ)
        else {
            continue;
        };
        let newer = best
            .as_ref()
            .map(|existing| compare_versions(&version, &existing.version) == Ordering::Greater)
            .unwrap_or(true);
        if newer {
            best = Some(Pick {
                tag: tag.clone(),
                version,
            });
        }
    }
    match (best, by_rules) {
        (Some(found), _) => Decision {
            pick: Some(found),
            review: None,
        },
        (None, Some(other)) => Decision {
            review: Some(format!(
                "tag {} does not fit this package's tag history ({})",
                other.tag,
                pattern.describe()
            )),
            pick: Some(other),
        },
        (None, None) => Decision {
            pick: None,
            review: None,
        },
    }
}

/// Choose the newest acceptable tag for one package.
///
/// `siblings_differ` is true when other packages fed by the same repository
/// sit on a different major version; then each package stays on its own
/// major line, as it does when the identifier names the major.
pub fn pick(
    tags: &[String],
    package_id: &str,
    current: &str,
    siblings_differ: bool,
) -> Option<Pick> {
    // The newest tag overall, and the newest whose version fits WinGet's
    // style for this package. The fitting one wins: a newer tag in another
    // style would only go to review while a usable update exists.
    let mut best: Option<Pick> = None;
    let mut best_fitting: Option<Pick> = None;
    let newer = |candidate: &str, existing: &Option<Pick>| match existing {
        Some(existing) => compare_versions(candidate, &existing.version) == Ordering::Greater,
        None => true,
    };
    for tag in tags {
        let Ok(version) = judge(tag, package_id, current, siblings_differ) else {
            continue;
        };
        if fit_style(&version, current).is_ok() && newer(&version, &best_fitting) {
            best_fitting = Some(Pick {
                tag: tag.clone(),
                version: version.clone(),
            });
        }
        if newer(&version, &best) {
            best = Some(Pick {
                tag: tag.clone(),
                version,
            });
        }
    }
    // A prerelease-channel package (current version is a prerelease)
    // takes the newest tag, as its versions vary in style by nature.
    if is_unstable(current) {
        return best;
    }
    best_fitting.or(best)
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
        // Pad when WinGet's extra parts are all zero (`1.25.3131.0`);
        // otherwise a plain dotted version with fewer parts is still fine
        // (`3.3.1` -> `3.4`, `1.3.8.6` -> `1.4.0`).
        if current_parts[new_parts..]
            .iter()
            .all(|part| part.trim_start_matches('0').is_empty())
        {
            let mut padded = new.to_string();
            for _ in new_parts..current_parts.len() {
                padded.push_str(".0");
            }
            return Ok(padded);
        }
        return Ok(new.to_string());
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
    fn strips_v_preserving_winget_style() {
        assert_eq!(clean_version("v1.2.3", "1.2.2"), "1.2.3");
        assert_eq!(clean_version("V1.2.3", "1.2.2"), "1.2.3");
        assert_eq!(clean_version("release-2.1", "2.0"), "2.1");
        assert_eq!(clean_version("1.2.3", "1.2.2"), "1.2.3");
        // WinGet keeps a `v` for this package, so clean_version keeps it too.
        assert_eq!(clean_version("v1.2.3", "v1.2.2"), "v1.2.3");
    }

    #[test]
    fn rejects_prereleases_unless_current_is_one() {
        assert_eq!(
            judge("v2.0.0-beta.1", "A.B", "1.9.0", false),
            Err(Reject::Unstable)
        );
        assert_eq!(
            judge("v2.0.0-rc1", "A.B", "1.9.0", false),
            Err(Reject::Unstable)
        );
        assert_eq!(
            judge("2.0.0b3", "A.B", "1.9.0", false),
            Err(Reject::Unstable)
        );
        assert_eq!(
            judge("v2.0.0-beta.2", "A.B", "2.0.0-beta.1", false),
            Ok("2.0.0-beta.2".to_string())
        );
    }

    #[test]
    fn rejects_other_components_and_nightlies() {
        assert_eq!(
            judge("sdk-v5.0", "Foo.App", "1.4.2", false),
            Err(Reject::Prefix)
        );
        assert_eq!(
            judge("nightly-20240101", "Foo.App", "3.2.1", false),
            Err(Reject::Prefix)
        );
        assert_eq!(
            judge("20240101", "Foo.App", "3.2.1", false),
            Err(Reject::Shape)
        );
        // A component prefix that names the package is accepted.
        assert_eq!(
            judge("cli-v2.3", "Foo.FooCli", "2.2", false),
            Ok("2.3".to_string())
        );
    }

    #[test]
    fn keeps_major_line_when_pinned() {
        let list = tags(&[
            "sapmachine-17.0.10",
            "sapmachine-21.0.2",
            "sapmachine-22.0.1",
        ]);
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
    fn keeps_lines_named_in_the_identifier() {
        assert_eq!(
            pinned_parts("ApacheFriends.Xampp.8.1", "8.1.25-0", false),
            2
        );
        assert_eq!(pinned_parts("Python.Python.3.12", "3.12.7", false), 2);
        assert_eq!(pinned_parts("SAP.SapMachine.17.JDK", "17.0.9", false), 1);
        assert_eq!(
            pinned_parts("Microsoft.VisualStudio.2022.Community", "17.12.3", false),
            0
        );
        assert_eq!(pinned_parts("Foo.App", "1.1", true), 1);
        assert_eq!(
            judge("8.2.12", "ApacheFriends.Xampp.8.1", "8.1.25-0", false),
            Err(Reject::MajorLine)
        );
        assert_eq!(
            judge("8.1.26", "ApacheFriends.Xampp.8.1", "8.1.25", false),
            Ok("8.1.26".to_string())
        );
        assert_eq!(
            judge("v3.13.0", "Python.Python.3.12", "3.12.7", false),
            Err(Reject::MajorLine)
        );
    }

    #[test]
    fn suffix_words_follow_the_package() {
        let tags = |list: &[&str]| list.iter().map(|t| t.to_string()).collect::<Vec<_>>();
        // A component suffix belongs to another package: the app keeps v0.1.
        let app = pick(&tags(&["v0.2-cli", "v0.1"]), "Foo.App", "0.0.9", false).unwrap();
        assert_eq!((app.tag.as_str(), app.version.as_str()), ("v0.1", "0.1"));
        // The CLI package takes its own suffix, without the word.
        let cli = pick(&tags(&["v0.2-cli", "v0.1"]), "Foo.AppCli", "0.1", false).unwrap();
        assert_eq!(
            (cli.tag.as_str(), cli.version.as_str()),
            ("v0.2-cli", "0.2")
        );
        // Build words are dropped.
        assert_eq!(
            judge("v3.0.48-release", "Blueprint.Ricochet", "3.0.41", false),
            Ok("3.0.48".to_string())
        );
        assert_eq!(
            judge("v1.0.3-windows", "Burke.ResizeMe", "1.0.2", false),
            Ok("1.0.3".to_string())
        );
        // Variants are another component.
        assert_eq!(
            judge("v3.9.5-Wikivoyage", "Kiwix.KiwixJS", "3.9.3", false),
            Err(Reject::Component)
        );
        // WinGet keeps the word itself: so do we.
        assert_eq!(
            judge("1.6-stable", "Euva.EUVA", "1.5-stable", false),
            Ok("1.6-stable".to_string())
        );
        assert_eq!(
            judge("v3.0.2-stable2", "L.RobotRunner", "3.0.2-stable1", false),
            Ok("3.0.2-stable2".to_string())
        );
        // Prerelease words stay in the version for prerelease packages.
        assert_eq!(
            judge("0.1.44-beta", "Nuvio.NuvioDesktop", "0.1.43-alpha", false),
            Ok("0.1.44-beta".to_string())
        );
        assert_eq!(
            judge(
                "release-4.0.2-beta1",
                "GitHub.GitHubDesktop.Beta",
                "3.7.3-beta2",
                false
            ),
            Ok("4.0.2-beta1".to_string())
        );
        // ...and a beta channel takes the newest tag, not an older beta.
        let beta = pick(
            &tags(&["v0.14.4", "v0.14.4b4"]),
            "ActivityWatch.ActivityWatch.Beta",
            "0.14.0b8",
            false,
        )
        .unwrap();
        assert_eq!(beta.tag, "v0.14.4");
        // Installer words describe the build; revision counters stay.
        assert_eq!(
            judge("4.16.17-installer", "emoacht.Monitorian", "4.16.16", false),
            Ok("4.16.17".to_string())
        );
        assert_eq!(
            judge("v26.10.9-r1", "Barkure.Orayo", "26.5.18-r2", false),
            Ok("26.10.9-r1".to_string())
        );
        assert_eq!(
            judge("v4.2.0-linux", "Intercept.ProxyBridge", "4.1.0", false),
            Err(Reject::Component)
        );
        // Letters glued to the version are not suffix words.
        assert_eq!(
            judge("1.2.4a", "A.B", "1.2.3a", false),
            Ok("1.2.4a".to_string())
        );
    }

    #[test]
    fn prefers_the_newest_tag_in_the_package_style() {
        let tags = vec!["v2.0-hotfix".to_string(), "v1.9".to_string()];
        // `2.0-hotfix` names no component of `A.B`, so it is rejected.
        assert_eq!(pick(&tags, "A.B", "1.8", false).unwrap().version, "1.9");
        let tags = vec!["25.0.6+6".to_string(), "25.0.6.7".to_string()];
        assert_eq!(
            pick(&tags, "SAP.SapMachine.25.JDK", "25.0.5.256", false)
                .unwrap()
                .version,
            "25.0.6.7"
        );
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
        assert_eq!(
            fit_style("1.26.3133", "1.25.3131.0").unwrap(),
            "1.26.3133.0"
        );
        assert_eq!(fit_style("0.103.3501", "0.102.3101").unwrap(), "0.103.3501");
        assert_eq!(fit_style("2.1.1", "2.1").unwrap(), "2.1.1");
        assert!(fit_style("25.0.6+6", "25.0.5.256").is_err());
        assert_eq!(fit_style("1.3", "1.2.256").unwrap(), "1.3");
        assert_eq!(fit_style("3.4", "3.3.1").unwrap(), "3.4");
        assert_eq!(fit_style("1.4.0", "1.3.8.6").unwrap(), "1.4.0");
        assert!(fit_style("1.2.4-hotfix", "1.2.3").is_err());
        assert_eq!(fit_style("v1.3.0", "v1.2.0").unwrap(), "v1.3.0");
        assert_eq!(
            fit_style("2.0.0-beta.2", "2.0.0-beta.1").unwrap(),
            "2.0.0-beta.2"
        );
    }

    #[test]
    fn equal_after_cleaning_is_not_newer() {
        assert_eq!(
            judge("v1.0.0", "A.B", "1.0.0.0", false),
            Err(Reject::NotNewer)
        );
    }
}

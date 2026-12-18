//! Learn each package's tag pattern from its own history.
//!
//! WinGet keeps every version of a package; the repository keeps every
//! tag. Matching the two shows which tags became WinGet versions and how:
//! `v{V}`, `agntcy-agentbridge-cli-v{V}`, `@biomejs/biome@{V}`, `M{V}`.
//! A confident pattern then decides which new tags belong to the package
//! (see `tagpick::pick_with_pattern`).

use std::collections::{BTreeSet, HashMap, HashSet};

/// A package's tag template plus the shape of versions it shipped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pattern {
    pub prefix: String,
    pub suffix: String,
    /// WinGet versions this template explains.
    pub explained: usize,
    /// WinGet versions any template explains (the ones the tag list covers).
    pub matchable: usize,
    /// Every explained version was plain dotted numbers.
    pub plain: bool,
    /// Number of dot-separated parts of the explained versions.
    pub parts: BTreeSet<usize>,
    /// Shapes of non-plain versions (digit runs as `9`, letters kept):
    /// `3.9.3-E` gives `9.9.9-E`.
    pub shapes: BTreeSet<String>,
    /// Another template explains nearly as many versions (components that
    /// share version numbers, such as `web-v` and `cli-v`).
    pub ambiguous: bool,
}

/// Digit runs become `9`, everything else stays, except that prerelease
/// words count as one (`-alpha`, `-beta`, `-rc` all give `-pre`).
fn shape(text: &str) -> String {
    let mut text = text.to_ascii_lowercase();
    for word in ["alpha", "beta", "preview", "rc", "pre"] {
        text = text.replace(word, "\u{1}");
    }
    let text = text.replace('\u{1}', "pre");
    let mut out = String::new();
    for c in text.chars() {
        if c.is_ascii_digit() {
            if !out.ends_with('9') {
                out.push('9');
            }
        } else {
            out.push(c.to_ascii_lowercase());
        }
    }
    out
}

/// Words of a template's prefix and suffix that also appear in the package
/// identifier (`cli` for `Bitwarden.CLI`).
fn relevance(prefix: &str, suffix: &str, package_id: &str) -> usize {
    let id: String = package_id
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    format!("{prefix} {suffix}")
        .to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| word.len() >= 2 && word != &"v" && id.contains(word))
        .count()
}

impl Pattern {
    /// At least 3 versions, and 60% of the versions the tags cover.
    pub fn confident(&self) -> bool {
        self.explained >= 3 && self.explained * 10 >= self.matchable * 6 && !self.ambiguous
    }

    /// `clear` (used to pick tags), `unclear` (another template fits as
    /// well), `weak` (too few versions match), for the debug CSV.
    pub fn confidence(&self) -> String {
        if self.confident() {
            format!("clear ({} of {} versions)", self.explained, self.matchable)
        } else if self.ambiguous {
            format!(
                "unclear: other tag families fit too ({} of {})",
                self.explained, self.matchable
            )
        } else {
            format!("weak ({} of {} versions)", self.explained, self.matchable)
        }
    }

    pub fn describe(&self) -> String {
        format!("{}{{V}}{}", self.prefix, self.suffix)
    }

    /// The version inside `tag` when the tag fits the template and the
    /// package's version shape; `None` otherwise.
    pub fn extract(&self, tag: &str) -> Option<String> {
        // A `v` added or dropped before the version is the same pattern
        // (`1.2.3` -> `v1.2.4`, `v1.2.3` -> `1.2.4`).
        let base = self.prefix.trim_end_matches(['v', 'V']);
        let rest = tag.strip_prefix(&self.prefix).or_else(|| {
            let after = tag.strip_prefix(base)?;
            let after = after.strip_prefix(['v', 'V']).unwrap_or(after);
            Some(after)
        })?;
        let value = rest.strip_suffix(&self.suffix)?;
        let value = value
            .strip_prefix(['v', 'V'])
            .filter(|v| v.starts_with(|c: char| c.is_ascii_digit()))
            .unwrap_or(value);
        if !value.starts_with(|c: char| c.is_ascii_digit()) {
            return None;
        }
        if self.plain {
            if !is_plain(value) {
                return None;
            }
            // Versions grow or lose a part now and then (5.5 -> 5.5.1).
            let parts = value.split('.').count();
            let low = self
                .parts
                .iter()
                .min()
                .copied()
                .unwrap_or(parts)
                .saturating_sub(1);
            let high = self.parts.iter().max().copied().unwrap_or(parts) + 1;
            if parts < low.max(1) || parts > high {
                return None;
            }
        } else if !is_plain(value) && !self.shapes.contains(&shape(value)) {
            // Letters must match the package's own (`-E`, not `-Wikivoyage`).
            return None;
        }
        Some(value.to_string())
    }
}

fn is_plain(text: &str) -> bool {
    !text.is_empty()
        && text
            .split('.')
            .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()))
}

/// Forms of a WinGet version a tag may carry: as is, without a leading
/// `v`, and with trailing `.0` parts removed.
fn cores(version: &str) -> Vec<String> {
    let mut out = vec![version.to_string()];
    if let Some(rest) = version
        .strip_prefix(['v', 'V'])
        .filter(|r| r.starts_with(|c: char| c.is_ascii_digit()))
    {
        out.push(rest.to_string());
    }
    let mut trimmed = version.to_string();
    while trimmed.ends_with(".0") && trimmed.matches('.').count() > 1 {
        trimmed.truncate(trimmed.len() - 2);
        out.push(trimmed.clone());
    }
    out
}

/// Positions where `core` stands alone in `tag`: no digit, and no `.digit`,
/// directly before or after it.
fn positions(core: &str, tag: &str) -> Vec<usize> {
    let bytes = tag.as_bytes();
    let mut found = Vec::new();
    let mut start = 0;
    while let Some(offset) = tag[start..].find(core) {
        let at = start + offset;
        let end = at + core.len();
        let before_digit = at > 0 && bytes[at - 1].is_ascii_digit();
        let before_dot = at > 1 && bytes[at - 1] == b'.' && bytes[at - 2].is_ascii_digit();
        let after_digit = end < bytes.len() && bytes[end].is_ascii_digit();
        let after_dot =
            end + 1 < bytes.len() && bytes[end] == b'.' && bytes[end + 1].is_ascii_digit();
        if !before_digit && !before_dot && !after_digit && !after_dot {
            found.push(at);
        }
        start = at + 1;
    }
    found
}

/// Learn the template that explains the most WinGet versions (ties: the
/// shorter template). `None` when no version appears in any tag.
#[cfg(test)]
pub fn learn(versions: &[String], tags: &[String]) -> Option<Pattern> {
    learn_for("", versions, tags)
}

/// The name part of a tag before its version, without separators and a
/// trailing `v`: `web-v2026.1` gives `web`, `v1.2` gives ``.
fn family(tag: &str) -> String {
    let head: String = tag.chars().take_while(|c| !c.is_ascii_digit()).collect();
    let head = head.to_ascii_lowercase();
    let head = head.trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
    let head = head.strip_suffix('v').unwrap_or(head);
    let head = head.trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
    if ["", "release", "rel", "version", "r"].contains(&head) {
        String::new()
    } else {
        head.to_string()
    }
}

/// Like [`learn`], with the package identifier to prefer templates that
/// name the package when several explain about as many versions.
pub fn learn_for(package_id: &str, versions: &[String], tags: &[String]) -> Option<Pattern> {
    let mut support: HashMap<(String, String), HashSet<&str>> = HashMap::new();
    let mut core_of: HashMap<(String, String, &str), String> = HashMap::new();
    let mut matched: HashSet<&str> = HashSet::new();
    for version in versions {
        for core in cores(version) {
            for tag in tags {
                for at in positions(&core, tag) {
                    let key = (tag[..at].to_string(), tag[at + core.len()..].to_string());
                    core_of
                        .entry((key.0.clone(), key.1.clone(), version.as_str()))
                        .or_insert_with(|| core.clone());
                    support.entry(key).or_default().insert(version.as_str());
                    matched.insert(version.as_str());
                }
            }
        }
    }
    // Rank: versions explained, then words shared with the identifier,
    // then the shorter template.
    let mut ranked: Vec<((String, String), HashSet<&str>)> = support.into_iter().collect();
    ranked.sort_by(|(left_key, left), (right_key, right)| {
        right
            .len()
            .cmp(&left.len())
            .then_with(|| {
                relevance(&right_key.0, &right_key.1, package_id).cmp(&relevance(
                    &left_key.0,
                    &left_key.1,
                    package_id,
                ))
            })
            .then_with(|| {
                (left_key.0.len() + left_key.1.len()).cmp(&(right_key.0.len() + right_key.1.len()))
            })
            .then_with(|| left_key.cmp(right_key))
    });
    let mut ranked = ranked.into_iter();
    let ((prefix, suffix), explained) = ranked.next()?;
    // Another real template (not the same tags with a `v` more or less)
    // explaining at least 80% as many versions, and naming the package at
    // least as well: which one is this package's is unclear.
    let best_relevance = relevance(&prefix, &suffix, package_id);
    // A template named after a component (`web-v`) that the identifier does
    // not name, in a repository with several named tag families (`web-v`,
    // `cli-v`, `desktop-v`): the tag window may simply lack this package's
    // own family, so the pattern is not trusted.
    let own_family = family(&format!("{prefix}0"));
    let families: HashSet<String> = tags
        .iter()
        .map(|tag| family(tag))
        .filter(|f| !f.is_empty())
        .collect();
    let unnamed_component = !package_id.is_empty()
        && !own_family.is_empty()
        && best_relevance == 0
        && families.len() > 1;
    let same_family =
        |p: &str| p.trim_end_matches(['v', 'V']) == prefix.trim_end_matches(['v', 'V']);
    let ambiguous = ranked.any(|((other_prefix, other_suffix), other)| {
        other.len() * 10 >= explained.len() * 8
            && !(same_family(&other_prefix) && other_suffix == suffix)
            && relevance(&other_prefix, &other_suffix, package_id) >= best_relevance
    });
    let explained_cores: Vec<String> = explained
        .iter()
        .filter_map(|version| {
            core_of
                .get(&(prefix.clone(), suffix.clone(), *version))
                .cloned()
        })
        .collect();
    Some(Pattern {
        explained: explained.len(),
        matchable: matched.len(),
        plain: explained_cores.iter().all(|core| is_plain(core)),
        parts: explained_cores
            .iter()
            .map(|core| core.split('.').count())
            .collect(),
        shapes: explained_cores
            .iter()
            .filter(|core| !is_plain(core))
            .map(|core| shape(core))
            .collect(),
        ambiguous: ambiguous || unnamed_component,
        prefix,
        suffix,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tagpick::pick_with_pattern;

    fn list(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn learns_plain_v_template() {
        let pattern = learn(
            &list(&["1.2.0", "1.3.0", "1.4.1"]),
            &list(&[
                "v1.2.0",
                "v1.3.0",
                "v1.4.1",
                "v1.5.0",
                "v2.0.0-beta.1",
                "docs-1",
            ]),
        )
        .unwrap();
        assert_eq!(pattern.describe(), "v{V}");
        assert!(pattern.confident());
        assert_eq!(pattern.extract("v1.5.0").as_deref(), Some("1.5.0"));
        // History is plain numbers: a prerelease does not fit.
        assert_eq!(pattern.extract("v2.0.0-beta.1"), None);
    }

    #[test]
    fn component_tag_is_accepted_for_its_own_package() {
        let tags = list(&[
            "agntcy-agentbridge-cli-v0.6.0",
            "agntcy-agentbridge-cli-v0.7.0",
            "agntcy-agentbridge-cli-v0.8.0",
            "agntcy-agentbridge-cli-v0.9.0",
            "agntcy-shadi-cli-v0.6.0",
        ]);
        let versions = list(&["0.6.0", "0.7.0", "0.8.0"]);
        let pattern = learn(&versions, &tags).unwrap();
        assert_eq!(pattern.describe(), "agntcy-agentbridge-cli-v{V}");
        // The name rules alone reject this prefix.
        assert!(crate::tagpick::pick(&tags, "AGNTCY.agentbridge", "0.8.0", false).is_none());
        let decision =
            pick_with_pattern(&tags, "AGNTCY.agentbridge", "0.8.0", false, Some(&pattern));
        assert_eq!(decision.pick.unwrap().tag, "agntcy-agentbridge-cli-v0.9.0");
        assert_eq!(decision.review, None);
    }

    #[test]
    fn sibling_component_is_not_picked() {
        let tags = list(&[
            "@biomejs/biome@2.6.8",
            "@biomejs/biome@2.6.9",
            "@biomejs/biome@2.6.10",
            "@biomejs/biome@2.6.11",
            "@biomejs/js-api@6.1.0",
        ]);
        let pattern = learn(&list(&["2.6.8", "2.6.9", "2.6.10"]), &tags).unwrap();
        let decision = pick_with_pattern(&tags, "BiomeJS.Biome", "2.6.10", false, Some(&pattern));
        assert_eq!(decision.pick.unwrap().tag, "@biomejs/biome@2.6.11");
    }

    #[test]
    fn rules_pick_outside_the_pattern_goes_to_review() {
        let tags = list(&["v1.0.0", "v1.1.0", "v1.2.0", "v1.3.0-android"]);
        // Upstream stopped tagging Windows builds; only an android build is newer.
        let pattern = learn(&list(&["1.0.0", "1.1.0", "1.2.0"]), &tags).unwrap();
        let decision = pick_with_pattern(&tags, "Foo.App", "1.2.0", false, Some(&pattern));
        assert!(
            decision.pick.is_none() || decision.review.is_some(),
            "{decision:?}"
        );
    }

    #[test]
    fn shared_version_numbers_prefer_the_named_component() {
        let tags = list(&[
            "web-v2026.11.1",
            "web-v2026.11.2",
            "web-v2026.11.3",
            "web-v2026.11.4",
            "cli-v2026.11.1",
            "cli-v2026.11.2",
            "cli-v2026.11.3",
        ]);
        let versions = list(&["2026.11.1", "2026.11.2", "2026.11.3"]);
        let pattern = learn_for("Bitwarden.CLI", &versions, &tags).unwrap();
        assert_eq!(pattern.describe(), "cli-v{V}");
        // Only the web family in view, but the repo has others: not trusted.
        let window = list(&[
            "web-v2026.11.1",
            "web-v2026.11.2",
            "web-v2026.11.3",
            "web-v2026.11.4",
            "desktop-v2026.10.1",
        ]);
        assert!(
            !learn_for("Bitwarden.CLI", &versions, &window)
                .unwrap()
                .confident()
        );
        // A repo with one named family is fine (Sonic Visualiser's `sv_v`).
        let sv = list(&["sv_v5.1.0", "sv_v5.2.0", "sv_v5.2.1", "sv_v5.2.3"]);
        assert!(
            learn_for(
                "SonicVisualiser.SonicVisualiser",
                &list(&["5.1.0", "5.2.0", "5.2.1"]),
                &sv
            )
            .unwrap()
            .confident()
        );
        // No name to go by (android vs desktop): not trusted.
        let tags = list(&[
            "android-v1.1",
            "android-v1.2",
            "android-v1.3",
            "desktop-v1.1",
            "desktop-v1.2",
            "desktop-v1.3",
        ]);
        let pattern =
            learn_for("Lucanepa.OpenVolley", &list(&["1.1", "1.2", "1.3"]), &tags).unwrap();
        assert!(!pattern.confident());
    }

    #[test]
    fn v_changes_part_growth_and_letter_shapes() {
        let pattern = learn(
            &list(&["1.2.1", "1.2.2", "1.2.3"]),
            &list(&["1.2.1", "1.2.2", "1.2.3", "v2.0.1"]),
        )
        .unwrap();
        assert_eq!(pattern.extract("v2.0.1").as_deref(), Some("2.0.1"));
        let pattern = learn(
            &list(&["5.3", "5.4", "5.5"]),
            &list(&["v5.3", "v5.4", "v5.5", "v5.5.1"]),
        )
        .unwrap();
        assert_eq!(pattern.extract("v5.5.1").as_deref(), Some("5.5.1"));
        let pattern = learn(
            &list(&["3.9.1-E", "3.9.2-E", "3.9.3-E"]),
            &list(&["v3.9.1-E", "v3.9.2-E", "v3.9.3-E"]),
        )
        .unwrap();
        assert_eq!(pattern.extract("v3.9.5-E").as_deref(), Some("3.9.5-E"));
        assert_eq!(pattern.extract("v3.9.5-Wikivoyage"), None);
        // A prerelease channel moving from alpha to beta keeps its shape.
        let pattern = learn(
            &list(&["0.1.40-alpha", "0.1.41-alpha", "0.1.42-alpha"]),
            &list(&["0.1.40-alpha", "0.1.41-alpha", "0.1.42-alpha"]),
        )
        .unwrap();
        assert_eq!(
            pattern.extract("0.1.44-beta").as_deref(),
            Some("0.1.44-beta")
        );
    }

    #[test]
    fn padded_versions_and_weak_history() {
        let pattern = learn(
            &list(&["1.2.0.0", "1.3.0.0", "1.4.0.0"]),
            &list(&["1.2", "1.3", "1.4", "1.5"]),
        )
        .unwrap();
        assert_eq!(pattern.describe(), "{V}");
        assert_eq!(pattern.extract("1.5").as_deref(), Some("1.5"));
        // One matching version is not enough to trust a pattern.
        let weak = learn(&list(&["1.0"]), &list(&["v1.0", "v1.1"])).unwrap();
        assert!(!weak.confident());
        assert!(learn(&list(&["9.9"]), &list(&["v1.0"])).is_none());
    }
}

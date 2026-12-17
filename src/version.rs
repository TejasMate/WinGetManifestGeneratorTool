//! WinGet's documented version ordering.
//!
//! Mirrors `winget-pkgs/doc/Authoring.md` ("Version Sorting in WinGet") and the
//! Python implementation in `src/utils/version_compare.py`: trim a non-digit
//! preamble, split on `.`, split each section into an integer and a string, and
//! compare integers first, then strings where an *empty* string wins
//! (`1.2.34` > `1.2.34-beta`).
//!
//! Integers are compared as arbitrary-precision decimals (sign, stripped
//! leading zeros, length, lexicographic) because version components routinely
//! exceed 64 bits (date+commit codes).

use std::cmp::Ordering;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    integer: String,
    string: String,
}

fn strip_preamble(text: &str) -> &str {
    let text = text.trim();
    if text.is_empty() {
        return text;
    }
    let first_dot = text.find('.').unwrap_or(text.len());
    if !text[..first_dot].chars().any(|c| c.is_ascii_digit()) {
        return text;
    }
    match text.find(|c: char| c.is_ascii_digit()) {
        Some(index) => &text[index..],
        None => text,
    }
}

fn normalize_integer(digits: &str) -> String {
    let trimmed = digits.trim_start_matches('0');
    if trimmed.is_empty() {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

fn make_part(section: &str) -> Part {
    let text = section.trim();
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    if end == 0 {
        Part {
            integer: "0".to_string(),
            string: text.to_string(),
        }
    } else {
        Part {
            integer: normalize_integer(&text[..end]),
            string: text[end..].to_string(),
        }
    }
}

fn compare_integer(left: &str, right: &str) -> Ordering {
    left.len().cmp(&right.len()).then_with(|| left.cmp(right))
}

fn compare_parts(left: &Part, right: &Part) -> Ordering {
    let integer = compare_integer(&left.integer, &right.integer);
    if integer != Ordering::Equal {
        return integer;
    }
    match (left.string.is_empty(), right.string.is_empty()) {
        (true, true) => Ordering::Equal,
        // An empty string component outranks a suffixed one.
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => left.string.to_lowercase().cmp(&right.string.to_lowercase()),
    }
}

pub fn compare_versions(left: &str, right: &str) -> Ordering {
    let left_parts: Vec<Part> = strip_preamble(left).split('.').map(make_part).collect();
    let right_parts: Vec<Part> = strip_preamble(right).split('.').map(make_part).collect();

    let zero = Part {
        integer: "0".to_string(),
        string: String::new(),
    };
    for index in 0..left_parts.len().max(right_parts.len()) {
        let left_part = left_parts.get(index).unwrap_or(&zero);
        let right_part = right_parts.get(index).unwrap_or(&zero);
        let ordering = compare_parts(left_part, right_part);
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    Ordering::Equal
}

pub fn is_newer(upstream: &str, current: &str) -> bool {
    !upstream.is_empty() && compare_versions(upstream, current) == Ordering::Greater
}

pub fn max_version<'a, I>(versions: I) -> Option<String>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut best: Option<String> = None;
    for version in versions {
        if version.is_empty() {
            continue;
        }
        match &best {
            Some(current) if compare_versions(version, current) != Ordering::Greater => {}
            _ => best = Some(version.to_string()),
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmp(left: &str, right: &str) -> i32 {
        match compare_versions(left, right) {
            Ordering::Less => -1,
            Ordering::Equal => 0,
            Ordering::Greater => 1,
        }
    }

    #[test]
    fn matches_documented_examples() {
        // Examples from winget-pkgs/doc/Authoring.md
        assert_eq!(cmp("1.2.0", "1.2"), 0);
        assert_eq!(cmp("1.2", "1.2-rc"), 1);
        assert_eq!(cmp("1.2.3", "1.2.4-rc"), -1);
        assert_eq!(cmp("v1.2", "1.1"), 1);
        assert_eq!(cmp("1.2.3a", "1.2.3b"), -1);
        assert_eq!(cmp("1.2.34", "1.2.34-beta"), 1);
        assert_eq!(cmp("version 12", "12"), 0);
        assert_eq!(cmp("v1.0.1", "1.0.1"), 0);
        assert_eq!(cmp("2024Mar15", "2024Mar14"), 1);
        assert_eq!(cmp("1.0", "1.0.0"), 0);
    }

    #[test]
    fn is_antisymmetric() {
        let cases = [
            ("1.2.0", "1.2"),
            ("1.2", "1.2-rc"),
            ("1.2.3", "1.2.4-rc"),
            ("v1.2", "1.1"),
            ("8.2.3", "8.4.3"),
            ("v665", "v697"),
            ("34", "34-beta"),
        ];
        for (left, right) in cases {
            assert_eq!(cmp(left, right), -cmp(right, left), "{left} vs {right}");
        }
    }

    #[test]
    fn handles_huge_components() {
        assert_eq!(cmp("20240101123045000000", "20240101123045000001"), -1);
        assert_eq!(cmp("1.0000000000000000000000001", "1.2"), -1);
    }

    #[test]
    fn max_picks_numerically_largest() {
        assert_eq!(
            max_version(["v1.2.0", "v1.10.0", "v1.9.9"]).as_deref(),
            Some("v1.10.0")
        );
        assert_eq!(max_version(Vec::<&str>::new()), None);
    }

    #[test]
    fn is_newer_rejects_equal_and_lower() {
        assert!(!is_newer("1.2.3", "1.2.3"));
        assert!(!is_newer("1.2.2", "1.2.3"));
        assert!(!is_newer("1.0", "1.0.0"));
        assert!(!is_newer("", "1.0.0"));
    }

    #[test]
    fn newer_handles_prereleases() {
        assert!(is_newer("1.2.3", "1.2.3-beta"));
        assert!(!is_newer("1.2.3-beta", "1.2.3"));
        assert!(is_newer("8.4.3", "8.2.3"));
        assert!(!is_newer("8.2.3", "8.4.3"));
        assert!(!is_newer("", "8.2.3"));
    }
}

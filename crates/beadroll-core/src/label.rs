use std::collections::{BTreeMap, BTreeSet};

use crate::text::{is_space, repr_str};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateAssignment {
    pub dimension: String,
    pub value: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum StateAssignmentError {
    #[error("state must have the form DIM=VALUE (or DIM= to clear), got {}", repr_str(.0))]
    MissingEquals(String),
    #[error(
        "invalid dimension {}: must be non-empty without ':', '=', ',', '*', '?', whitespace, or control characters",
        repr_str(.0)
    )]
    InvalidDimension(String),
    #[error(
        "invalid state value {}: must not start with '//' or contain ',', '*', '?', whitespace, or control characters",
        repr_str(.0)
    )]
    InvalidValue(String),
}

impl StateAssignment {
    pub fn parse(raw: &str) -> Result<Self, StateAssignmentError> {
        let Some((dim, val)) = raw.split_once('=') else {
            return Err(StateAssignmentError::MissingEquals(raw.to_owned()));
        };
        if !is_valid_dimension(dim) {
            return Err(StateAssignmentError::InvalidDimension(dim.to_owned()));
        }
        let value = if val.is_empty() {
            None
        } else {
            if !is_valid_dimension_value(val) {
                return Err(StateAssignmentError::InvalidValue(val.to_owned()));
            }
            Some(val.to_owned())
        };
        Ok(Self {
            dimension: dim.to_owned(),
            value,
        })
    }

    pub fn target_label(&self) -> Option<String> {
        self.value
            .as_deref()
            .map(|value| format!("{}:{value}", self.dimension))
    }
}

pub fn has_wildcard(pattern: &str) -> bool {
    pattern.contains(['*', '?'])
}

pub fn matches_pattern(pattern: &str, label: &str) -> bool {
    if !has_wildcard(pattern) {
        return pattern == label;
    }
    let mut pat = pattern;
    let mut txt = label;
    let mut star: Option<(&str, &str)> = None;
    while let Some(tc) = txt.chars().next() {
        if let Some(pc) = pat.chars().next() {
            if pc == '*' {
                pat = &pat[1..];
                star = Some((pat, txt));
                continue;
            }
            if pc == '?' || pc == tc {
                pat = &pat[pc.len_utf8()..];
                txt = &txt[tc.len_utf8()..];
                continue;
            }
        }
        if let Some((star_pat, star_txt)) = star
            && let Some(sc) = star_txt.chars().next()
        {
            let next_txt = &star_txt[sc.len_utf8()..];
            star = Some((star_pat, next_txt));
            pat = star_pat;
            txt = next_txt;
        } else {
            return false;
        }
    }
    pat.bytes().all(|b| b == b'*')
}

pub fn is_valid_dimension(dim: &str) -> bool {
    !dim.is_empty()
        && !dim
            .chars()
            .any(|c| matches!(c, ':' | '=' | ',' | '*' | '?') || is_space(c) || c.is_control())
}

pub fn is_valid_dimension_value(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with("//")
        && !value
            .chars()
            .any(|c| matches!(c, ',' | '*' | '?') || is_space(c) || c.is_control())
}

pub fn split_dimension(label: &str) -> Option<(&str, &str)> {
    let (dim, value) = label.split_once(':')?;
    (is_valid_dimension(dim) && !value.starts_with("//")).then_some((dim, value))
}

pub fn belongs_to_dimension(label: &str, dimension: &str) -> bool {
    split_dimension(label).is_some_and(|(dim, _)| dim == dimension)
}

fn group_by_dimension<'a>(
    labels: impl IntoIterator<Item = &'a str>,
    dimensions: Option<&[&str]>,
) -> BTreeMap<&'a str, BTreeSet<&'a str>> {
    let watched: Option<BTreeSet<&str>> = dimensions.map(|dims| dims.iter().copied().collect());
    if watched.as_ref().is_some_and(BTreeSet::is_empty) {
        return BTreeMap::new();
    }
    let mut grouped: BTreeMap<&'a str, BTreeSet<&'a str>> = BTreeMap::new();
    for label in labels {
        if let Some((dim, _)) = split_dimension(label)
            && watched.as_ref().is_none_or(|set| set.contains(dim))
        {
            grouped.entry(dim).or_default().insert(label);
        }
    }
    grouped
}

pub fn multi_value_dimensions_scoped<'a>(
    labels: impl IntoIterator<Item = &'a str>,
    dimensions: Option<&[&str]>,
) -> Vec<(String, Vec<String>)> {
    group_by_dimension(labels, dimensions)
        .into_iter()
        .filter(|(_, items)| items.len() > 1)
        .map(|(dim, items)| {
            (
                dim.to_owned(),
                items.into_iter().map(str::to_owned).collect(),
            )
        })
        .collect()
}

pub fn labels_for_dimensions<'a>(
    labels: impl IntoIterator<Item = &'a str>,
    dimensions: &[&str],
) -> Vec<(String, Vec<String>)> {
    group_by_dimension(labels, Some(dimensions))
        .into_iter()
        .map(|(dim, items)| {
            (
                dim.to_owned(),
                items.into_iter().map(str::to_owned).collect(),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_patterns_match_exact_prefix_suffix_middle_and_unicode() {
        assert!(!has_wildcard("waiting:owner"));
        assert!(has_wildcard("waiting:*"));
        assert!(has_wildcard("p?"));

        for (pattern, label, expected) in [
            ("waiting:owner", "waiting:owner", true),
            ("waiting:owner", "waiting:client", false),
            ("waiting:*", "waiting:owner", true),
            ("waiting:*", "waiting:client", true),
            ("waiting:*", "waiting:", true),
            ("waiting:*", "waiting", false),
            ("*:owner", "waiting:owner", true),
            ("*:owner", "review:owner", true),
            ("*:owner", "waiting:client", false),
            ("w*:*r", "waiting:owner", true),
            ("w*:*r", "waiting:client", false),
            ("p?", "p1", true),
            ("p?", "p10", false),
            ("p?", "p", false),
            ("caf?", "café", true),
            ("caf*", "café:latte", true),
            ("*", "", true),
            ("*", "anything", true),
            ("***", "abc", true),
            ("", "", true),
            ("", "a", false),
            ("a*b*c", "axbyc", true),
            ("a*b*c", "axbycz", false),
        ] {
            assert_eq!(
                matches_pattern(pattern, label),
                expected,
                "pattern={pattern:?} label={label:?}"
            );
        }
    }

    #[test]
    fn repeated_wildcards_do_not_backtrack_exponentially() {
        let pattern = "*a*a*a*a*a*a*a*a*a*a*a*a*b";
        let label = "a".repeat(64);
        assert!(!matches_pattern(pattern, &label));
    }

    #[test]
    fn state_assignment_parses_set_and_clear_and_rejects_malformed_inputs() {
        let set = StateAssignment::parse("waiting=owner").unwrap();
        assert_eq!(set.dimension, "waiting");
        assert_eq!(set.value.as_deref(), Some("owner"));
        assert_eq!(set.target_label().as_deref(), Some("waiting:owner"));

        let nested = StateAssignment::parse("waiting=team:alice").unwrap();
        assert_eq!(nested.target_label().as_deref(), Some("waiting:team:alice"));

        for raw in ["waiting=owner", "waiting=team:alice", "stage=/slash"] {
            let parsed = StateAssignment::parse(raw).unwrap();
            let target = parsed.target_label().unwrap();
            assert_eq!(
                split_dimension(&target),
                Some((parsed.dimension.as_str(), parsed.value.as_deref().unwrap())),
                "parsed state assignment must round-trip through split_dimension: {raw:?}"
            );
            assert!(belongs_to_dimension(&target, &parsed.dimension));
        }

        let cleared = StateAssignment::parse("waiting=").unwrap();
        assert_eq!(cleared.dimension, "waiting");
        assert_eq!(cleared.value, None);
        assert_eq!(cleared.target_label(), None);

        for bad in [
            "waiting",
            "=owner",
            "=",
            "bad:dim=owner",
            "bad dim=owner",
            "bad*=owner",
            "bad?=owner",
            "bad,=owner",
            "waiting= ",
            "waiting=a b",
            "waiting=a,b",
            "waiting=a*",
            "waiting=a?",
            "waiting=a\nb",
            "waiting=//vendor",
            "https=//example.invalid",
        ] {
            assert!(StateAssignment::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn multi_value_and_closed_dimension_helpers_return_sorted_groups() {
        let labels = [
            "plain",
            "waiting:owner",
            "stage:qa",
            "waiting:client",
            ":leading-colon",
            "https://example.invalid/a",
            "https://example.invalid/b",
            "area:cli",
            "area:core",
        ];
        assert!(!belongs_to_dimension(":foo", ""));
        assert!(!belongs_to_dimension("a:b:c", "a:b"));
        assert!(!belongs_to_dimension("https://example.invalid/a", "https"));
        assert!(belongs_to_dimension("waiting:owner", "waiting"));
        assert_eq!(
            multi_value_dimensions_scoped(labels, None),
            vec![
                (
                    "area".to_owned(),
                    vec!["area:cli".to_owned(), "area:core".to_owned()]
                ),
                (
                    "waiting".to_owned(),
                    vec!["waiting:client".to_owned(), "waiting:owner".to_owned()]
                ),
            ]
        );
        assert_eq!(
            multi_value_dimensions_scoped(labels, Some(&["waiting"])),
            vec![(
                "waiting".to_owned(),
                vec!["waiting:client".to_owned(), "waiting:owner".to_owned()]
            )]
        );
        assert_eq!(
            multi_value_dimensions_scoped(labels, Some(&[])),
            Vec::<(String, Vec<String>)>::new()
        );
        assert_eq!(
            labels_for_dimensions(labels, &["waiting", "stage", "absent"]),
            vec![
                ("stage".to_owned(), vec!["stage:qa".to_owned()]),
                (
                    "waiting".to_owned(),
                    vec!["waiting:client".to_owned(), "waiting:owner".to_owned()]
                ),
            ]
        );
    }
}

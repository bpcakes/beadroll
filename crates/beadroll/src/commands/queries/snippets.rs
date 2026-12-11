use beadroll_core::event::Field;
use beadroll_core::json::{Fields, Value};
use beadroll_core::state::Issue;
use beadroll_core::text::str_of;

use crate::commands::Failure;

const MAX_SNIPPETS: usize = 3;
const SNIPPET_RADIUS: usize = 50;

const SEARCH_FIELDS: [Field; 5] = [
    Field::Description,
    Field::AcceptanceCriteria,
    Field::Notes,
    Field::Design,
    Field::ExternalRef,
];

pub(super) struct MatchSnippet {
    pub(super) field: String,
    pub(super) snippet: String,
}

impl From<MatchSnippet> for Value {
    fn from(m: MatchSnippet) -> Value {
        Fields::new()
            .with("field", m.field)
            .with("snippet", m.snippet)
            .into_value()
    }
}

fn text_matches(text: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if text.is_ascii() {
        text.to_ascii_lowercase().contains(needle_lower)
    } else {
        text.to_lowercase().contains(needle_lower)
    }
}

pub(super) fn has_match(issue: &Issue, needle: &str) -> Result<bool, Failure> {
    let hydrated = issue.hydrated()?;
    if text_matches(issue.key(), needle) || text_matches(issue.title(), needle) {
        return Ok(true);
    }
    for field in SEARCH_FIELDS {
        let text = hydrated
            .get(field)
            .filter(|v| v.truthy())
            .map(str_of)
            .unwrap_or_default();
        if !text.is_empty() && text_matches(&text, needle) {
            return Ok(true);
        }
    }
    for comment in hydrated.comments() {
        let text = comment.get("text").map(|t| str_of(&t)).unwrap_or_default();
        if !text.is_empty() && text_matches(&text, needle) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn push_snippet(matches: &mut Vec<MatchSnippet>, field: String, text: &str, needle: &str) {
    if matches.len() < MAX_SNIPPETS
        && let Some(snippet) = snippet_around(text, needle)
    {
        matches.push(MatchSnippet { field, snippet });
    }
}

pub(super) fn collect_matches(issue: &Issue, needle: &str) -> Result<Vec<MatchSnippet>, Failure> {
    let hydrated = issue.hydrated()?;
    let mut matches = Vec::new();
    push_snippet(&mut matches, "id".to_owned(), issue.key(), needle);
    push_snippet(&mut matches, "title".to_owned(), issue.title(), needle);
    for field in SEARCH_FIELDS {
        if matches.len() >= MAX_SNIPPETS {
            break;
        }
        let text = hydrated
            .get(field)
            .filter(|v| v.truthy())
            .map(str_of)
            .unwrap_or_default();
        if !text.is_empty() {
            push_snippet(&mut matches, field.name().to_owned(), &text, needle);
        }
    }
    for (index, comment) in hydrated.comments().iter().enumerate() {
        if matches.len() >= MAX_SNIPPETS {
            break;
        }
        let text = comment.get("text").map(|t| str_of(&t)).unwrap_or_default();
        if !text.is_empty() {
            push_snippet(&mut matches, format!("comment[{index}]"), &text, needle);
        }
    }
    Ok(matches)
}

fn match_range_in_source(text: &str, needle_lower: &str) -> Option<(usize, usize, usize)> {
    if text.is_ascii() {
        let lower = text.to_ascii_lowercase();
        let byte_pos = lower.find(needle_lower)?;
        return Some((byte_pos, byte_pos + needle_lower.len(), text.len()));
    }
    let lower = text.to_lowercase();
    let byte_pos = lower.find(needle_lower)?;
    let lower_start = lower[..byte_pos].chars().count();
    let lower_end = lower_start + needle_lower.chars().count();
    let mut start_char = None;
    let mut end_char = None;
    let mut lower_pos = 0usize;
    let mut total_chars = 0usize;
    for (idx, ch) in text.chars().enumerate() {
        total_chars = idx + 1;
        let next_pos = lower_pos + ch.to_lowercase().count();
        if start_char.is_none() && next_pos > lower_start {
            start_char = Some(idx);
        }
        if end_char.is_none() && next_pos >= lower_end {
            end_char = Some(idx + 1);
        }
        lower_pos = next_pos;
    }
    Some((
        start_char.unwrap_or(0),
        end_char.unwrap_or(total_chars),
        total_chars,
    ))
}

fn snippet_around(text: &str, needle_lower: &str) -> Option<String> {
    if needle_lower.is_empty() {
        return Some(collapse_snippet(text, 0, SNIPPET_RADIUS * 2));
    }
    let (start_char, end_char, total_chars) = match_range_in_source(text, needle_lower)?;
    let start = start_char.saturating_sub(SNIPPET_RADIUS);
    let end = (end_char + SNIPPET_RADIUS).min(total_chars);
    let mut body = collapse_snippet(text, start, end);
    if start > 0 {
        body.insert_str(0, "...");
    }
    if end < total_chars {
        body.push_str("...");
    }
    Some(body)
}

fn collapse_snippet(text: &str, start: usize, end: usize) -> String {
    let slice: String = text
        .chars()
        .skip(start)
        .take(end.saturating_sub(start))
        .collect();
    slice.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::{MAX_SNIPPETS, SNIPPET_RADIUS, push_snippet, snippet_around, text_matches};

    #[test]
    fn expanding_unicode_case_fold_preserves_matched_phrase_in_snippet() {
        let description = format!("{}target_phrase_here", "İ".repeat(100));
        assert!(text_matches(&description, "target_phrase_here"));
        let snippet = snippet_around(&description, "target_phrase_here")
            .expect("expanding Unicode prefix must map back to source characters");
        assert!(
            snippet.contains("target_phrase_here"),
            "snippet lost matched phrase: {snippet:?}"
        );
        assert!(snippet.starts_with("..."), "{snippet:?}");
    }

    #[test]
    fn greek_final_sigma_matches_and_extracts_exact_snippet() {
        let query = "ΟΣ".to_lowercase();
        assert!(text_matches("ΟΣ", &query));
        assert_eq!(snippet_around("ΟΣ", &query).as_deref(), Some("ΟΣ"));
    }

    #[test]
    fn snippet_truncates_with_ellipses_collapses_whitespace_and_respects_cap() {
        let lead = "a".repeat(SNIPPET_RADIUS + 20);
        let tail = "z".repeat(SNIPPET_RADIUS + 20);
        let body = format!("{lead}  found\n\there  {tail}");
        let snippet = snippet_around(&body, "found").expect("snippet");
        assert!(snippet.starts_with("..."), "{snippet:?}");
        assert!(snippet.ends_with("..."), "{snippet:?}");
        assert!(snippet.contains("found here"), "{snippet:?}");
        assert_eq!(snippet_around("plain text", "missing"), None);
        assert_eq!(
            snippet_around("  hello\nworld  ", "").as_deref(),
            Some("hello world")
        );

        let mut matches = Vec::new();
        for idx in 0..(MAX_SNIPPETS + 2) {
            push_snippet(
                &mut matches,
                format!("field_{idx}"),
                "needle match",
                "needle",
            );
        }
        assert_eq!(matches.len(), MAX_SNIPPETS);
    }
}

use std::borrow::Cow;

use beadroll_core::event::Field;
use beadroll_core::json::{Fields, Value};
use beadroll_core::state::{Comment, Issue};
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

enum Source {
    Field(&'static str),
    Comment(usize),
}

fn searchable_text(value: &Value) -> Cow<'_, str> {
    match value.as_str() {
        Some(text) => Cow::Borrowed(text),
        None => Cow::Owned(str_of(value)),
    }
}

// The hit check can stop at the first match. Only the results on the requested page
// need snippets, in the same order and with the original comment indices.
fn searchable(issue: &Issue) -> Result<impl Iterator<Item = (Source, Cow<'_, str>)>, Failure> {
    let hydrated = issue.hydrated()?;
    let identity = [
        (Source::Field("id"), Cow::Borrowed(issue.key())),
        (Source::Field("title"), Cow::Borrowed(issue.title())),
    ];
    let fields = SEARCH_FIELDS.into_iter().filter_map(move |field| {
        let value = hydrated.get(field).filter(|v| v.truthy())?;
        Some((Source::Field(field.name()), searchable_text(value)))
    });
    let comments = hydrated
        .comments()
        .iter()
        .enumerate()
        .filter_map(|(index, comment)| {
            let text = match comment {
                Comment::Native { text, .. } => Cow::Borrowed(text.as_str()),
                Comment::Imported(fields) => searchable_text(fields.get("text")?),
            };
            Some((Source::Comment(index), text))
        });
    let body = fields.chain(comments).filter(|(_, text)| !text.is_empty());
    Ok(identity.into_iter().chain(body))
}

pub(super) fn has_match(issue: &Issue, needle: &str) -> Result<bool, Failure> {
    Ok(searchable(issue)?.any(|(_, text)| text_matches(&text, needle)))
}

pub(super) fn collect_matches(issue: &Issue, needle: &str) -> Result<Vec<MatchSnippet>, Failure> {
    Ok(searchable(issue)?
        .filter_map(|(source, text)| {
            let snippet = snippet_around(&text, needle)?;
            let field = match source {
                Source::Field(name) => name.to_owned(),
                Source::Comment(index) => format!("comment[{index}]"),
            };
            Some(MatchSnippet { field, snippet })
        })
        .take(MAX_SNIPPETS)
        .collect())
}

pub(in crate::commands) fn match_range_in_source(
    text: &str,
    needle_lower: &str,
) -> Option<(usize, usize, usize)> {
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
    use super::{SNIPPET_RADIUS, snippet_around, text_matches};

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
    fn snippet_truncates_with_ellipses_and_collapses_whitespace() {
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
    }
}

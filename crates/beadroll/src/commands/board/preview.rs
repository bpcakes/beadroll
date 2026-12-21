use unicode_segmentation::UnicodeSegmentation as _;
use unicode_width::UnicodeWidthStr as _;

use crate::cli::visible;
use crate::commands::Tone;

const PREVIEW_COLUMNS: usize = 120;
// Width alone doesn't bound a run of combining marks.
const PREVIEW_BYTES: usize = 4096;
const ELLIPSIS: &str = "...";

pub(super) fn first_line_preview(body: &str) -> String {
    let mut lines = body.lines();
    let first = lines.next().unwrap_or_default();
    let mut truncated = lines.next().is_some();
    let mut text = String::new();
    let mut columns = 0;
    let mut before_ellipsis = 0;
    for cluster in first.graphemes(true) {
        let piece = visible(cluster);
        columns += piece.width();
        if columns > PREVIEW_COLUMNS || text.len() + piece.len() > PREVIEW_BYTES {
            truncated = true;
            break;
        }
        text.push_str(&piece);
        if columns + ELLIPSIS.len() <= PREVIEW_COLUMNS
            && text.len() + ELLIPSIS.len() <= PREVIEW_BYTES
        {
            before_ellipsis = text.len();
        }
    }
    if truncated {
        text.truncate(before_ellipsis);
        text.push_str(ELLIPSIS);
    }
    text
}

pub(super) fn match_excerpt(text: &str, start_char: usize, end_char: usize) -> String {
    if text.len() <= PREVIEW_BYTES {
        let full = visible(&text.replace(['\r', '\n'], " "));
        if full.len() <= PREVIEW_BYTES && full.width() <= PREVIEW_COLUMNS {
            return full;
        }
    }

    // A Unicode lowercase match may start or end inside a grapheme.
    let mut chars = 0;
    let mut start = 0;
    let mut end = 0;
    for (offset, cluster) in text.grapheme_indices(true) {
        if chars >= end_char {
            break;
        }
        chars += cluster.chars().count();
        end = offset + cluster.len();
        if chars <= start_char {
            start = end;
        }
    }

    let matched = visible(&text[start..end]);
    let mut columns = PREVIEW_COLUMNS.saturating_sub(matched.width() + 2 * ELLIPSIS.len()) / 2;
    let mut bytes = PREVIEW_BYTES.saturating_sub(matched.len() + 2 * ELLIPSIS.len()) / 2;
    let mut first = start;
    for cluster in text[..start].graphemes(true).rev() {
        let piece = visible(cluster);
        let width = piece.width();
        if width > columns || piece.len() > bytes {
            break;
        }
        columns -= width;
        bytes -= piece.len();
        first -= cluster.len();
    }
    let mut excerpt = text[first..].replace(['\r', '\n'], " ");
    if first > 0 {
        excerpt.insert_str(0, ELLIPSIS);
    }
    first_line_preview(&excerpt)
}

pub(super) fn kind_tone(kind: &str) -> Tone {
    match kind {
        "blocker" => Tone::Urgent,
        "approval" => Tone::Warning,
        "question" | "decision" => Tone::Strong,
        _ => Tone::Plain,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_counts_cells_and_only_makes_room_for_dots_when_needed() {
        for glyph in ["漢", "👨‍👩‍👧‍👦", "🇳🇿", "👍🏽"] {
            let line = glyph.repeat(60);
            assert_eq!(first_line_preview(&line), line);
            assert_eq!(
                first_line_preview(&format!("{line}!")),
                format!("{}...", glyph.repeat(58))
            );
        }
        let accented = "e\u{301}".repeat(120);
        assert_eq!(first_line_preview(&format!("{accented}\n")), accented);
        assert_eq!(
            first_line_preview(&format!("{accented}\nnext")),
            format!("{}...", "e\u{301}".repeat(117))
        );
    }

    #[test]
    fn preview_bounds_zero_width_text_and_keeps_control_escapes_whole() {
        let long = format!("ab{}", "\u{301}".repeat(PREVIEW_BYTES));
        assert_eq!(first_line_preview(&long), "a...");
        let prefix = "a".repeat(115);
        assert_eq!(
            first_line_preview(&format!("{prefix}\t")),
            format!("{prefix}\\x09")
        );
        assert_eq!(
            first_line_preview(&format!("{prefix}\tbc")),
            format!("{prefix}...")
        );
        assert_eq!(first_line_preview("a\u{202e}\x1b"), "a\\u202e\\x1b");
    }

    #[test]
    fn a_complete_visible_message_keeps_all_context_and_the_entire_match_at_the_limit() {
        for n in [118, 119] {
            let text = format!("x{}", "a".repeat(n));
            assert_eq!(match_excerpt(&text, 1, n + 1), text);
        }
        let wide = "漢".repeat(57);
        let text = format!("\x1b\n{wide}x");
        assert_eq!(match_excerpt(&text, 2, 59), format!("\\x1b {wide}x"));
        let exact = format!("a{}z", "\u{301}".repeat(PREVIEW_BYTES / 2 - 1));
        assert_eq!(match_excerpt(&exact, 0, 1), exact);
    }

    #[test]
    fn match_context_keeps_graphemes_whole_even_when_the_hit_is_inside_one() {
        let family = "👨‍👩‍👧‍👦";
        let text = format!("{}{}{}", "漢".repeat(90), family, "👍🏽".repeat(90));
        let excerpt = match_excerpt(&text, 92, 93);
        assert_eq!(
            excerpt,
            format!("...{}{family}{}...", "漢".repeat(28), "👍🏽".repeat(28))
        );
        assert!(excerpt.width() <= PREVIEW_COLUMNS);
        let marks = "\u{301}".repeat(PREVIEW_BYTES);
        let text = format!("a{marks}hit a{marks}");
        let hit = 1 + PREVIEW_BYTES;
        assert_eq!(match_excerpt(&text, hit, hit + 3), "...hit ...");
        assert_eq!(match_excerpt(&text, 0, 1), "...");
    }
}

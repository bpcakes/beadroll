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
}

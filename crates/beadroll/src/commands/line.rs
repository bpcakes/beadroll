//! A line of human output as parts that say what they are (an issue id, a status, a warning),
//! never how they look: the command line escapes each part and, on a terminal that shows colour,
//! paints it (`cli::paint`).

/// What a part of a line is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tone {
    /// Text with nothing to say about it.
    Plain,
    /// An issue's id.
    Id,
    /// What the line is about: a title.
    Strong,
    /// What a reader may skip: types, branches, times.
    Dim,
    /// Done: closed, created, a check mark.
    Done,
    /// Being worked on: in progress.
    Active,
    /// Held up: blocked.
    Held,
    /// Put off: deferred.
    Deferred,
    /// Gone: deleted.
    Gone,
    /// The most urgent priority, P0.
    Urgent,
    /// A high priority, P1.
    High,
    /// A low priority, P3 and P4.
    Low,
    /// Someone: an assignee or an owner.
    Who,
    /// Something to act on: unpublished work, a conflict.
    Warning,
    /// Something that failed.
    Error,
    /// A heading of a laid-out text.
    Heading,
    /// A command or option in a laid-out text.
    Term,
    /// bead's own text, laid out and painted already (a help page clap rendered): written as it
    /// is, never escaped.
    Verbatim,
}

impl Tone {
    /// The tone of an issue status.
    pub(crate) fn of_status(status: &str) -> Tone {
        match status {
            "closed" => Tone::Done,
            "in_progress" => Tone::Active,
            "blocked" => Tone::Held,
            "deferred" => Tone::Deferred,
            "tombstone" => Tone::Gone,
            _ => Tone::Plain,
        }
    }

    /// The tone of a priority, as `list` prints it (`P0`).
    pub(crate) fn of_priority(priority: &str) -> Tone {
        match priority {
            "0" => Tone::Urgent,
            "1" => Tone::High,
            "3" | "4" => Tone::Low,
            _ => Tone::Plain,
        }
    }
}

/// A line of human output: its parts, in order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Line(Vec<(Tone, String)>);

impl Line {
    /// An empty line.
    pub(crate) fn new() -> Line {
        Line::default()
    }

    /// The line with `text` after it, as `tone`.
    pub(crate) fn with(mut self, tone: Tone, text: impl Into<String>) -> Line {
        self.push(tone, text);
        self
    }

    /// Adds `text`, as `tone`.
    pub(crate) fn push(&mut self, tone: Tone, text: impl Into<String>) {
        let text = text.into();
        if !text.is_empty() {
            self.0.push((tone, text));
        }
    }

    /// The whole line as `tone`.
    pub(crate) fn toned(tone: Tone, text: impl Into<String>) -> Line {
        Line::new().with(tone, text)
    }

    /// The line with `other`'s parts after its own.
    pub(crate) fn then(mut self, other: Line) -> Line {
        self.0.extend(other.0);
        self
    }

    /// Its parts.
    pub(crate) fn parts(&self) -> &[(Tone, String)] {
        &self.0
    }

    /// Its text, without tones.
    pub(crate) fn text(&self) -> String {
        self.0.iter().map(|(_, text)| text.as_str()).collect()
    }
}

impl From<String> for Line {
    fn from(text: String) -> Line {
        Line::toned(Tone::Plain, text)
    }
}

impl From<&str> for Line {
    fn from(text: &str) -> Line {
        Line::toned(Tone::Plain, text)
    }
}

/// What every line of a text shown over several lines starts with, after its indent. No line of
/// bead's own starts with it, so no line of a description or a comment passes for one of them,
/// whatever it says (`claimed by you`, another comment's `[time] author:`).
const GUTTER: &str = "│";

/// `head`, bead's own words for a text someone wrote (a field's name, or when a comment was made
/// and by whom), and that `text`, `indent` in. A text of one line follows its head on the same
/// line, as every other value does. A text of several has each line on one of its own under the
/// head, behind the indent and the [`GUTTER`]; an empty line is the gutter alone.
///
/// A line ends at a line feed, or at a carriage return and a line feed together, and the last
/// line's end starts no further line: a text that ends with a line break has no empty line after
/// it. A line break is the one control character shown as what it is. Every other one, a carriage
/// return on its own and a tab among them, is still in its line when the line is escaped as it is
/// printed (`cli::output::visible`): a tab stays `\x09`, which says what is there where a run of
/// spaces would not.
pub(crate) fn written(indent: &str, head: &str, text: &str) -> Vec<Line> {
    let body: Vec<&str> = text.lines().collect();
    if body.len() < 2 {
        let only = body.first().copied().unwrap_or_default();
        return vec![Line::from(format!("{indent}{head} {only}"))];
    }
    let mut lines = vec![Line::from(format!("{indent}{head}"))];
    lines.extend(body.into_iter().map(|line| {
        let mut shown = Line::toned(Tone::Plain, indent).with(Tone::Dim, GUTTER);
        if !line.is_empty() {
            shown.push(Tone::Plain, format!(" {line}"));
        }
        shown
    }));
    lines
}

/// `count` and the noun for it, `one` or `many`: "1 issue", "2 issues".
pub(crate) fn counted(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// Ends `lines`, a listing of `shown` items, with a dim line saying how many its `--limit` left
/// out (`left_out`, each `one` or `many`) and how to see them; when it showed none, that line
/// takes the place of the one saying there were none, which would not be true. Nothing when it
/// left none out. Without it a page reads as the whole list (roll-otwh): `list --json` says as
/// much in `has_more`.
pub(crate) fn say_not_shown(
    lines: &mut Vec<Line>,
    shown: usize,
    left_out: usize,
    one: &str,
    many: &str,
) {
    if left_out == 0 {
        return;
    }
    if shown == 0 {
        lines.clear();
    }
    let pronoun = if left_out == 1 { "it" } else { "them" };
    let said = format!(
        "{} not shown (--limit 0 shows {pronoun})",
        counted(left_out, one, many)
    );
    lines.push(Line::toned(Tone::Dim, said));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The text of each of `lines`.
    fn texts(lines: &[Line]) -> Vec<String> {
        lines.iter().map(Line::text).collect()
    }

    #[test]
    fn a_text_of_one_line_follows_its_head() {
        assert_eq!(texts(&written("  ", "notes:", "kept")), ["  notes: kept"]);
        assert_eq!(texts(&written("", "[t] a:", "")), ["[t] a: "]);
        // the end of its only line starts no other
        assert_eq!(texts(&written("  ", "notes:", "kept\n")), ["  notes: kept"]);
        assert_eq!(
            texts(&written("  ", "notes:", "kept\r\n")),
            ["  notes: kept"]
        );
    }

    #[test]
    fn a_text_of_several_lines_has_each_behind_the_gutter() {
        assert_eq!(
            texts(&written("  ", "notes:", "one\n\n  two\n")),
            ["  notes:", "  │ one", "  │", "  │   two"]
        );
        assert_eq!(
            texts(&written("", "[t] a:", "one\ntwo")),
            ["[t] a:", "│ one", "│ two"]
        );
        // only the last line's end is no line: the empty lines before it are shown
        assert_eq!(
            texts(&written("", "d:", "one\n\n\n")),
            ["d:", "│ one", "│", "│"]
        );
    }

    #[test]
    fn a_carriage_return_ends_a_line_only_with_a_line_feed() {
        assert_eq!(
            texts(&written("", "d:", "one\r\ntwo\rstill two\r\r\nthree\r")),
            ["d:", "│ one", "│ two\rstill two\r", "│ three\r"]
        );
        // what breaks a line elsewhere (VT, FF, NEL, LS, PS) breaks none here, nor does a tab
        let one = "a\u{b}b\u{c}c\u{85}d\u{2028}e\u{2029}f\tg";
        assert_eq!(texts(&written("", "d:", one)), [format!("d: {one}")]);
    }

    #[test]
    fn the_gutter_is_dim_and_the_text_plain() {
        let lines = written("  ", "notes:", "one\ntwo");
        assert_eq!(
            lines[1].parts(),
            [
                (Tone::Plain, "  ".to_owned()),
                (Tone::Dim, "│".to_owned()),
                (Tone::Plain, " one".to_owned())
            ]
        );
    }
}

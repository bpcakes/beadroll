use beadroll_core::event::status;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tone {
    Plain,
    Id,
    Strong,
    Dim,
    Done,
    Active,
    Held,
    Deferred,
    Gone,
    Urgent,
    High,
    Low,
    Who,
    Warning,
    Error,
    Heading,
    Term,
    Verbatim,
}

impl Tone {
    pub(crate) fn of_status(status: &str) -> Tone {
        match status {
            status::CLOSED => Tone::Done,
            status::IN_PROGRESS => Tone::Active,
            status::BLOCKED => Tone::Held,
            status::DEFERRED => Tone::Deferred,
            status::TOMBSTONE => Tone::Gone,
            _ => Tone::Plain,
        }
    }

    pub(crate) fn of_priority(priority: &str) -> Tone {
        match priority {
            "0" => Tone::Urgent,
            "1" => Tone::High,
            "3" | "4" => Tone::Low,
            _ => Tone::Plain,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Line(Vec<(Tone, String)>);

impl Line {
    pub(crate) fn new() -> Line {
        Line::default()
    }

    pub(crate) fn with(mut self, tone: Tone, text: impl Into<String>) -> Line {
        self.push(tone, text);
        self
    }

    pub(crate) fn push(&mut self, tone: Tone, text: impl Into<String>) {
        let text = text.into();
        if !text.is_empty() {
            self.0.push((tone, text));
        }
    }

    pub(crate) fn toned(tone: Tone, text: impl Into<String>) -> Line {
        Line::new().with(tone, text)
    }

    pub(crate) fn then(mut self, other: Line) -> Line {
        self.0.extend(other.0);
        self
    }

    pub(crate) fn parts(&self) -> &[(Tone, String)] {
        &self.0
    }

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

const GUTTER: &str = "│";

pub(super) fn write_text(lines: &mut Vec<Line>, indent: &str, head: &str, text: &str) {
    let mut body = text.lines();
    let first = body.next().unwrap_or_default();
    let Some(second) = body.next() else {
        lines.push(Line::from(format!("{indent}{head} {first}")));
        return;
    };
    lines.push(Line::from(format!("{indent}{head}")));
    for line in [first, second].into_iter().chain(body) {
        let mut shown = Line::toned(Tone::Plain, indent).with(Tone::Dim, GUTTER);
        if !line.is_empty() {
            shown.push(Tone::Plain, format!(" {line}"));
        }
        lines.push(shown);
    }
}

pub(crate) fn counted(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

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
    use crate::testing::texts;

    fn written(indent: &str, head: &str, text: &str) -> Vec<Line> {
        let mut lines = Vec::new();
        write_text(&mut lines, indent, head, text);
        lines
    }

    #[test]
    fn a_text_of_one_line_follows_its_head() {
        assert_eq!(texts(&written("  ", "notes:", "kept")), ["  notes: kept"]);
        assert_eq!(texts(&written("", "[t] a:", "")), ["[t] a: "]);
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

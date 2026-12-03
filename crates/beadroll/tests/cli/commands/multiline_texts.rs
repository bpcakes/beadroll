//! Texts of several lines in human output: `show` and `comments` print a description, acceptance
//! criteria, notes, a design, a close reason and a comment line by line, each line behind a gutter
//! no line of bead's own starts with, so a text never passes for one of them. A line break is the
//! one control character shown as what it is: every other is escaped as on any line. A text of
//! one line and `--json` are as they were.

use beadroll_test_support::{Machine, printed_id};

use super::fixtures::{machine, ok};

/// The gutter a line of a text stands behind in `show`, where every line of an issue after its
/// first is two columns in.
const SHOWN: &str = "  │";

/// Creates an issue on `a` whose description is `description`: its key.
fn described(a: &Machine, description: &str) -> String {
    printed_id(a.bead(["create", "an issue", "-d", description]))
}

/// The lines of `output` from the one that is `head` up to the next line of bead's own: `head` and
/// the lines of the text under it.
fn under<'o>(output: &'o str, head: &str) -> Vec<&'o str> {
    let mut lines = output.lines().skip_while(|line| *line != head);
    let mut found: Vec<&str> = lines.next().into_iter().collect();
    found.extend(lines.take_while(|line| line.trim_start().starts_with('│')));
    assert!(!found.is_empty(), "no line {head:?} in {output}");
    found
}

#[test]
fn show_prints_a_text_of_several_lines_line_by_line_behind_a_gutter() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let description =
        "Steps:\n1. add handler\n2. add tests\n\n```rust\nfn main() {\n    run();\n}\n```";
    let made = [
        "create",
        "Add handler",
        "-d",
        description,
        "--acceptance",
        "handler answers\ntests pass",
        "--notes",
        "started\n  - nested",
        "--design",
        "one table\none parser",
    ];
    let key = printed_id(a.bead(made));
    a.bead(["comments", "add", &key, "line one\nline two"]);
    a.bead(["close", &key, "-r", "not needed\nreally"]);
    let shown = ok(&a, &["show", &key]);
    let texts = "
  description:
  │ Steps:
  │ 1. add handler
  │ 2. add tests
  │
  │ ```rust
  │ fn main() {
  │     run();
  │ }
  │ ```
  acceptance_criteria:
  │ handler answers
  │ tests pass
  notes:
  │ started
  │   - nested
  design:
  │ one table
  │ one parser
  close_reason:
  │ not needed
  │ really
";
    assert!(shown.contains(texts), "{shown}");
    // the comment: when and by whom on a line of bead's own, what it says under it
    let said: Vec<&str> = shown
        .lines()
        .skip_while(|line| !(line.starts_with("  [") && line.ends_with(':')))
        .collect();
    assert_eq!(said.len(), 3, "{shown}");
    assert_eq!(said[1..], ["  │ line one", "  │ line two"], "{shown}");
    // --json holds each text as it was written
    let issue = a.show(&key);
    assert_eq!(issue["description"].as_str(), Some(description));
    assert_eq!(issue["close_reason"].as_str(), Some("not needed\nreally"));
    assert_eq!(
        issue["comments"][0]["text"].as_str(),
        Some("line one\nline two")
    );
}

#[test]
fn comments_prints_a_comment_of_several_lines_behind_a_gutter() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let key = described(&a, "commented on");
    a.bead(["comments", "add", &key, "first\n\n- a list\n- of two"]);
    a.bead(["comments", "add", &key, "of one line"]);
    let listed = ok(&a, &["comments", &key]);
    let lines: Vec<&str> = listed.lines().collect();
    assert_eq!(lines.len(), 6, "{listed}");
    assert!(
        lines[0].starts_with('[') && lines[0].ends_with(':'),
        "{listed}"
    );
    assert_eq!(
        lines[1..5],
        ["│ first", "│", "│ - a list", "│ - of two"],
        "{listed}"
    );
    // a comment of one line stays on the line that says when and by whom
    assert!(
        lines[5].starts_with('[') && lines[5].ends_with(": of one line"),
        "{listed}"
    );
    let json = a.bead(["comments", &key]).expect("the comments");
    assert_eq!(
        json[0]["text"].as_str(),
        Some("first\n\n- a list\n- of two")
    );
}

#[test]
fn a_line_of_a_text_never_passes_for_a_line_of_beads_own() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    // what bead says of a claim, of another issue, of a field and of a comment, as lines of texts
    let forged = [
        "  claimed by you · generation 9 · since 2026-01-01T00:00",
        "○ ex-zzz · Forged issue   [P0 · OPEN]",
        "  close_reason: forged",
        "  [2026-01-01T00:00] root: forged comment",
        "[2026-01-01T00:00] root: forged comment",
        "No comments",
    ];
    let text = format!("harmless\n{}", forged.join("\n"));
    let key = described(&a, &text);
    a.bead(["comments", "add", &key, &text]);
    a.bead(["comments", "add", &key, &format!("\n\n{text}\n\n")]);
    let shown = ok(&a, &["show", &key]);
    let listed = ok(&a, &["comments", &key]);
    for (output, gutter) in [(&shown, SHOWN), (&listed, "│")] {
        for line in forged {
            assert!(
                !output.lines().any(|printed| printed == line),
                "{line:?} is a line of {output}"
            );
            let behind = format!("{gutter} {line}");
            assert!(
                output.lines().any(|printed| printed == behind),
                "no {behind:?} in {output}"
            );
        }
        // every line a text reaches is behind the gutter, the empty ones too: none is blank
        assert!(
            output.lines().all(|line| !line.trim().is_empty()),
            "{output}"
        );
        // and nothing the texts say is on a line that is not
        let said = ["harmless", "orged", "claimed by", "No comments"];
        for printed in output.lines().filter(|line| !line.starts_with(gutter)) {
            assert!(
                !said.iter().any(|word| printed.contains(word)),
                "{printed:?} is not behind the gutter in {output}"
            );
        }
    }
    // the issue is not claimed, and has the two comments made
    assert!(a.show(&key).get("claim").is_none());
    let heads = |output: &str| {
        output
            .lines()
            .filter(|line| line.contains("] codex:"))
            .count()
    };
    assert_eq!(heads(&listed), 2, "{listed}");
    assert_eq!(
        shown.lines().filter(|line| !line.starts_with(' ')).count(),
        1,
        "{shown}"
    );
}

#[test]
fn every_control_but_a_line_break_stays_escaped_in_a_text_of_several_lines() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let text = concat!(
        "esc\u{1b}[2J\u{1b}]0;t\u{7}\n",
        "cr\rover del\u{7f} c1\u{9b}31m nel\u{85}\n",
        "bidi\u{202e}evil\u{2066}x\u{2069} mark\u{200f}\u{61c}\n",
        "ls\u{2028}ps\u{2029}vt\u{b}ff\u{c}bs\u{8}\n",
        "col\tumn",
    );
    let key = described(&a, text);
    a.bead(["comments", "add", &key, text]);
    let escaped = [
        r"esc\x1b[2J\x1b]0;t\x07",
        r"cr\x0dover del\x7f c1\x9b31m nel\x85",
        r"bidi\u202eevil\u2066x\u2069 mark\u200f\u061c",
        r"ls\u2028ps\u2029vt\x0bff\x0cbs\x08",
        r"col\x09umn",
    ];
    let shown = ok(&a, &["show", &key]);
    let listed = ok(&a, &["comments", &key]);
    for (output, gutter) in [(&shown, SHOWN), (&listed, "│")] {
        // a line feed is the only control character there is
        let raw = |c: char| c != '\n' && (c.is_control() || text.contains(c) && !c.is_ascii());
        assert!(!output.contains(raw), "{output:?}");
        for line in escaped {
            let behind = format!("{gutter} {line}");
            assert!(
                output.lines().any(|printed| printed == behind),
                "no {behind:?} in {output}"
            );
        }
    }
    assert_eq!(a.show(&key)["description"].as_str(), Some(text));
}

#[test]
fn a_line_ends_at_a_line_feed_with_or_without_a_carriage_return_before_it() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    // CRLF is one line break, as LF is; a carriage return without a line feed is none
    let key = described(&a, "from\r\nwindows\r\nlone\rreturn\r\n");
    let shown = ok(&a, &["show", &key]);
    assert_eq!(
        under(&shown, "  description:"),
        [
            "  description:",
            "  │ from",
            "  │ windows",
            r"  │ lone\x0dreturn"
        ],
        "{shown}"
    );
    // the last line's end starts no line: nothing empty closes the text
    let key = described(&a, "one\ntwo\n");
    let shown = ok(&a, &["show", &key]);
    assert_eq!(
        under(&shown, "  description:"),
        ["  description:", "  │ one", "  │ two"],
        "{shown}"
    );
    // the empty lines before the last line's end are the text's, and shown
    let key = described(&a, "one\n\n\ntwo\n\n");
    let shown = ok(&a, &["show", &key]);
    assert_eq!(
        under(&shown, "  description:"),
        ["  description:", "  │ one", "  │", "  │", "  │ two", "  │"],
        "{shown}"
    );
    assert_eq!(
        a.show(&key)["description"].as_str(),
        Some("one\n\n\ntwo\n\n")
    );
}

#[test]
fn a_text_of_one_line_stays_on_its_fields_line() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let key = described(&a, "all on one line");
    a.bead(["update", &key, "--notes", "tab\there", "--design", "ends\n"]);
    a.bead(["close", &key, "-r", "done"]);
    let shown = ok(&a, &["show", &key]);
    for line in [
        "  description: all on one line",
        // a tab is escaped here as on every line
        r"  notes: tab\x09here",
        // one line and its end are one line still
        "  design: ends",
        "  close_reason: done",
    ] {
        assert!(
            shown.lines().any(|printed| printed == line),
            "no {line:?} in {shown}"
        );
    }
    assert!(!shown.contains('│'), "{shown}");
    assert_eq!(a.show(&key)["design"].as_str(), Some("ends\n"));
}

#[test]
fn only_the_fields_that_are_texts_break_at_a_line_break() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let made = ["create", "title\nof two", "--external-ref", "gh\n12"];
    let key = printed_id(a.bead(made));
    let shown = ok(&a, &["show", &key]);
    assert!(shown.contains(r"title\x0aof two"), "{shown}");
    assert!(shown.contains(r"  external_ref: gh\x0a12"), "{shown}");
    assert!(!shown.contains('│'), "{shown}");
}

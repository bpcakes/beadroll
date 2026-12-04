//! Whitespace and line boundaries in git's output, and names quoted as git quotes them.

/// `name` quoted as git quotes a path (C style, as with `core.quotePath`): in double quotes, with
/// `"`, `\`, control characters and every byte past ASCII escaped. The text is ASCII whatever
/// `name` holds, and git's unquoting gives back `name` byte for byte.
pub(crate) fn c_quoted(name: &[u8]) -> String {
    let mut quoted = String::with_capacity(name.len() + 2);
    quoted.push('"');
    for &byte in name {
        let escape = match byte {
            b'"' => '"',
            b'\\' => '\\',
            0x07 => 'a',
            0x08 => 'b',
            b'\t' => 't',
            b'\n' => 'n',
            0x0B => 'v',
            0x0C => 'f',
            b'\r' => 'r',
            b' '..=b'~' => {
                quoted.push(char::from(byte));
                continue;
            }
            _ => {
                quoted.push('\\');
                for shift in [6, 3, 0] {
                    quoted.push(char::from(b'0' + ((byte >> shift) & 7)));
                }
                continue;
            }
        };
        quoted.push('\\');
        quoted.push(escape);
    }
    quoted.push('"');
    quoted
}

/// Bytes without the ASCII whitespace at either end.
pub(crate) fn strip_ascii(data: &[u8]) -> &[u8] {
    let space = |b: &u8| matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0B | 0x0C);
    let start = data.iter().position(|b| !space(b)).unwrap_or(data.len());
    let end = data
        .iter()
        .rposition(|b| !space(b))
        .map_or(start, |at| at + 1);
    data.get(start..end).unwrap_or_default()
}

/// Whether `c` is Unicode whitespace or one of the separators U+001C to U+001F: what Python's
/// `str.strip()` takes away, as `strip` and `url`'s byte stripping do. beadroll-core has the same
/// rule for its own text (`text::is_space`); the git crate cannot depend on core.
pub(crate) fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// Text without whitespace at either end ([`is_space`]).
pub(crate) fn strip(text: &str) -> &str {
    text.trim_matches(is_space)
}

/// Lines split at `\n`, `\r`, `\r\n`, `\x0b`, `\x0c`, `\x1c`-`\x1e`, `\x85`, U+2028 and
/// U+2029, without the separators. A final separator does not add an empty line.
pub(crate) fn split_lines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let breaks = matches!(
            c,
            '\n' | '\r'
                | '\u{0b}'
                | '\u{0c}'
                | '\u{1c}'
                | '\u{1d}'
                | '\u{1e}'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        );
        if !breaks {
            continue;
        }
        lines.push(&text[start..at]);
        start = at + c.len_utf8();
        if c == '\r' && chars.peek().is_some_and(|(_, next)| *next == '\n') {
            chars.next();
            start += 1;
        }
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_split_at_unicode_boundaries() {
        assert_eq!(
            split_lines("a\r\nb\rc\n\nd\u{2028}e\n"),
            ["a", "b", "c", "", "d", "e"]
        );
        assert_eq!(split_lines(""), Vec::<&str>::new());
        assert_eq!(split_lines("x"), ["x"]);
    }

    #[test]
    fn a_quoted_name_is_ascii_and_escapes_what_git_escapes() {
        assert_eq!(c_quoted(b"events/a/1.jsonl"), "\"events/a/1.jsonl\"");
        assert_eq!(
            c_quoted(b"\"q\\\x07\x08\t\n\x0b\x0c\r\x01\x7f\xc3\xa9\xff"),
            "\"\\\"q\\\\\\a\\b\\t\\n\\v\\f\\r\\001\\177\\303\\251\\377\""
        );
    }

    #[test]
    fn strips_handle_ascii_and_unicode_whitespace() {
        assert_eq!(strip_ascii(b"\x0b\x0c x\t\n"), b"x");
        assert_eq!(strip("\u{1c}\u{a0} x \u{3000}"), "x");
    }
}

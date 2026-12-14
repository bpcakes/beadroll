use std::ops::Range;

pub(crate) fn trim_bytes(mut data: &[u8], blank: impl Fn(u8) -> bool) -> &[u8] {
    while let [first, rest @ ..] = data
        && blank(*first)
    {
        data = rest;
    }
    while let [rest @ .., last] = data
        && blank(*last)
    {
        data = rest;
    }
    data
}

pub(crate) fn strip_ascii(data: &[u8]) -> &[u8] {
    trim_bytes(data, |b| b.is_ascii_whitespace() || b == 0x0b)
}

pub(crate) fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

pub(crate) fn strip(text: &str) -> &str {
    text.trim_matches(is_space)
}

fn line_ranges(data: &[u8]) -> impl Iterator<Item = Range<usize>> {
    let mut at = 0;
    std::iter::from_fn(move || {
        let start = at;
        while at < data.len() {
            let width = match &data[at..] {
                [b'\r', b'\n', ..] => 2,
                [b'\n' | b'\r' | 0x0b | 0x0c | 0x1c..=0x1e, ..] => 1,
                [0xc2, 0x85, ..] => 2,
                [0xe2, 0x80, 0xa8 | 0xa9, ..] => 3,
                _ => {
                    at += 1;
                    continue;
                }
            };
            let end = at;
            at += width;
            return Some(start..end);
        }
        (start < at).then_some(start..at)
    })
}

pub(crate) fn split_lines(text: &str) -> impl Iterator<Item = &str> {
    line_ranges(text.as_bytes()).map(|range| &text[range])
}

pub(crate) fn byte_lines(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    line_ranges(data).map(|range| &data[range])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_split_at_unicode_boundaries() {
        assert_eq!(
            split_lines("a\r\nb\rc\n\nd\u{2028}e\n").collect::<Vec<_>>(),
            ["a", "b", "c", "", "d", "e"]
        );
        assert_eq!(split_lines("").next(), None);
        assert!(split_lines("x").eq(["x"]));
    }

    #[test]
    fn text_and_byte_lines_agree_on_all_separators_and_keep_empty_lines() {
        let input = "前\r\n\n\r\u{b}\u{c}\u{1c}\u{1d}\u{1e}\u{85}\u{2028}\u{2029}後\u{1f}";
        let expected = ["前", "", "", "", "", "", "", "", "", "", "", "後\u{1f}"];
        assert!(split_lines(input).eq(expected));
        assert!(byte_lines(input.as_bytes()).eq(expected.map(str::as_bytes)));
        assert!(byte_lines(b"\xff\xc2\x85\x80\xe2\x80\xa8\xc2").eq([
            &b"\xff"[..],
            b"\x80",
            b"\xc2"
        ]));
    }

    #[test]
    fn strips_handle_ascii_and_unicode_whitespace() {
        assert_eq!(strip_ascii(b"\x0b\x0c x\t\n"), b"x");
        assert_eq!(strip("\u{1c}\u{a0} x \u{3000}"), "x");
    }
}

pub fn uncoloured(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("\u{1b}[") {
        out.push_str(&rest[..at]);
        let after = &rest[at + 2..];
        let end = after
            .find(|c: char| !(c.is_ascii_digit() || c == ';'))
            .unwrap_or(after.len());
        assert!(
            after[end..].starts_with('m'),
            "not a colour code: {:?}",
            rest.chars().take(100).collect::<String>()
        );
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

pub fn head(text: &str, count: usize) -> &str {
    match text.char_indices().nth(count) {
        Some((at, _)) => &text[..at],
        None => text,
    }
}

pub fn tail(text: &str, count: usize) -> &str {
    match text.char_indices().rev().nth(count) {
        Some((at, ch)) => &text[at + ch.len_utf8()..],
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::{head, tail};

    #[test]
    fn diagnostic_excerpts_count_characters_and_saturate_at_the_whole_input() {
        for (n, start, end) in [
            (0, "", ""),
            (1, "é", "a"),
            (2, "é🙂", "🙂a"),
            (3, "é🙂a", "é🙂a"),
            (4, "é🙂a", "é🙂a"),
        ] {
            assert_eq!(head("é🙂a", n), start);
            assert_eq!(tail("é🙂a", n), end);
        }
        assert_eq!(head("", 1), "");
        assert_eq!(tail("", 1), "");
    }
}

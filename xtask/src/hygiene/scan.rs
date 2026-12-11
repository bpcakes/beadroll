use std::ops::Range;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TokenKind {
    Code,
    Comment,
    String { content: Range<usize> },
    Char,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Token {
    pub(crate) kind: TokenKind,
    pub(crate) range: Range<usize>,
}

pub(crate) struct Scanner<'a> {
    source: &'a str,
    at: usize,
    pending: Option<Token>,
}

pub(crate) fn scan(source: &str) -> Scanner<'_> {
    Scanner {
        source,
        at: 0,
        pending: None,
    }
}

pub(crate) fn code_only(source: &str) -> String {
    let mut bytes = source.as_bytes().to_vec();
    for token in scan(source) {
        if token.kind == TokenKind::Code {
            continue;
        }
        for byte in &mut bytes[token.range] {
            if *byte != b'\n' {
                *byte = b' ';
            }
        }
    }
    String::from_utf8(bytes).expect("masking non-code tokens with spaces preserves UTF-8")
}

impl Iterator for Scanner<'_> {
    type Item = Token;

    fn next(&mut self) -> Option<Token> {
        if let Some(token) = self.pending.take() {
            return Some(token);
        }
        let bytes = self.source.as_bytes();
        if self.at >= bytes.len() {
            return None;
        }
        if let Some((kind, end)) = next_non_code(self.source, self.at) {
            let start = self.at;
            self.at = end;
            return Some(Token {
                kind,
                range: start..end,
            });
        }
        let start = self.at;
        while self.at < bytes.len() {
            if let Some((kind, end)) = next_non_code(self.source, self.at) {
                let code_end = self.at;
                self.at = end;
                self.pending = Some(Token {
                    kind,
                    range: code_end..end,
                });
                return Some(Token {
                    kind: TokenKind::Code,
                    range: start..code_end,
                });
            }
            if bytes[self.at] == b'}' {
                self.at += 1;
                return Some(Token {
                    kind: TokenKind::Code,
                    range: start..self.at,
                });
            }
            self.at += self.source[self.at..]
                .chars()
                .next()
                .map_or(1, char::len_utf8);
        }
        Some(Token {
            kind: TokenKind::Code,
            range: start..bytes.len(),
        })
    }
}

fn next_non_code(source: &str, at: usize) -> Option<(TokenKind, usize)> {
    let bytes = source.as_bytes();
    let byte = *bytes.get(at)?;
    let next = bytes.get(at + 1).copied();
    if byte == b'/' && next == Some(b'/') {
        return Some((TokenKind::Comment, line_comment_end(bytes, at)));
    }
    if byte == b'/' && next == Some(b'*') {
        return Some((TokenKind::Comment, block_comment_end(bytes, at)));
    }
    if let Some((end, content)) = raw_string_at(bytes, at) {
        return Some((TokenKind::String { content }, end));
    }
    if let Some((end, content)) = quoted_string_at(source, at) {
        return Some((TokenKind::String { content }, end));
    }
    if let Some(end) = char_literal_at(source, at) {
        return Some((TokenKind::Char, end));
    }
    None
}

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn preceded_by_word(bytes: &[u8], at: usize) -> bool {
    at.checked_sub(1)
        .is_some_and(|before| is_word(bytes[before]))
}

fn line_comment_end(bytes: &[u8], at: usize) -> usize {
    match bytes[at..].iter().position(|b| *b == b'\n') {
        Some(offset) => at + offset,
        None => bytes.len(),
    }
}

fn block_comment_end(bytes: &[u8], mut at: usize) -> usize {
    let mut depth = 0usize;
    while at < bytes.len() {
        if bytes[at..].starts_with(b"/*") {
            depth += 1;
            at += 2;
        } else if bytes[at..].starts_with(b"*/") {
            depth -= 1;
            at += 2;
            if depth == 0 {
                break;
            }
        } else {
            at += 1;
        }
    }
    at
}

fn raw_string_at(bytes: &[u8], at: usize) -> Option<(usize, Range<usize>)> {
    if preceded_by_word(bytes, at) {
        return None;
    }
    let r_at = match *bytes.get(at)? {
        b'r' => at,
        b'b' | b'c' if bytes.get(at + 1) == Some(&b'r') => at + 1,
        _ => return None,
    };
    let hashes = bytes[r_at + 1..].iter().take_while(|b| **b == b'#').count();
    if bytes.get(r_at + 1 + hashes) != Some(&b'"') {
        return None;
    }
    let content_start = r_at + 2 + hashes;
    let mut i = content_start;
    while i < bytes.len() {
        if bytes[i] == b'"'
            && bytes
                .get(i + 1..i + 1 + hashes)
                .is_some_and(|rest| rest.iter().all(|b| *b == b'#'))
        {
            return Some((i + 1 + hashes, content_start..i));
        }
        i += 1;
    }
    Some((bytes.len(), content_start..bytes.len()))
}

fn quoted_string_at(source: &str, at: usize) -> Option<(usize, Range<usize>)> {
    let bytes = source.as_bytes();
    let quote_at = match *bytes.get(at)? {
        b'"' => at,
        b'b' | b'c' if !preceded_by_word(bytes, at) && bytes.get(at + 1) == Some(&b'"') => at + 1,
        _ => return None,
    };
    let content_start = quote_at + 1;
    let mut i = content_start;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            let escaped = source[i + 1..].chars().next().map_or(0, char::len_utf8);
            i += 1 + escaped;
            continue;
        }
        if bytes[i] == b'"' {
            return Some((i + 1, content_start..i));
        }
        i += source[i..].chars().next().map_or(1, char::len_utf8);
    }
    Some((bytes.len(), content_start..bytes.len()))
}

fn char_literal_at(source: &str, at: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    let quote_at = match *bytes.get(at)? {
        b'\'' => at,
        b'b' if !preceded_by_word(bytes, at) && bytes.get(at + 1) == Some(&b'\'') => at + 1,
        _ => return None,
    };
    let next = *bytes.get(quote_at + 1)?;
    if next == b'\\' {
        let escaped = source[quote_at + 2..]
            .chars()
            .next()
            .map_or(0, char::len_utf8);
        let search_from = quote_at + 2 + escaped;
        let offset = bytes[search_from..]
            .iter()
            .position(|b| matches!(b, b'\'' | b'\n'))?;
        return (bytes[search_from + offset] == b'\'').then_some(search_from + offset + 1);
    }
    let ch = source[quote_at + 1..].chars().next()?;
    if ch == '\n' || ch == '\r' {
        return None;
    }
    let after = quote_at + 1 + ch.len_utf8();
    (bytes.get(after) == Some(&b'\'')).then_some(after + 1)
}

#[test]
fn scanner_separates_code_comments_strings_and_chars() {
    let source = concat!(
        "fn f<'a>(r#type: &'a str) {\n",
        "    // \"ignored\"\n",
        "    /* nested /* { */ \"ignored\" */\n",
        "    let _ = (\"plain\", r#\"raw {\"#, br##\"bytes }\"##, c\"cstr\");\n",
        "    let _ = ('{', '\\'', '\\u{7b}', '\\x7b', 'é', b'{', b'\\'');\n",
        "}\n",
    );
    let tokens: Vec<Token> = scan(source).collect();
    let literals: Vec<&str> = tokens
        .iter()
        .filter_map(|token| match &token.kind {
            TokenKind::String { content } => Some(&source[content.clone()]),
            _ => None,
        })
        .collect();
    assert_eq!(literals, ["plain", "raw {", "bytes }", "cstr"]);
    let code: String = tokens
        .iter()
        .filter(|token| token.kind == TokenKind::Code)
        .map(|token| &source[token.range.clone()])
        .collect();
    assert!(code.contains("fn f<'a>(r#type: &'a str)"));
    assert!(!code.contains("ignored"));
    assert_eq!(code.matches('{').count(), 1);
    assert_eq!(code.matches('}').count(), 1);

    let lazy = "{ let _ = \"a\"; } trailing_after_brace";
    let mut scanner = scan(lazy);
    let mut seen_close = false;
    for token in &mut scanner {
        if token.kind == TokenKind::Code && lazy[token.range].ends_with('}') {
            seen_close = true;
            break;
        }
    }
    assert!(seen_close);
    assert_eq!(scanner.at, lazy.find('}').unwrap() + 1);

    let masked = code_only(source);
    assert_eq!(masked.len(), source.len());
    assert_eq!(masked.matches('\n').count(), source.matches('\n').count());
    assert!(!masked.contains("ignored"));
    assert!(!masked.contains("plain"));
    assert!(!masked.contains("raw {"));
}

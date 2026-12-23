use std::collections::BTreeSet;
use std::ops::Range;
use std::sync::LazyLock;

use super::scan::{TokenKind, code_only, scan};

static TEST_ONLY: LazyLock<BTreeSet<String>> = LazyLock::new(|| {
    (super::rust_sources().iter())
        .flat_map(|(name, text)| test_modules(name, text))
        .collect()
});

/// Whether `name` holds a module declared under `#[cfg(test)]`, or one below such a module.
pub(super) fn is_test_only(name: &str) -> bool {
    under_one_of(&TEST_ONLY, name)
}

fn under_one_of(modules: &BTreeSet<String>, name: &str) -> bool {
    let path = name.strip_suffix(".rs").unwrap_or(name);
    let ends = path.match_indices('/').map(|(at, _)| at);
    ends.chain([path.len()])
        .any(|end| modules.contains(&path[..end]))
}

fn test_modules(name: &str, text: &str) -> Vec<String> {
    let Some(path) = name.strip_suffix(".rs") else {
        return Vec::new();
    };
    let folder = match path.rsplit_once('/') {
        Some((folder, "lib" | "main")) => folder,
        _ => path,
    };
    let declared = regex!(r"#\[cfg\(test\)\]\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;");
    (declared.captures_iter(&code_only(text)))
        .map(|module| format!("{folder}/{}", &module[1]))
        .collect()
}

/// The code of `text` without comments, literals and items under `#[cfg(test)]`, each byte kept
/// at its place.
pub(super) fn product_code(text: &str) -> String {
    let code = code_only(text);
    let tests = test_items(&code);
    without(code, tests)
}

/// `product_code` with its literals.
pub(super) fn product_source(text: &str) -> String {
    let comments = (scan(text))
        .filter(|token| token.kind == TokenKind::Comment)
        .map(|token| token.range);
    let left_out = comments.chain(test_items(&code_only(text))).collect();
    without(text.to_owned(), left_out)
}

fn without(text: String, left_out: Vec<Range<usize>>) -> String {
    let mut bytes = text.into_bytes();
    for byte in left_out.into_iter().flatten() {
        if bytes[byte] != b'\n' {
            bytes[byte] = b' ';
        }
    }
    String::from_utf8(bytes).expect("masking whole items with spaces preserves UTF-8")
}

fn test_items(code: &str) -> Vec<Range<usize>> {
    let attribute = regex!(r"#\[cfg\(test\)\]");
    let mut items = Vec::new();
    let mut cursor = 0;
    while let Some(found) = attribute.find(&code[cursor..]) {
        let end = item_end(code, cursor + found.end());
        items.push(cursor + found.start()..end);
        cursor = end;
    }
    items
}

fn item_end(code: &str, start: usize) -> usize {
    let bytes = code.as_bytes();
    let keyword = regex!(
        r"^\s*(?:#\[[^\]]*\]\s*)*(?:pub\b|fn\b|use\b|mod\b|impl\b|struct\b|enum\b|const\b|static\b|type\b|trait\b|unsafe\b|async\b|macro_rules\b|thread_local\b)"
    );
    let listed = !keyword.is_match(&code[start..]);
    let mut depth = 0usize;
    for (at, byte) in bytes.iter().enumerate().skip(start) {
        match byte {
            b'{' | b'(' | b'[' => depth += 1,
            b'}' | b')' | b']' if depth == 0 => return at,
            b'}' if depth == 1 => {
                let after = code[at + 1..].trim_start();
                let rest = code.len() - after.len();
                return if after.starts_with(';') {
                    rest + 1
                } else {
                    at + 1
                };
            }
            b'}' | b')' | b']' => depth -= 1,
            b';' if depth == 0 => return at + 1,
            b',' if depth == 0 && listed => return at + 1,
            _ => {}
        }
    }
    code.len()
}

pub(super) fn block_end(text: &str, open: usize) -> usize {
    let mut depth = 0usize;
    for token in scan(&text[open..]) {
        if token.kind != TokenKind::Code {
            continue;
        }
        for (offset, byte) in text[open + token.range.start..open + token.range.end]
            .bytes()
            .enumerate()
        {
            match byte {
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return open + token.range.start + offset + 1;
                    }
                }
                _ => {}
            }
        }
    }
    text.len()
}

#[test]
fn test_modules_are_known_by_their_declaration_and_not_by_their_name() {
    let link = "#[cfg(test)]\nmod cancellation;\nmod tests_sneaky;\n// #[cfg(test)] mod fake;\n\
                #[cfg(test)]\npub(crate) mod tests_support;\nmod fetch;\n";
    let modules: BTreeSet<String> = [("src/link.rs", link), ("src/lib.rs", "#[cfg(test)] mod t;")]
        .into_iter()
        .flat_map(|(name, text)| test_modules(name, text))
        .collect();
    assert_eq!(
        modules.iter().map(String::as_str).collect::<Vec<_>>(),
        ["src/link/cancellation", "src/link/tests_support", "src/t"]
    );
    for test in [
        "src/link/cancellation.rs",
        "src/link/tests_support/a/b.rs",
        "src/t.rs",
    ] {
        assert!(under_one_of(&modules, test), "{test}");
    }
    for product in [
        "src/link.rs",
        "src/link/tests_sneaky.rs",
        "src/link/cancellation_x.rs",
    ] {
        assert!(!under_one_of(&modules, product), "{product}");
    }
}

#[test]
fn only_what_cfg_test_covers_is_left_out_of_the_product_code() {
    let text = "#[cfg(test)]\nuse a::{T1, T2};\nuse a::P1;\n\
                #[cfg(test)]\n#[derive(Debug)]\npub(crate) struct T3<A, B> { a: A }\nstruct P2 {\n\
                    #[cfg(test)]\n    t4: Vec<(u8, u8)>,\n    p3: u8,\n    #[cfg(test)]\n    t5: u8\n}\n\
                #[cfg(test)]\nconst T6: [u8; 2] = [0; 2];\nfn p4() {\n    #[cfg(test)]\n    t7(1, 2);\n    p5();\n}\n\
                #[cfg(test)]\nimpl P2 { fn t8() { \"}\"; } }\nfn p6() { \"#[cfg(test)]\"; p7() }\n\
                #[cfg(test)]\nmod t9 { fn t10() {} }\nfn p8() {}\n";
    let code = product_code(text);
    assert_eq!(code.len(), text.len());
    assert_eq!(code.lines().count(), text.lines().count());
    let names = regex!(r"(?i)\b[tp]\d+\b");
    let kept: Vec<&str> = names.find_iter(&code).map(|name| name.as_str()).collect();
    assert_eq!(kept, ["P1", "P2", "p3", "p4", "p5", "p6", "p7", "p8"]);

    let source = product_source("f(\"p1\"); // p2\n#[cfg(test)]\nfn t() { \"p3\" }\ng(\"p4\");\n");
    let kept: Vec<&str> = names.find_iter(&source).map(|name| name.as_str()).collect();
    assert_eq!(kept, ["p1", "p4"]);
}

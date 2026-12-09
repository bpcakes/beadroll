use super::scan::code_only;

const ACCEPTED: [(&str, &str); 2] = [
    ("crates/beadroll-git/src/runner.rs", "unsafe_code"),
    (
        "crates/beadroll/tests/cli/sweep.rs",
        "clippy::module_inception",
    ),
];

const UNSAFE_FILES: [&str; 3] = [
    "crates/beadroll/src/sys.rs",
    "crates/beadroll-git/src/runner.rs",
    "xtask/src/timing/heap.rs",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum AttrKind {
    Inner,
    Outer,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScopePosition {
    FileRoot,
    Inline,
}

fn skip_ws(bytes: &[u8], mut at: usize) -> usize {
    while at < bytes.len() && bytes[at].is_ascii_whitespace() {
        at += 1;
    }
    at
}

fn matching_close(bytes: &[u8], open: usize, open_ch: u8, close_ch: u8) -> usize {
    let mut depth = 0usize;
    let mut at = open;
    while at < bytes.len() {
        if bytes[at] == open_ch {
            depth += 1;
        } else if bytes[at] == close_ch {
            depth -= 1;
            if depth == 0 {
                return at;
            }
        }
        at += 1;
    }
    bytes.len()
}

fn split_top_level(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, byte) in text.bytes().enumerate() {
        match byte {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                parts.push(&text[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push(&text[start..]);
    parts
}

fn has_top_level_equals(text: &str) -> bool {
    let mut depth = 0usize;
    for byte in text.bytes() {
        match byte {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b'=' if depth == 0 => return true,
            _ => {}
        }
    }
    false
}

fn parse_call(item: &str) -> Option<(String, &str)> {
    let mut depth = 0usize;
    for (idx, byte) in item.bytes().enumerate() {
        match byte {
            b'=' if depth == 0 => return None,
            b'(' if depth == 0 => {
                let close = matching_close(item.as_bytes(), idx, b'(', b')');
                let head: String = item[..idx].chars().filter(|c| !c.is_whitespace()).collect();
                let args = &item[idx + 1..close];
                return Some((head, args));
            }
            b'[' | b'{' => depth += 1,
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    None
}

fn is_head(head: &str, target: &str) -> bool {
    head == target || head.ends_with(&format!("::{target}"))
}

fn contains_exemption(item: &str) -> bool {
    let Some((head, args)) = parse_call(item.trim()) else {
        return false;
    };
    if is_head(&head, "allow") || is_head(&head, "expect") {
        return true;
    }
    if is_head(&head, "cfg_attr") {
        return split_top_level(args)
            .into_iter()
            .skip(1)
            .any(contains_exemption);
    }
    false
}

fn item_is_unaccepted(name: &str, kind: AttrKind, position: ScopePosition, item: &str) -> bool {
    let Some((head, args)) = parse_call(item.trim()) else {
        return false;
    };
    if is_head(&head, "expect") {
        return true;
    }
    if is_head(&head, "cfg_attr") {
        return split_top_level(args)
            .into_iter()
            .skip(1)
            .any(contains_exemption);
    }
    if !is_head(&head, "allow") {
        return false;
    }
    let mut lints = Vec::new();
    for arg in split_top_level(args) {
        let arg = arg.trim();
        if arg.is_empty() || has_top_level_equals(arg) {
            continue;
        }
        let lint: String = arg.chars().filter(|c| !c.is_whitespace()).collect();
        if !lint.is_empty() {
            lints.push(lint);
        }
    }
    if lints.is_empty() {
        return true;
    }
    if lints.iter().any(|lint| lint == "unsafe_code") && !UNSAFE_FILES.contains(&name) {
        return true;
    }
    match (kind, position) {
        (AttrKind::Inner, ScopePosition::FileRoot) => false,
        (AttrKind::Inner, ScopePosition::Inline) => true,
        (AttrKind::Outer, _) => lints
            .iter()
            .any(|lint| !ACCEPTED.contains(&(name, lint.as_str()))),
    }
}

fn unaccepted(name: &str, text: &str) -> Vec<String> {
    let code = code_only(text);
    let bytes = code.as_bytes();
    let mut found = Vec::new();
    let mut position = ScopePosition::FileRoot;
    let mut cursor = 0usize;
    while cursor < bytes.len() {
        cursor = skip_ws(bytes, cursor);
        if cursor >= bytes.len() {
            break;
        }
        if bytes[cursor] == b'#' {
            let after_hash = skip_ws(bytes, cursor + 1);
            let (kind, bracket) = if bytes.get(after_hash) == Some(&b'!') {
                (AttrKind::Inner, skip_ws(bytes, after_hash + 1))
            } else {
                (AttrKind::Outer, after_hash)
            };
            if bytes.get(bracket) == Some(&b'[') {
                let close = matching_close(bytes, bracket, b'[', b']');
                let body = &code[bracket + 1..close];
                if split_top_level(body)
                    .into_iter()
                    .any(|item| item_is_unaccepted(name, kind, position, item))
                {
                    let line = code[..cursor].matches('\n').count() + 1;
                    found.push(format!("{name}:{line}"));
                }
                if kind == AttrKind::Outer {
                    position = ScopePosition::Inline;
                }
                cursor = (close + 1).min(bytes.len());
                continue;
            }
        }
        position = ScopePosition::Inline;
        cursor += 1;
    }
    found
}

#[test]
fn exemptions_sit_at_a_crate_or_module_root() {
    let found: Vec<String> = (super::rust_sources().iter())
        .flat_map(|(name, text)| unaccepted(name, text))
        .collect();
    assert!(
        found.is_empty(),
        "item-level exemptions:\n{}",
        found.join("\n")
    );
}

#[test]
fn item_level_multi_lint_cfg_attr_and_inline_inner_exemptions_are_found() {
    let attribute = |inner: &str, body: &str| format!("{}{inner}[{body}]", '#');
    let item = format!(
        "fn a() {{}}\n    {}",
        attribute("", "allow(\n    clippy::too_many_lines,\n)")
    );
    assert_eq!(unaccepted("x.rs", &item), ["x.rs:2"]);
    assert!(
        unaccepted(
            "x.rs",
            &attribute("!", "allow(clippy::too_many_lines, reason = \"ok\")")
        )
        .is_empty()
    );

    let (runner, unsafe_lint) = ACCEPTED[0];
    assert!(
        unaccepted(
            runner,
            &attribute("", &format!("allow({unsafe_lint}, reason = \"audited\")"))
        )
        .is_empty()
    );
    assert_eq!(
        unaccepted(
            runner,
            &attribute("", &format!("allow({unsafe_lint}, dead_code)"))
        ),
        [format!("{runner}:1")]
    );
    assert_eq!(
        unaccepted(runner, &attribute("", "allow(dead_code)")),
        [format!("{runner}:1")]
    );
    assert_eq!(
        unaccepted("x.rs", &attribute("!", &format!("allow({unsafe_lint})"))),
        ["x.rs:1"]
    );
    assert!(
        unaccepted(
            UNSAFE_FILES[0],
            &attribute("!", &format!("allow({unsafe_lint})"))
        )
        .is_empty()
    );

    let inline_inner = format!(
        "mod sub {{\n    {}\n}}\nfn f() {{ {} }}\n",
        attribute("!", "allow(dead_code)"),
        attribute("!", "allow(unused_variables)")
    );
    assert_eq!(unaccepted("x.rs", &inline_inner), ["x.rs:2", "x.rs:4"]);

    let cfg_wrapped = format!(
        "{}\n{}\n{}\n{}\n",
        attribute("", "cfg_attr(unix, allow(dead_code))"),
        attribute("!", "cfg_attr(test, expect(dead_code))"),
        attribute("", "cfg_attr(unix, cfg_attr(test, allow(unsafe_code)))"),
        attribute("", "cfg_attr(target_os = \"macos\", ignore = \"reason\")"),
    );
    assert_eq!(
        unaccepted(runner, &cfg_wrapped),
        [
            format!("{runner}:1"),
            format!("{runner}:2"),
            format!("{runner}:3"),
        ]
    );

    let expected_attr = format!(
        "{}\n{}\n",
        attribute("!", "expect(dead_code)"),
        attribute("", "expect(dead_code)"),
    );
    assert_eq!(unaccepted("x.rs", &expected_attr), ["x.rs:1", "x.rs:2"]);

    let comments_and_strings = format!(
        "// {}\nlet _ = \"{}\";\n",
        attribute("", "allow(dead_code)"),
        attribute("!", "allow(dead_code)"),
    );
    assert!(unaccepted("x.rs", &comments_and_strings).is_empty());
}

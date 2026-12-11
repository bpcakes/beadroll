use regex_lite::Regex;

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

fn closing_bracket(bytes: &[u8], open: usize) -> usize {
    let mut depth = 0usize;
    for (offset, &byte) in bytes[open..].iter().enumerate() {
        match byte {
            b'[' => depth += 1,
            b']' if depth == 1 => return open + offset,
            b']' => depth -= 1,
            _ => {}
        }
    }
    bytes.len()
}

fn unaccepted(name: &str, text: &str) -> Vec<String> {
    let code = code_only(text);
    let header = Regex::new(r"#\s*(!)?\s*\[").expect("a valid pattern");
    let allow_call = Regex::new(r"\ballow\s*\(([^)]*)\)").expect("a valid pattern");
    let expect_call = Regex::new(r"\bexpect\s*\(").expect("a valid pattern");
    let cfg_attr = Regex::new(r"\bcfg_attr\s*\(").expect("a valid pattern");

    let mut found = Vec::new();
    let (mut cursor, mut root_end) = (0usize, 0usize);
    while let Some(attr) = header.find(&code[cursor..]) {
        let start = cursor + attr.start();
        let open = cursor + attr.end() - 1;
        let close = closing_bracket(code.as_bytes(), open);
        let inner = code[start + 1..open].bytes().any(|b| b == b'!');
        let at_root = inner
            && code[root_end..start]
                .bytes()
                .all(|b| b.is_ascii_whitespace());
        if at_root {
            root_end = (close + 1).min(code.len());
        }
        let body = &code[open + 1..close];
        let bad_allow = allow_call.captures_iter(body).any(|caps| {
            let lints: Vec<String> = caps[1]
                .split(',')
                .map(str::trim)
                .filter(|part| !part.is_empty() && !part.contains('='))
                .map(|part| part.chars().filter(|c| !c.is_whitespace()).collect())
                .collect();
            lints.is_empty()
                || (lints.iter().any(|l| l == "unsafe_code") && !UNSAFE_FILES.contains(&name))
                || (inner && !at_root)
                || (!inner
                    && lints
                        .iter()
                        .any(|l| !ACCEPTED.contains(&(name, l.as_str()))))
        });
        if expect_call.is_match(body)
            || (cfg_attr.is_match(body) && allow_call.is_match(body))
            || bad_allow
        {
            let line = code[..start].matches('\n').count() + 1;
            found.push(format!("{name}:{line}"));
        }
        cursor = (close + 1).min(code.len());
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
    let attr = |inner: &str, body: &str| format!("{}{inner}[{body}]", '#');
    let (runner, unsafe_lint) = ACCEPTED[0];
    let root_ok = [
        attr("!", "allow(clippy::too_many_lines, reason = \"ok\")"),
        attr("", "cfg_attr(target_os = \"macos\", ignore = \"reason\")"),
        format!("// {}", attr("", "allow(dead_code)")),
        format!(
            "fn f() {{ let _ = \"{}\"; }}",
            attr("!", "allow(dead_code)")
        ),
    ]
    .join("\n");
    assert!(unaccepted("x.rs", &root_ok).is_empty());
    let root_unsafe = attr("!", &format!("allow({unsafe_lint}, reason = \"ok\")"));
    assert!(unaccepted(UNSAFE_FILES[0], &root_unsafe).is_empty());
    assert_eq!(unaccepted("x.rs", &root_unsafe), ["x.rs:1"]);
    let runner_ok = attr("", &format!("allow({unsafe_lint}, reason = \"ok\")"));
    assert!(unaccepted(runner, &runner_ok).is_empty());

    let bypasses = [
        attr("", "allow(dead_code)"),
        attr("", &format!("allow({unsafe_lint}, dead_code)")),
        format!("mod sub {{ {} }}", attr("!", "allow(dead_code)")),
        attr("", "cfg_attr(unix, allow(dead_code))"),
        attr("!", "cfg_attr(test, expect(dead_code))"),
        attr("", "cfg_attr(unix, cfg_attr(test, allow(unsafe_code)))"),
        attr("!", "expect(dead_code)"),
        attr("", "expect(dead_code)"),
    ]
    .join("\n");
    assert_eq!(
        unaccepted(runner, &bypasses),
        (1..=8).map(|n| format!("{runner}:{n}")).collect::<Vec<_>>()
    );
}

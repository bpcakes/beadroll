use regex_lite::Regex;

use crate::workspace;

const NON_FINDING_PREFIXES: [&str; 11] = [
    "b36", "u8", "u16", "u32", "u64", "i8", "i16", "i32", "i64", "f32", "f64",
];

const NON_ISSUE_SUFFIXES: [&str; 4] = ["back", "over", "down", "into"];

const PRIVATE_CODE_SKIP_FILES: [&str; 4] =
    ["AGENTS.md", "CHANGELOG.md", "Cargo.lock", "fuzz/Cargo.lock"];

const PRIVATE_CODE_SKIP_SUFFIXES: [&str; 5] = [".png", ".jsonl", ".answers", ".journal", ".fields"];

const PRIVATE_CODE_PATTERN: &str = concat!(
    r"\broll-[a-z0-9]{4}\b",
    r"|X[0-9]{2}(?:_[A-Za-z0-9_]+|\b)",
    r"|\b[Aa][Dd][0-9]{2}(?:_[A-Za-z0-9_]+|\b)",
    r"|(?:^|[^A-Za-z0-9\\])([Gg][0-9]{2}(?:_[A-Za-z0-9_]+|[A-Za-z]+[0-9]*\b|\b))",
    r"|\b[Vv]0[0-9](?:[-_][A-Za-z0-9_-]+|\b)",
    r"|\b[Vv][0-9]_[A-Za-z0-9_]+\b",
    r"|\b[Vv][23578](?:-[A-Za-z{][A-Za-z0-9_-]*|[ks]\b)",
    r"|\b[Ff](?:0[1-9]|1[0-9])(?:-[A-Za-z][A-Za-z0-9-]*)?\b",
    r"|\b[Ee](?:0[1-9]|1[0-9])-[A-Za-z][A-Za-z0-9-]*\b",
);

fn named_for_a_finding(name: &str, text: &str) -> Vec<String> {
    let item = Regex::new(
        r"(?m)^[ \t]*(?:pub(?:\([a-z]+\))? )?(?:fn|mod) ([a-z]{1,2}[0-9]{2})_[a-z0-9_]*",
    )
    .expect("a valid pattern");
    (item.captures_iter(text))
        .filter(|found| !NON_FINDING_PREFIXES.contains(&&found[1]))
        .map(|found| {
            let at = found.get(0).expect("the match").start();
            let line = text[..at].matches('\n').count() + 1;
            format!("{name}:{line}: {}", found[0].trim())
        })
        .collect()
}

fn named_for_an_issue(name: &str, text: &str) -> Vec<String> {
    let item = Regex::new(
        r"(?m)^[ \t]*(?:pub(?:\([a-z]+\))? )?(?:fn|mod) (?:[a-z0-9_]*_)?roll_([a-z0-9]{4})(?:_[a-z0-9_]*)?\b",
    )
    .expect("a valid pattern");
    (item.captures_iter(text))
        .filter(|found| !NON_ISSUE_SUFFIXES.contains(&&found[1]))
        .map(|found| {
            let at = found.get(0).expect("the match").start();
            let line = text[..at].matches('\n').count() + 1;
            format!("{name}:{line}: {}", found[0].trim())
        })
        .collect()
}

fn private_code_references(name: &str, text: &str) -> Vec<String> {
    let pattern = Regex::new(PRIVATE_CODE_PATTERN).expect("a valid pattern");
    (pattern.captures_iter(text))
        .map(|found| {
            let matched = found
                .get(1)
                .unwrap_or_else(|| found.get(0).expect("the match"));
            let line = text[..matched.start()].matches('\n').count() + 1;
            format!("{name}:{line}: {}", matched.as_str())
        })
        .collect()
}

#[test]
fn nothing_is_named_for_a_finding() {
    let sources = super::rust_sources();
    let found: Vec<String> = (sources.iter())
        .flat_map(|(name, text)| {
            let mut found = named_for_a_finding(name, text);
            found.extend(named_for_an_issue(name, text));
            found
        })
        .collect();
    assert!(
        found.is_empty(),
        "name these for what they check:\n{}",
        found.join("\n")
    );
}

#[test]
fn no_source_cites_tracker_ids_or_private_codes() {
    let tracked = super::tracked(&[], "xtask/src/hygiene.rs");
    let checked = tracked
        .iter()
        .map(String::as_str)
        .filter(|name| !PRIVATE_CODE_SKIP_FILES.contains(name));
    let files = super::read_utf8_files(&workspace::root(), checked, &PRIVATE_CODE_SKIP_SUFFIXES)
        .unwrap_or_else(|error| panic!("{error}"));
    let found: Vec<String> = (files.iter())
        .flat_map(|(name, text)| private_code_references(name, text))
        .collect();
    assert!(
        found.is_empty(),
        "remove external tracker IDs and unexplained private codes:\n{}",
        found.join("\n")
    );
}

#[test]
fn a_finding_prefix_is_found_and_non_finding_prefixes_are_not() {
    let ad = format!("{}{}", "ad", "01");
    let g = format!("{}{}", "g", "25");
    let text = format!(
        "fn {ad}_a() {{}}\n    mod {g}_b {{}}\nfn b36_c() {{}}\nfn u64_d() {{}}\npub(crate) fn {g}_e() {{}}\n"
    );
    assert_eq!(
        named_for_a_finding("x.rs", &text),
        [
            format!("x.rs:1: fn {ad}_a"),
            format!("x.rs:2: mod {g}_b"),
            format!("x.rs:5: pub(crate) fn {g}_e"),
        ]
    );
}

#[test]
fn an_issue_id_is_found_only_as_whole_words_of_a_name() {
    let k2wy = format!("{}_{}", "roll", "k2wy");
    let lqjj = format!("{}_{}", "roll", "lqjj");
    let text = format!(
        "fn meets_{k2wy}_18() {{}}\n  mod {lqjj} {{}}\nfn beadroll_core_x() {{}}\n\
         fn en{lqjj}() {{}}\nfn roll_back() {{}}\nfn a_{lqjj}x() {{}}\n"
    );
    assert_eq!(
        named_for_an_issue("x.rs", &text),
        [
            format!("x.rs:1: fn meets_{k2wy}_18"),
            format!("x.rs:2: mod {lqjj}"),
        ]
    );
}

#[test]
fn private_codes_are_found_and_ordinary_words_are_not() {
    let tracker = format!("{}-{}", "roll", "k2wy");
    let audit = format!("{}{}", "X", "15");
    let py_code = format!("{}_{}", "V8", "Python312");
    let g_code = format!("{}{}", "g", "58");
    let v_code = format!("{}-{}", "v7", "home");
    let zero_code = format!("{}{}-json", "v", "01");
    let text = format!(
        "# see {tracker}.14.5, ({audit}), {py_code}, \"{g_code}\", \"{v_code}\", \"{zero_code}\"\n\
         let s = \"roll-toolong X1 X123 xroll-abcd g123456789abcdef refs/tags/v1 # v7\";\n"
    );
    assert_eq!(
        private_code_references(".github/workflows/x.yml", &text),
        [
            format!(".github/workflows/x.yml:1: {tracker}"),
            format!(".github/workflows/x.yml:1: {audit}"),
            format!(".github/workflows/x.yml:1: {py_code}"),
            format!(".github/workflows/x.yml:1: {g_code}"),
            format!(".github/workflows/x.yml:1: {v_code}"),
            format!(".github/workflows/x.yml:1: {zero_code}"),
        ]
    );
}

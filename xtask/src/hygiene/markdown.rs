use regex_lite::Regex;

use crate::workspace;

const ALLOWED_MARKDOWN: [&str; 5] = [
    "AGENTS.md",
    "CHANGELOG.md",
    "CLAUDE.md",
    "README.md",
    "skills/board/SKILL.md",
];

fn unexpected_markdown<'n>(names: impl IntoIterator<Item = &'n str>) -> Vec<String> {
    (names.into_iter())
        .filter(|name| !ALLOWED_MARKDOWN.contains(name))
        .map(str::to_owned)
        .collect()
}

fn retired_doc_pattern() -> Regex {
    let md = "md";
    let pattern = format!(
        r"(?:\b(?:BOARD_DESIGN|CONTRIBUTING|MIGRATING|GUARANTEES|REVIEWING|FINDINGS)\.{md}\b|\bdocs/[A-Za-z0-9_./-]+\b|[A-Za-z0-9_-]+/AGENTS\.{md}\b|\bfuzz/README\.{md}\b)"
    );
    Regex::new(&pattern).expect("a valid pattern")
}

fn retired_citations(name: &str, text: &str, retired: &Regex) -> Vec<String> {
    (text.lines().enumerate())
        .filter_map(|(index, line)| {
            let found = retired.find(line)?;
            (!line.contains("git show "))
                .then(|| format!("{name}:{}: {}", index + 1, found.as_str()))
        })
        .collect()
}

#[test]
fn only_the_consolidated_markdown_files_exist() {
    let mut names = super::tracked(&["*.md"], "README.md");
    names.sort();
    let extra = unexpected_markdown(names.iter().map(String::as_str));
    assert!(
        extra.is_empty(),
        "unexpected markdown files (see AGENTS.md):\n{}",
        extra.join("\n")
    );
    assert_eq!(names, ALLOWED_MARKDOWN);

    let claude = std::fs::read_to_string(workspace::root().join("CLAUDE.md")).expect("CLAUDE.md");
    assert_eq!(
        claude.trim(),
        "@AGENTS.md",
        "CLAUDE.md must stay `@AGENTS.md` so agent instructions live in one file"
    );
}

#[test]
fn tracked_files_do_not_cite_retired_markdown_docs() {
    let names = super::tracked(&[], "README.md");
    let files = super::read_utf8_files(
        &workspace::root(),
        names.iter().map(String::as_str),
        &[".png", ".jsonl"],
    )
    .unwrap_or_else(|error| panic!("{error}"));
    let retired = retired_doc_pattern();
    let found: Vec<String> = (files.iter())
        .flat_map(|(name, text)| retired_citations(name, text, &retired))
        .collect();
    assert!(
        found.is_empty(),
        "stale references to retired markdown files:\n{}",
        found.join("\n")
    );
}

#[test]
fn markdown_guards_catch_sprawl_and_stale_citations() {
    let (md, docs) = ("md", "docs");
    let nested = format!("crates/beadroll-core/AGENTS.{md}");
    let extra_doc = format!("{docs}/NEW.{md}");
    assert_eq!(
        unexpected_markdown(["AGENTS.md", nested.as_str(), extra_doc.as_str()]),
        [nested, extra_doc]
    );
    let sample = format!(
        "see {}.{md}\nand {}.{md}\nand crates/beadroll/AGENTS.{md}\nand {docs}/reviews/old.{md}\n\
         keep AGENTS.{md}\ngit show 5a6ea8d:{docs}/RUST-PORT.{md}\n",
        "REVIEWING", "BOARD_DESIGN"
    );
    assert_eq!(
        retired_citations("x.rs", &sample, &retired_doc_pattern()),
        [
            format!("x.rs:1: {}.{md}", "REVIEWING"),
            format!("x.rs:2: {}.{md}", "BOARD_DESIGN"),
            format!("x.rs:3: beadroll/AGENTS.{md}"),
            format!("x.rs:4: {docs}/reviews/old.{md}"),
        ]
    );
}

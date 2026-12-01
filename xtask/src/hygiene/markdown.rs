//! Markdown stays consolidated in the root files `AGENTS.md` names: no per-crate `AGENTS.md` or
//! sprawling `docs/` tree, `CLAUDE.md` stays a one-line `@AGENTS.md` include, and no tracked file
//! cites the retired markdown documents.

use regex_lite::Regex;

use crate::workspace;

/// The only tracked markdown files allowed in the repository (`AGENTS.md`, *Documentation policy*).
const ALLOWED_MARKDOWN: [&str; 4] = ["AGENTS.md", "CHANGELOG.md", "CLAUDE.md", "README.md"];

/// Tracked markdown paths outside [`ALLOWED_MARKDOWN`].
fn unexpected_markdown<'n>(names: impl IntoIterator<Item = &'n str>) -> Vec<String> {
    (names.into_iter())
        .filter(|name| !ALLOWED_MARKDOWN.contains(name))
        .map(str::to_owned)
        .collect()
}

/// Pattern matching citations to retired markdown files or nested `AGENTS.md` guides.
fn retired_doc_pattern() -> Regex {
    let md = "md";
    let pattern = format!(
        r"(?:\b(?:CONTRIBUTING|MIGRATING|GUARANTEES|REVIEWING|FINDINGS)\.{md}\b|\bdocs/[A-Za-z0-9_./-]+\b|[A-Za-z0-9_-]+/AGENTS\.{md}\b|\bfuzz/README\.{md}\b)"
    );
    Regex::new(&pattern).expect("a valid pattern")
}

/// Lines in `text` (from file `name`) citing a retired markdown path, except historical git `show`
/// commands (`git show <rev>:docs/RUST-PORT.md`).
fn retired_citations(name: &str, text: &str, retired: &Regex) -> Vec<String> {
    (text.lines().enumerate())
        .filter_map(|(index, line)| {
            let found = retired.find(line)?;
            if line.contains("git show ") {
                return None;
            }
            Some(format!("{name}:{}: {}", index + 1, found.as_str()))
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
        "unexpected markdown files (document crate internals in //! rustdoc; see AGENTS.md):\n{}",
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
    let root = workspace::root();
    let retired = retired_doc_pattern();
    let mut found = Vec::new();
    for name in super::tracked(&[], "README.md") {
        let skipped = [".png", ".jsonl"]
            .iter()
            .any(|suffix| name.ends_with(suffix));
        let path = root.join(&name);
        if !path.is_file() || skipped {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        found.extend(retired_citations(&name, &text, &retired));
    }
    assert!(
        found.is_empty(),
        "stale references to retired markdown files:\n{}",
        found.join("\n")
    );
}

#[test]
fn markdown_guards_catch_sprawl_and_stale_citations() {
    let md = "md";
    let docs = "docs";
    let nested = format!("crates/beadroll-core/AGENTS.{md}");
    let extra_doc = format!("{docs}/NEW.{md}");
    assert_eq!(
        unexpected_markdown(["AGENTS.md", nested.as_str(), extra_doc.as_str()]),
        [nested, extra_doc]
    );
    let retired = retired_doc_pattern();
    let sample = format!(
        "see {}.{}
and crates/beadroll/AGENTS.{}
and {}/reviews/old.{}
keep AGENTS.{}
git show 5a6ea8d:{}/RUST-PORT.{}
",
        "REVIEWING", md, md, docs, md, md, docs, md
    );
    assert_eq!(
        retired_citations("x.rs", &sample, &retired),
        [
            format!("x.rs:1: {}.{}", "REVIEWING", md),
            format!("x.rs:2: beadroll/AGENTS.{md}"),
            format!("x.rs:3: {docs}/reviews/old.{md}"),
        ]
    );
}

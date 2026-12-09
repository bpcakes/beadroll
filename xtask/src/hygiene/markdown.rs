use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use regex_lite::Regex;

use crate::workspace;

const ALLOWED_MARKDOWN: [&str; 4] = ["AGENTS.md", "CHANGELOG.md", "CLAUDE.md", "README.md"];

fn unexpected_markdown<'n>(names: impl IntoIterator<Item = &'n str>) -> Vec<String> {
    (names.into_iter())
        .filter(|name| !ALLOWED_MARKDOWN.contains(name))
        .map(str::to_owned)
        .collect()
}

fn retired_doc_pattern() -> Regex {
    let md = "md";
    let pattern = format!(
        r"(?:\b(?:CONTRIBUTING|MIGRATING|GUARANTEES|REVIEWING|FINDINGS)\.{md}\b|\bdocs/[A-Za-z0-9_./-]+\b|[A-Za-z0-9_-]+/AGENTS\.{md}\b|\bfuzz/README\.{md}\b)"
    );
    Regex::new(&pattern).expect("a valid pattern")
}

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

fn retired_in_files<'n>(
    root: &Path,
    names: impl IntoIterator<Item = &'n str>,
) -> Result<Vec<String>, String> {
    let retired = retired_doc_pattern();
    let mut found = Vec::new();
    for (name, text) in super::read_utf8_files(root, names, &[".png", ".jsonl"])? {
        found.extend(retired_citations(name, &text, &retired));
    }
    Ok(found)
}

#[test]
fn tracked_files_do_not_cite_retired_markdown_docs() {
    let names = super::tracked(&[], "README.md");
    let found = retired_in_files(&workspace::root(), names.iter().map(String::as_str))
        .unwrap_or_else(|error| panic!("{error}"));
    assert!(
        found.is_empty(),
        "stale references to retired markdown files:\n{}",
        found.join("\n")
    );
}

#[test]
fn unreadable_files_fail_the_retired_markdown_scan() {
    let dir = tempfile::tempdir().expect("a scratch directory");
    let cited = format!("see {}.{}", "REVIEWING", "md");
    let latin1 = [b"caf\xe9 ".as_slice(), cited.as_bytes()].concat();
    std::fs::write(dir.path().join("latin1.txt"), latin1).expect("a Latin-1 file");
    assert_eq!(retired_in_files(dir.path(), ["latin1.txt"]), Ok(Vec::new()));

    let locked = dir.path().join("locked.txt");
    std::fs::write(&locked, &cited).expect("a text file");
    std::fs::set_permissions(&locked, Permissions::from_mode(0o000)).expect("its mode");
    if std::fs::read(&locked).is_ok() {
        return;
    }
    let error = retired_in_files(dir.path(), ["locked.txt"])
        .expect_err("an unreadable file fails the retired-doc scan");
    assert!(error.starts_with("locked.txt: "), "{error}");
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

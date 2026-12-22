use std::ops::Range;

use super::scan::{TokenKind, scan};

const SHARED: &str = "crates/beadroll-test-support/src/";

const WAITS: [&str; 5] = [
    "crates/beadroll-git/src/cancel.rs",
    "crates/beadroll-store/src/failpoint.rs",
    "crates/beadroll-store/src/fs/locked.rs",
    "crates/beadroll/src/commands/board/wait/poll.rs",
    SHARED,
];

const FOLDER_MODES: [&str; 3] = [
    "crates/beadroll-store/src/boards/tests_cursors.rs",
    "crates/beadroll/tests/cli/hardening/file_modes_and_side_files.rs",
    SHARED,
];

fn comments(text: &str) -> Vec<Range<usize>> {
    scan(text)
        .filter(|token| token.kind == TokenKind::Comment)
        .map(|token| token.range)
        .collect()
}

fn own_fixtures(name: &str, text: &str) -> Vec<String> {
    let rules = [
        (
            regex!(r"\bthread::sleep\b"),
            &WAITS[..],
            "wait_until, within or a Gate, never a fixed sleep",
        ),
        (
            regex!(r"=sleep\(0\)"),
            &[SHARED][..],
            "the count action, which counts hits without sleeping",
        ),
        (
            regex!(r#"\bCommand::new\(\s*"mkfifo"\s*\)"#),
            &[SHARED][..],
            "make_fifo",
        ),
        (
            regex!(r#"\bCommand::new\(\s*"which"\s*\)"#),
            &[SHARED][..],
            "git_on_path",
        ),
        (
            regex!(r"\b(?:from_mode|set_mode)\(0o755\)"),
            &FOLDER_MODES[..],
            "executable, timed_script or git_shim",
        ),
    ];
    let comments = comments(text);
    let mut found = Vec::new();
    for (pattern, allowed, instead) in rules {
        if allowed.iter().any(|place| name.starts_with(place)) {
            continue;
        }
        for shown in pattern.find_iter(text) {
            if !comments.iter().any(|range| range.contains(&shown.start())) {
                found.push(super::diagnostic(
                    name,
                    text,
                    shown.start(),
                    &format!("{} (use {instead})", shown.as_str()),
                ));
            }
        }
    }
    found
}

#[test]
fn tests_share_one_way_to_wait_and_to_build_fixtures() {
    super::check_rust_sources(
        "beadroll-test-support already has these:",
        |name, text| match name {
            "xtask/src/hygiene/test_fixtures.rs" => Vec::new(),
            _ => own_fixtures(name, text),
        },
    );
}

#[test]
fn hand_built_fixtures_are_found_outside_the_shared_crate() {
    let text = "std::thread::sleep(PAUSE);\n\
                let spec = \"journal.before-read@always=sleep(0)\";\n\
                let slow = \"fetch.fetched=sleep(120)\";\n\
                Command::new(\"mkfifo\").arg(&path);\n\
                std::process::Command::new(\n    \"which\"\n);\n\
                std::fs::set_permissions(&hook, Permissions::from_mode(0o755));\n\
                std::fs::set_permissions(&dir, Permissions::from_mode(0o700));\n\
                // thread::sleep is mentioned here\n";
    let lines = |name: &str| -> Vec<String> {
        let mut found: Vec<String> = own_fixtures(name, text)
            .iter()
            .map(|shown| shown.split(": ").next().expect("a place").to_owned())
            .collect();
        found.sort();
        found
    };
    let test = "crates/beadroll-sync/src/tests.rs";
    assert_eq!(lines(test), [1, 2, 4, 5, 8].map(|n| format!("{test}:{n}")));
    assert!(lines("crates/beadroll-test-support/src/files.rs").is_empty());
    let waits = WAITS[0];
    assert_eq!(lines(waits), [2, 4, 5, 8].map(|n| format!("{waits}:{n}")));
}

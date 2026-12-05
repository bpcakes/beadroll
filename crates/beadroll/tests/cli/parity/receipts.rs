use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use beadroll_test_support::{Json, Machine, Sandbox, parse_json};

pub(super) const CRASH_AFTER: (&str, &str) = ("BEAD_TEST_CRASH_AFTER_PUSH", "1");

fn issues() -> String {
    ('a'..='l')
        .map(|c| {
            format!(
                "{{\"id\":\"ex-{c}\",\"title\":\"Issue {c}\",\"status\":\"open\",\"priority\":2,\
                 \"issue_type\":\"task\",\"created_at\":\"2026-01-01T00:00:00Z\",\
                 \"updated_at\":\"2026-01-01T00:00:00Z\",\"created_by\":\"seed\"}}\n"
            )
        })
        .collect()
}

pub(super) fn call(machine: &Machine, args: &[&str], stdin: &str, vars: &[(&str, &str)]) -> Output {
    let mut child = Command::new(machine.executable())
        .args(args)
        .current_dir(machine.checkout())
        .env_clear()
        .envs(machine.env(None, "codex"))
        .envs(vars.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("bead starts");
    if let Some(mut input) = child.stdin.take() {
        let _ = input.write_all(stdin.as_bytes());
    }
    child.wait_with_output().expect("bead's output")
}

pub(super) fn ok(machine: &Machine, args: &[&str]) -> Json {
    let mut all = args.to_vec();
    all.push("--json");
    let out = call(machine, &all, "", &[]);
    assert!(
        out.status.success(),
        "{args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let printed = String::from_utf8_lossy(&out.stdout);
    if printed.trim().is_empty() {
        return Json::Null;
    }
    parse_json(&printed).expect("bead's JSON")
}

pub(super) fn tracker(sandbox: &Sandbox, machine: &Machine) {
    let export = sandbox.root().join("issues.jsonl");
    std::fs::write(&export, issues()).expect("the export");
    let export = export.display().to_string();
    ok(machine, &["init", "--prefix", "ex", "--import", &export]);
    std::fs::write(machine.checkout().join("desc.txt"), "from a file\n").expect("the file");
}

pub(super) fn receipts(machine: &Machine) -> BTreeSet<PathBuf> {
    let Ok(entries) = std::fs::read_dir(machine.store().join("pending")) else {
        return BTreeSet::new();
    };
    entries
        .map(|entry| entry.expect("an entry").path())
        .filter(|path| path.extension().is_some_and(|e| e == "command"))
        .collect()
}

type Step = (
    &'static [&'static str],
    &'static [(&'static str, &'static str)],
);

#[derive(Clone, Copy)]
struct Case {
    before: &'static [Step],
    given: &'static [&'static str],
    respelt: &'static [&'static str],
    stdin: &'static str,
    coordinated: bool,
}

const fn given(given: &'static [&'static str], respelt: &'static [&'static str]) -> Case {
    Case {
        before: &[],
        given,
        respelt,
        stdin: "",
        coordinated: true,
    }
}

const fn both(args: &'static [&'static str]) -> Case {
    given(args, args)
}

const CASES: [Case; 12] = [
    both(&["claim", "ex-a"]),
    given(&["claim", "ex-b", "--json"], &["claim", "ex-b"]),
    given(
        &["claim", "ex-c", "ex-d"],
        &["claim", "ex-c", "ex-d", "--json"],
    ),
    given(
        &["release", "ex-a", "-r", "done for now"],
        &["release", "ex-a", "--reas", "done for now"],
    ),
    Case {
        before: &[(&["claim", "ex-e"], &[("BEAD_THREAD", "other-thread")])],
        ..given(
            &["takeover", "ex-e", "-r", "stalled two days"],
            &["takeover", "ex-e", "--reason", "stalled two days"],
        )
    },
    given(
        &[
            "update",
            "ex-f",
            "--claim",
            "--title",
            "Renamed",
            "--description-file",
            "desc.txt",
            "--add-label",
            "x",
            "--add-label",
            "y,z",
            "-p",
            "1",
        ],
        &[
            "update",
            "ex-f",
            "--claim",
            "--title",
            "Renamed",
            "--description-file",
            "desc.txt",
            "--add-l",
            "x",
            "--add-label",
            "y,z",
            "--priority",
            "1",
        ],
    ),
    Case {
        stdin: "from stdin\n",
        ..both(&["update", "ex-g", "--claim", "--description-file", "-"])
    },
    given(
        &["update", "ex-h", "--status", "in_progress"],
        &["update", "ex-h", "-s", "in_progress"],
    ),
    both(&["claim", "ex-i", "--actor", "reviewer"]),
    given(
        &["update", "ex-j", "--claim", "--acceptance", "works"],
        &[
            "update",
            "ex-j",
            "--claim",
            "--acceptance-criteria",
            "works",
        ],
    ),
    Case {
        before: &[(&["claim", "ex-k"], &[])],
        coordinated: false,
        ..both(&["close", "ex-k", "-r", "finished"])
    },
    Case {
        before: &[(&["claim", "ex-l"], &[])],
        coordinated: false,
        ..both(&["delete", "ex-l"])
    },
];

const EXPECTED_RECEIPTS: [Option<&str>; 12] = [
    Some(
        r#"{"actor": {"agent": "codex", "thread": "m-thread-0001"}, "args": {"command": "claim", "ids": ["ex-a"], "offline": false, "remote": null}, "request": null}"#,
    ),
    Some(
        r#"{"actor": {"agent": "codex", "thread": "m-thread-0001"}, "args": {"command": "claim", "ids": ["ex-b"], "offline": false, "remote": null}, "request": null}"#,
    ),
    Some(
        r#"{"actor": {"agent": "codex", "thread": "m-thread-0001"}, "args": {"command": "claim", "ids": ["ex-c", "ex-d"], "offline": false, "remote": null}, "request": null}"#,
    ),
    Some(
        r#"{"actor": {"agent": "codex", "thread": "m-thread-0001"}, "args": {"command": "release", "ids": ["ex-a"], "offline": false, "reason": "done for now", "remote": null}, "request": null}"#,
    ),
    Some(
        r#"{"actor": {"agent": "codex", "thread": "m-thread-0001"}, "args": {"command": "takeover", "ids": ["ex-e"], "offline": false, "reason": "stalled two days", "remote": null}, "request": null}"#,
    ),
    Some(
        r#"{"actor": {"agent": "codex", "thread": "m-thread-0001"}, "args": {"acceptance_criteria": null, "add_label": ["x", "y,z"], "assignee": null, "claim": true, "command": "update", "description": null, "description_file": "desc.txt", "design": null, "estimate": null, "external_ref": null, "force": false, "ids": ["ex-f"], "notes": null, "offline": false, "parent": null, "priority": "1", "remote": null, "remove_label": null, "set_labels": null, "status": null, "title": "Renamed", "type": null}, "request": {"fields": {"description": "from a file\n", "priority": 1, "title": "Renamed"}, "status": null}}"#,
    ),
    Some(
        r#"{"actor": {"agent": "codex", "thread": "m-thread-0001"}, "args": {"acceptance_criteria": null, "add_label": null, "assignee": null, "claim": true, "command": "update", "description": null, "description_file": "-", "design": null, "estimate": null, "external_ref": null, "force": false, "ids": ["ex-g"], "notes": null, "offline": false, "parent": null, "priority": null, "remote": null, "remove_label": null, "set_labels": null, "status": null, "title": null, "type": null}, "request": {"fields": {"description": "from stdin\n"}, "status": null}}"#,
    ),
    Some(
        r#"{"actor": {"agent": "codex", "thread": "m-thread-0001"}, "args": {"acceptance_criteria": null, "add_label": null, "assignee": null, "claim": false, "command": "update", "description": null, "description_file": null, "design": null, "estimate": null, "external_ref": null, "force": false, "ids": ["ex-h"], "notes": null, "offline": false, "parent": null, "priority": null, "remote": null, "remove_label": null, "set_labels": null, "status": "in_progress", "title": null, "type": null}, "request": {"fields": {}, "status": null}}"#,
    ),
    Some(
        r#"{"actor": {"agent": "codex", "name": "reviewer", "thread": "m-thread-0001"}, "args": {"command": "claim", "ids": ["ex-i"], "offline": false, "remote": null}, "request": null}"#,
    ),
    Some(
        r#"{"actor": {"agent": "codex", "thread": "m-thread-0001"}, "args": {"acceptance_criteria": "works", "add_label": null, "assignee": null, "claim": true, "command": "update", "description": null, "description_file": null, "design": null, "estimate": null, "external_ref": null, "force": false, "ids": ["ex-j"], "notes": null, "offline": false, "parent": null, "priority": null, "remote": null, "remove_label": null, "set_labels": null, "status": null, "title": null, "type": null}, "request": {"fields": {"acceptance_criteria": "works"}, "status": null}}"#,
    ),
    None,
    None,
];

fn run_cases(spelling: fn(&Case) -> &'static [&'static str]) -> Vec<Option<String>> {
    let sandbox = crate::sandbox();
    let m = Machine::new(&sandbox, "m");
    tracker(&sandbox, &m);
    let mut written = Vec::new();
    for case in &CASES {
        for (args, vars) in case.before {
            let out = call(&m, args, "", vars);
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let known = receipts(&m);
        let args = spelling(case);
        let out = call(&m, args, case.stdin, &[CRASH_AFTER]);
        let status = if case.coordinated { 99 } else { 0 };
        assert_eq!(
            out.status.code(),
            Some(status),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let new: Vec<PathBuf> = receipts(&m).difference(&known).cloned().collect();
        written.push(match new.as_slice() {
            [] => None,
            [one] => Some(std::fs::read_to_string(one).expect("a receipt")),
            more => panic!("{args:?} wrote {} receipts", more.len()),
        });
    }
    written
}

#[test]
fn receipts_match_recorded_bytes_for_equivalent_command_spellings() {
    let spellings: [fn(&Case) -> &'static [&'static str]; 2] =
        [|case| case.given, |case| case.respelt];
    for spelling in spellings {
        let written = run_cases(spelling);
        for ((case, receipt), expected) in CASES.iter().zip(&written).zip(EXPECTED_RECEIPTS) {
            let args = spelling(case);
            assert_eq!(expected.is_some(), case.coordinated, "{args:?}");
            assert_eq!(receipt.as_deref(), expected, "{args:?}");
        }
    }
}

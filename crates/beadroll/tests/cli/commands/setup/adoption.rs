use std::path::PathBuf;

use beadroll_test_support::{
    Gate, Json, Machine, Sandbox, beside, code, executable, git, parse_json, path_text,
};

use super::super::fixtures::metas;
use super::{json, mirrored_tracker, set_origin, titles, workspace};

fn import_records(sandbox: &Sandbox) -> PathBuf {
    let records = sandbox.root().join("import.jsonl");
    let record = concat!(
        r#"{"id":"ex-imp","title":"imported","status":"open","priority":2,"issue_type":"task","#,
        r#""created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}"#,
    );
    std::fs::write(&records, format!("{record}\n")).expect("an export");
    records
}

#[test]
fn init_starts_nothing_when_joining_the_published_tracker_fails() {
    let sandbox = crate::sandbox();
    let (a, moved) = mirrored_tracker(&sandbox);
    let b = crate::rust_only(&sandbox, "b");
    set_origin(&b, &moved);
    let records = import_records(&sandbox);
    let failed = b
        .cmd(["init", "--import", path_text(&records), "--json"])
        .env(
            "BEAD_FAILPOINTS",
            "fetch.result@nth(2)=error(REMOTE_UNREACHABLE)",
        )
        .run();
    assert_eq!(code(&failed), "REMOTE_UNREACHABLE", "{}", failed.stderr);
    json(&b, &["sync"]);
    assert_eq!(titles(&b), ["before the move"]);
    assert_eq!(workspace(&b), workspace(&a));
    assert_eq!(metas(&b).len(), 1, "{:?}", metas(&b));
}

#[test]
fn init_starts_nothing_when_the_adopted_tracker_vanishes() {
    let sandbox = crate::sandbox();
    let (_, moved) = mirrored_tracker(&sandbox);
    let b = crate::rust_only(&sandbox, "b");
    set_origin(&b, &moved);
    let gate = Gate::new(&sandbox, "adopted-fetch");
    let failpoints = format!("fetch.result@nth(2)={}", gate.action());
    let gone = [
        "--git-dir",
        path_text(&moved),
        "update-ref",
        "-d",
        "refs/beads/journal",
    ];
    let (run, met) = beside(
        || {
            let init = b.cmd(["init", "--json"]);
            init.env("BEAD_FAILPOINTS", &failpoints).run()
        },
        |finished| gate.meet(finished, || git(gone, None)),
    );
    assert!(
        met.is_some(),
        "bead never reached the adopted tracker's fetch"
    );
    assert_eq!(code(&run), "NOT_INITIALIZED", "{}", run.stderr);
    assert_eq!(code(&b.run(["list", "--json"])), "NOT_INITIALIZED");
}

#[test]
fn init_reports_what_it_left_unpublished_in_the_adopted_tracker() {
    let sandbox = crate::sandbox();
    let (_, moved) = mirrored_tracker(&sandbox);
    let hook = moved.join("hooks").join("pre-receive");
    executable(&hook, "#!/bin/sh\necho refused >&2\nexit 1\n");
    let b = Machine::new(&sandbox, "b");
    set_origin(&b, &moved);
    let records = import_records(&sandbox);
    let run = b.run(["init", "--import", path_text(&records), "--json"]);
    assert_eq!(run.returncode(), 0, "{}", run.stderr);
    let result = parse_json(&run.stdout).expect("a result");
    assert_eq!(result["joined"], Json::Bool(true), "{result:?}");
    let behind = result["unpublished"].as_i64();
    assert!(behind.is_some_and(|n| n > 0), "{result:?}");
}

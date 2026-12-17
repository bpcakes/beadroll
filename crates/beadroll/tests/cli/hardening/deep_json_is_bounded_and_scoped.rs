use std::collections::BTreeSet;

use beadroll_test_support::{
    Json, Machine, Run, Sandbox, code, json, json_ids, json_line, last_line, parse_json, path_text,
    tail,
};

use crate::commands::fixtures::record_text;

fn head(key: &str, title: &str) -> String {
    let mut written = record_text(json!({"id": key, "title": title}), json!({}));
    written.pop();
    written
}

fn nested(depth: usize) -> String {
    format!("{}{}", "[".repeat(depth), "]".repeat(depth))
}

fn foreign() -> String {
    nested(1_000_000)
}

fn record(key: &str, depth: usize, field: &str) -> String {
    format!("{}, \"{field}\": {}}}\n", head(key, "deep"), nested(depth))
}

fn set_up(sandbox: &Sandbox) -> Machine {
    let m = Machine::new(sandbox, "deep").initialized("ex");
    m.bead(["create", "ordinary work"]);
    m
}

fn assert_no_crash(run: &Run, what: &str) {
    assert!(!run.crashed(), "{what} crashed: {}", last_line(&run.stderr));
}

fn assert_works(run: &Run, what: &str) {
    assert_no_crash(run, what);
    let said = tail(&run.stderr, 400);
    assert_eq!(run.returncode(), 0, "{what}: {said}");
}

#[test]
fn line_too_deep_for_json_is_one_integrity_problem() {
    let sandbox = crate::sandbox();
    let m = set_up(&sandbox);
    let folder = m.store().join("events").join("fffffff0");
    std::fs::create_dir_all(folder.join("claims")).expect("a foreign replica's folder");
    std::fs::write(folder.join("000001.jsonl"), foreign() + "\n").expect("a deep segment");
    for command in ["list", "ready", "info"] {
        let what = format!("bead {command} with a deep segment line");
        assert_works(&m.run_json([command]), &what);
    }
    let info = m.info();
    let integrity = info.get("integrity").and_then(Json::as_array);
    let integrity = integrity.expect("info's integrity rows");
    let at_the_line = |row: &Json| {
        let origin = row.get("origin").and_then(Json::as_str);
        origin.is_some_and(|origin| origin.ends_with("000001.jsonl:1"))
    };
    assert!(integrity.iter().any(at_the_line), "{integrity:?}");
    let attempt = folder
        .join("claims")
        .join("01a1179c-0000-7000-8000-000000000001.json");
    std::fs::write(attempt, foreign() + "\n").expect("a deep attempt file");
    let listed = m.run_json(["list"]);
    assert_works(&listed, "bead list with a deep attempt file");
    let torn = m.store().join("events").join("fffffff1");
    std::fs::create_dir(&torn).expect("another foreign replica's folder");
    std::fs::write(torn.join("000001.jsonl"), foreign()).expect("a deep unterminated tail");
    let synced = m.run_json(["sync"]);
    assert_works(&synced, "bead sync with a deep unterminated tail");
}

#[test]
fn deep_tracked_config_or_manifest_is_a_structured_error() {
    let sandbox = crate::sandbox();
    let m = set_up(&sandbox);
    m.sync();
    let tip = sandbox.journal_tip();
    let deep = foreign();
    let blob = sandbox.origin_blob(deep.as_bytes());
    let listing = format!("100644 blob {blob}\tmanifest.json\n");
    let tree = sandbox.origin_tree(&listing);
    let commit_tree = ["commit-tree", &tree, "-p", &tip, "-m", "deep manifest"];
    let commit = sandbox.origin_plumbing(&commit_tree, None);
    sandbox.origin_plumbing(&["update-ref", "refs/beads/journal", &commit, &tip], None);
    let sync = m.run_json(["sync"]);
    assert_no_crash(&sync, "sync against a deep manifest");
    sync.assert_error_code("MANIFEST_MISSING");

    let config = format!("{{\"workspace\": \"ws-deep-0001\", \"x\": {deep}}}");
    std::fs::write(m.checkout().join(".beadroll.json"), config).expect("a deep config");
    let listed = m.run_json(["list"]);
    assert_no_crash(&listed, "list beside a deep .beadroll.json");
    listed.assert_error_code("CONFIG");
    let help = m.run(["help"]);
    assert_works(&help, "bead help beside a deep .beadroll.json");
}

#[test]
fn import_refuses_nesting_that_not_every_machine_can_read() {
    let sandbox = crate::sandbox();
    let m = set_up(&sandbox);
    let dependency = format!(
        "{}, \"dependencies\": [{{\"issue_id\": \"ex-depmeta\", \"depends_on_id\": \
         \"ex-elsewhere\", \"type\": \"blocks\", \"metadata\": {}}}]}}\n",
        head("ex-depmeta", "m"),
        nested(200)
    );
    let cases = [
        ("deep-20000", record("ex-deep", 20_000, "x_state")),
        ("deep-200", record("ex-deep200", 200, "x_state")),
        ("deep-dep-metadata", dependency),
    ];
    for (name, contents) in cases {
        let path = sandbox.root().join(format!("{name}.jsonl"));
        std::fs::write(&path, contents).expect("the records to import");
        let run = m.run_json(["import", path_text(&path)]);
        assert_no_crash(&run, &format!("import of {name}"));
        assert_ne!(
            run.returncode(),
            0,
            "import of {name} was accepted: {}",
            run.stdout
        );
        assert_eq!(code(&run), "VALIDATION", "{name}");
    }
    assert_eq!(crate::fixtures::titles(&m), ["ordinary work"]);
    let ordinary = sandbox.root().join("nested-50.jsonl");
    let nested_50 = record("ex-nested", 50, "custom");
    std::fs::write(&ordinary, nested_50).expect("the record to import");
    let imported = m.bead(["import", path_text(&ordinary)]);
    let imported = imported.expect("bead import prints a record");
    assert_eq!(imported["imported"].as_i64(), Some(1));
    let export = m.export();
    let row = export.split('\n').find(|row| row.contains("\"ex-nested\""));
    let exported = parse_json(row.expect("the record in the export")).expect("a record");
    let custom = exported.get("custom").expect("its custom field");
    let written = json_line(custom);
    assert_eq!(written, nested(50));
    for (depth, accepted) in [(97, true), (98, false)] {
        let path = sandbox.root().join(format!("bound-{depth}.jsonl"));
        let key = format!("ex-bound{depth}");
        std::fs::write(&path, record(&key, depth, "custom")).expect("the record to import");
        let run = m.run_json(["import", path_text(&path)]);
        assert_no_crash(&run, &format!("import {depth} deep"));
        if accepted {
            assert_eq!(run.returncode(), 0, "{depth}: {}", run.stderr);
        } else {
            assert_eq!(code(&run), "VALIDATION", "{depth}: {}", run.stderr);
            assert!(run.stderr.contains("more than 98 levels"), "{}", run.stderr);
        }
        let listed = m.list(&["--all", "--id", &key, "--limit", "0"]);
        let total = listed["total"].as_i64();
        assert_eq!(total, Some(i64::from(accepted)), "{depth}");
    }
}

fn ids(listed: &Json) -> BTreeSet<String> {
    json_ids(&listed["issues"]).into_iter().collect()
}

#[test]
fn peer_keeps_working_after_a_deep_import_elsewhere() {
    let sandbox = crate::sandbox();
    let a = set_up(&sandbox);
    a.sync();
    let b = Machine::new(&sandbox, "peer");
    assert_works(&b.run_json(["sync"]), "the peer's first sync");
    let path = sandbox.root().join("deep.jsonl");
    std::fs::write(&path, record("ex-deep", 12_000, "x_state")).expect("the record");
    let imported = a.run_json(["import", path_text(&path)]);
    assert_no_crash(&imported, "the deep import");
    let accepted = imported.returncode() == 0;
    assert!(
        !accepted,
        "the deep record was imported: {}",
        imported.stdout
    );
    assert_eq!(code(&imported), "VALIDATION", "the deep import");
    a.bead(["create", "made after the import"]);
    a.sync();
    let synced = b.run_json(["sync"]);
    assert_works(&synced, "the peer's sync after the import");
    let listed = b.run_json(["list", "--all", "--limit", "0"]);
    assert_works(&listed, "the peer's list");
    let seen = parse_json(&listed.stdout).expect("bead list prints a record");
    assert_eq!(ids(&seen), ids(&a.list_all()));
    assert_eq!(ids(&seen).len(), 2, "{seen:?}");
}

#[test]
fn deep_nested_objects_in_eligible_segments_survive_small_min_stack() {
    use beadroll_test_support::events::{Event, ordered_id};

    let sandbox = crate::sandbox();
    let m = set_up(&sandbox);
    let folder = m.store().join("events").join("fffffff0");
    std::fs::create_dir_all(&folder).expect("a foreign replica's folder");
    let nested_object = |depth: usize| format!("{}0{}", "{\"a\":".repeat(depth), "}".repeat(depth));
    for n in 1..=10usize {
        let base = Event::new(&ordered_id(n), "init")
            .replica("fffffff0")
            .json();
        let mut data = json_line(&base).into_bytes();
        data.resize(32 * 1024, b' ');
        data.push(b'\n');
        match n {
            4 => {
                let id = ordered_id(300 + n);
                let line = format!(
                    r#"{{"id":"{id}","replica":"fffffff0","op":"init","data":{}}}"#,
                    nested_object(beadroll_core::json::MAX_DEPTH - 1)
                );
                data.extend_from_slice(line.as_bytes());
                data.push(b'\n');
            }
            5 => {
                let id = ordered_id(300 + n);
                let line = format!(
                    r#"{{"id":"{id}","replica":"fffffff0","op":"init","data":{}}}"#,
                    nested_object(beadroll_core::json::MAX_DEPTH)
                );
                data.extend_from_slice(line.as_bytes());
                data.push(b'\n');
            }
            _ => {}
        }
        std::fs::write(folder.join(format!("{n:06}.jsonl")), data).expect("an eligible segment");
    }
    let listed = m.cmd(["list"]).env("RUST_MIN_STACK", "65536").run_json();
    assert_works(
        &listed,
        "bead list with deep nested objects and small RUST_MIN_STACK",
    );
    let info_run = m.cmd(["info"]).env("RUST_MIN_STACK", "65536").run_json();
    assert_works(
        &info_run,
        "bead info with deep nested objects and small RUST_MIN_STACK",
    );
    let info = parse_json(&info_run.stdout).expect("bead info prints a record");
    let integrity = info
        .get("integrity")
        .and_then(Json::as_array)
        .expect("info's integrity rows");
    assert!(
        integrity.iter().any(|row| {
            row.get("origin")
                .and_then(Json::as_str)
                .is_some_and(|origin| origin.ends_with("000005.jsonl:2"))
        }),
        "{integrity:?}"
    );
}

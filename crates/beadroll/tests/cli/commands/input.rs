use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;

use beadroll_core::json::Object;
use beadroll_test_support::{Json, Machine, Sandbox, code, json, json_member, parse_json};

use super::fixtures::{STAND_IN, machine, published_issue, record, record_text, strict_json};
use crate::fixtures::edges;

mod init_import;

#[test]
fn non_utf8_input_is_a_structured_error() {
    let (sandbox, machine) = crate::tracker("non-utf8");
    let title = OsStr::from_bytes(b"bad\xfftitle");
    let created = machine
        .cmd([OsStr::new("create"), title, OsStr::new("--json")])
        .run();
    assert_ne!(created.returncode(), 0, "{}", created.stdout);
    assert!(!created.crashed(), "{}", created.stderr);
    assert_eq!(code(&created), "VALIDATION", "{}", created.stderr);
    let listed = machine.run(["list", "--all", "--limit", "0", "--json"]);
    let titles: Vec<_> = listed.assert_json()["issues"]
        .as_array()
        .unwrap()
        .iter()
        .map(|issue| issue["title"].clone())
        .collect();
    assert_eq!(titles, Vec::<Json>::new());
    assert!(
        !listed.stdout.contains("bad") && !listed.stdout.contains("\\ud"),
        "{}",
        listed.stdout
    );

    let raw = sandbox.root().join("raw.txt");
    std::fs::write(&raw, b"caf\xff").unwrap();
    let key = machine.create("file target");
    let updated = machine.run([
        "update",
        &key,
        "--description-file",
        raw.to_str().unwrap(),
        "--json",
    ]);
    assert_ne!(updated.returncode(), 0, "{}", updated.stdout);
    assert!(!updated.crashed(), "{}", updated.stderr);
    assert_eq!(code(&updated), "VALIDATION", "{}", updated.stderr);
    let shown = machine.show(&key);
    assert!(shown.get("description").is_none(), "{shown:?}");
}

#[test]
fn import_keeps_a_cycle_its_records_form_and_dep_cycles_reports_it() {
    let (sandbox, machine) = crate::tracker("cycled");
    let looped = sandbox.records("looped.jsonl", &mutual_dependencies());
    let imported = machine.run(["import", looped.to_str().unwrap(), "--json"]);
    imported.assert_ok();
    let cycles = machine.bead(["dep", "cycles"]).expect("the cycles");
    assert_eq!(cycles["count"].as_i64(), Some(1), "{cycles:?}");
    let by_hand = machine.run(["dep", "add", "ex-b", "ex-a", "--json"]);
    assert_eq!(code(&by_hand), "CYCLE", "{}", by_hand.stderr);
}

#[test]
fn import_probes_dependencies_before_writing() {
    let (sandbox, machine) = crate::tracker("dep-probe");
    let dependency = json!({"issue_id": "ex-a", "depends_on_id": "ex-b", "type": 1});
    let records = [
        record("ex-a", "A", json!({"dependencies": [dependency]})),
        record("ex-b", "B", json!({})),
    ];
    let typed = sandbox.records("typed.jsonl", &records);
    let imported = machine.run(["import", typed.to_str().unwrap(), "--json"]);
    assert_ne!(imported.returncode(), 0, "{}", imported.stdout);
    assert!(!imported.crashed(), "{}", imported.stderr);
    assert_eq!(code(&imported), "VALIDATION", "{}", imported.stderr);
    assert_eq!(machine.bead(["info"]).unwrap()["integrity"], json!([]));
    let none = machine
        .bead(["list", "--all", "--limit", "0"])
        .expect("a list");
    assert_eq!(none["total"], json!(0), "{none:?}");

    let records = [record("ex-c", "C", json!({"dependencies": ["ex-b"]}))];
    let bare = sandbox.records("bare.jsonl", &records);
    let imported = machine.run(["import", bare.to_str().unwrap(), "--json"]);
    assert_ne!(imported.returncode(), 0, "{}", imported.stdout);
    assert!(!imported.crashed(), "{}", imported.stderr);
    let listed = machine.bead(["list", "--all", "--id", "ex-c", "--limit", "0"]);
    assert_eq!(listed.unwrap()["total"].as_i64(), Some(0));
}

fn blocked_by(key: &str, blocker: &str) -> Json {
    let dependency = json!({"issue_id": key, "depends_on_id": blocker, "type": "blocks"});
    json!({"dependencies": [dependency]})
}

fn mutual_dependencies() -> [Json; 2] {
    [
        record("ex-a", "A", blocked_by("ex-a", "ex-b")),
        record("ex-b", "B", blocked_by("ex-b", "ex-a")),
    ]
}

fn imported_both_ways(
    sandbox: &Sandbox,
    name: &str,
    [a, b, both]: [&str; 3],
    records: [Json; 2],
) -> (Machine, Machine) {
    let first = sandbox.records(a, &records[..1]);
    let second = sandbox.records(b, &records[1..]);
    let together = sandbox.records(both, &records);
    let split = machine(sandbox, &format!("{name}-split"));
    split.bead(["import", first.to_str().unwrap()]);
    split.bead(["import", second.to_str().unwrap()]);
    let one = machine(sandbox, &format!("{name}-one"));
    one.bead(["import", together.to_str().unwrap()]);
    (split, one)
}

#[test]
fn incremental_mutual_import_matches_one_shot() {
    let sandbox = crate::sandbox();
    let (split, one) = imported_both_ways(
        &sandbox,
        "mutual",
        ["a.jsonl", "b.jsonl", "both.jsonl"],
        mutual_dependencies(),
    );
    let blocks = |id: &str| vec![(id.to_owned(), "blocks".to_owned())];
    assert_eq!(edges(&split, "ex-a"), blocks("ex-b"));
    assert_eq!(edges(&one, "ex-a"), blocks("ex-b"));
    assert_eq!(edges(&split, "ex-b"), blocks("ex-a"));
    assert_eq!(edges(&one, "ex-b"), blocks("ex-a"));
    assert_eq!(split.ready(), one.ready());
    assert_eq!(split.ready(), BTreeSet::new());
}

#[test]
fn dangling_dependency_can_be_retracted_before_its_target_exists() {
    let sandbox = crate::sandbox();
    let [dangling, target] = mutual_dependencies();
    let a = sandbox.records("a.jsonl", &[dangling]);
    let cleared = sandbox.records("cleared.jsonl", &[record("ex-a", "A", json!({}))]);
    let b = sandbox.records("b.jsonl", &[target]);

    let retracted = machine(&sandbox, "retracted");
    retracted.bead(["import", a.to_str().unwrap()]);
    let removed = retracted.run(["dep", "remove", "ex-a", "ex-b", "--json"]);
    assert_eq!(removed.returncode(), 0, "dep remove: {}", removed.stderr);
    retracted.bead(["import", b.to_str().unwrap()]);
    let check = |machine: &Machine, step: &str| {
        assert_eq!(
            machine.show("ex-a").get("dependencies"),
            Some(&Json::Array(Vec::new())),
            "{step}"
        );
        let ready = machine.ready();
        assert!(ready.contains("ex-a"), "{step}: {ready:?}");
        assert!(!ready.contains("ex-b"), "{step}: {ready:?}");
        let cycles = machine.bead(["dep", "cycles"]).unwrap();
        assert_eq!(cycles["count"].as_i64(), Some(0), "{step}: {cycles:?}");
    };
    check(&retracted, "dep remove");

    let reimported = machine(&sandbox, "reimport");
    for file in [&a, &cleared, &b] {
        reimported.bead(["import", file.to_str().unwrap()]);
    }
    check(&reimported, "reimport");
}

#[test]
fn invalid_import_fails_instead_of_counting_an_inert_event() {
    let (sandbox, machine) = crate::tracker("invalid-import");
    let invalid = record("ex-invalid", "discarded", json!({"status": "NOT A STATUS"}));
    let source = sandbox.records("invalid.jsonl", &[invalid]);
    let imported = machine.run(["import", &source.display().to_string(), "--json"]);
    assert_ne!(imported.returncode(), 0, "{}", imported.stdout);
    let error = strict_json(&imported.stderr)["error"].clone();
    assert_eq!(error["code"].as_str(), Some("VALIDATION"), "{error:?}");
    assert_eq!(machine.bead(["info"]).unwrap()["integrity"], json!([]));
}

#[test]
fn nullable_import_values_do_not_crash_render_or_export() {
    let (sandbox, machine) = crate::tracker("nullable");
    let commented = record(
        "ex-null",
        "nullable comment",
        json!({"comments": [{"id": 1, "author": null, "text": "hello", "created_at": null}]}),
    );
    let comments = sandbox.records("nullable-comment.jsonl", &[commented]);
    let imported = machine.run(["import", &comments.display().to_string(), "--json"]);
    imported.assert_ok();
    for args in [["show", "ex-null"], ["comments", "ex-null"]] {
        let result = machine.run(args);
        assert_eq!(result.returncode(), 0, "{args:?}: {}", result.stderr);
    }

    let depending = record(
        "ex-deps",
        "nullable dependency",
        json!({"dependencies": [
            {"issue_id": "ex-deps", "depends_on_id": "missing", "type": null},
            {"issue_id": "ex-deps", "depends_on_id": "missing", "type": "blocks"}
        ]}),
    );
    let dependencies = sandbox.records("nullable-dependencies.jsonl", &[depending]);
    let imported = machine.run(["import", &dependencies.display().to_string(), "--json"]);
    imported.assert_ok();
    let exported = machine.run(["export"]);
    exported.assert_ok();
}

#[test]
fn a_record_without_a_creation_time_is_not_imported() {
    let (sandbox, machine) = crate::tracker("u09-created");
    machine.bead(["create", "listed first"]);
    let untimed = record("ex-untimed", "no time", json!({"created_at": null}));
    let source = sandbox.records("no-creation-time.jsonl", &[untimed]);
    let imported = machine.run(["import", &source.display().to_string(), "--json"]);
    assert_eq!(imported.returncode(), 1, "{}", imported.stdout);
    let hint = beadroll_core::code::Code::Validation.spec().default_hint;
    assert_eq!(
        strict_json(&imported.stderr)["error"],
        json!({
            "code": "VALIDATION",
            "message": "record 'ex-untimed' cannot be imported: field 'created_at' cannot be cleared",
            "retryable": false,
            "hint": hint
        })
    );
    let listed = machine.bead(["list"]).unwrap();
    let issues = listed["issues"].as_array().expect("issues");
    let titles: Vec<Option<&str>> = issues.iter().map(|i| i["title"].as_str()).collect();
    assert_eq!(titles, [Some("listed first")]);
}

#[test]
fn an_escaped_lone_surrogate_fails_the_import_wherever_it_is() {
    let (sandbox, machine) = crate::tracker("u11-surrogate");
    let good = record_text(json!({"id": "ex-fine", "title": "fine"}), json!({}));
    let escape = |unit: u32| format!(r"\u{unit:04x}");
    let lone = |line: String, surrogate: u32| {
        let stand_in = escape(u32::from(STAND_IN));
        assert!(line.contains(&stand_in), "{line}");
        line.replace(&stand_in, &escape(surrogate))
    };
    let title = record_text(
        json!({"id": "ex-1"}),
        json!({"title": (format!("a{STAND_IN}"))}),
    );
    let dropped = record_text(
        json!({"id": "ex-2", "title": "b"}),
        json!({"source_repo_path": (STAND_IN.to_string())}),
    );
    let cases = [
        ("title", lone(title, 0xD800)),
        ("dropped", lone(dropped, 0xDC00)),
    ];
    for (name, bad) in cases {
        let source = sandbox.root().join(format!("{name}.jsonl"));
        std::fs::write(&source, format!("{good}\n{bad}\n")).unwrap();
        let imported = machine.run(["import", &source.display().to_string(), "--json"]);
        assert_eq!(imported.returncode(), 1, "{name}: {}", imported.stdout);
        let error = strict_json(&imported.stderr)["error"].clone();
        assert_eq!(error["code"], json!("VALIDATION"), "{name}: {error:?}");
        let message = error["message"].as_str().unwrap_or_default();
        let expected = format!("{}:2 is not valid JSONL: ", source.display());
        assert!(message.starts_with(&expected), "{name}: {message}");
    }
    assert_eq!(machine.bead(["list"]).unwrap()["issues"], json!([]));
}

fn issue(id: &str, title: &str) -> Object {
    let record = json!({
        "id": id, "title": title, "status": "open", "priority": 2, "issue_type": "task",
        "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
        "created_by": "seed"
    });
    record.as_object().unwrap().clone()
}

#[test]
fn incremental_import_resolves_late_dependency_target() {
    let sandbox = crate::sandbox();
    let dep = json!({
        "issue_id": "ex-a", "depends_on_id": "ex-b", "type": "blocks",
        "created_at": "2026-01-01T00:00:00Z", "created_by": "seed",
        "metadata": "{}", "thread_id": ""
    });
    let mut issue_a = issue("ex-a", "A");
    issue_a.insert("dependencies".into(), json!([dep]));
    let (split, one) = imported_both_ways(
        &sandbox,
        "q06",
        ["q06-a.jsonl", "q06-b.jsonl", "q06-all.jsonl"],
        [Json::from(issue_a), Json::from(issue("ex-b", "B"))],
    );

    assert_eq!(
        split.export(),
        one.export(),
        "interchange data should already agree"
    );
    let (split_a, one_a) = (split.show("ex-a"), one.show("ex-a"));
    assert_eq!(
        json_member(&split_a, "dependencies"),
        json_member(&one_a, "dependencies")
    );
    assert_eq!(
        json_member(&split_a, "blocked"),
        json_member(&one_a, "blocked")
    );
    assert_eq!(split.ready(), one.ready());
}

#[test]
fn reserved_dangling_extra_cannot_crash_export() {
    let (sandbox, a) = crate::tracker("q10-import");
    let record = json!({
        "id": "ex-one", "title": "one", "status": "open", "priority": 2,
        "issue_type": "task", "_dangling_dependencies": "user supplied"
    });
    let path = sandbox.records("q10.jsonl", &[record]);
    a.bead(["import", path.to_str().unwrap()]);
    let exported = a.run(["export"]);
    let exported = exported.assert_json();
    assert_eq!(exported["_dangling_dependencies"], json!("user supplied"));
}

fn first_comment_id(export: &str, key: &str) -> Json {
    let record = export
        .lines()
        .map(|line| parse_json(line).unwrap_or_else(|error| panic!("not JSON ({error}): {line}")))
        .find(|record| record.get("id").expect("a record's id").as_str() == Some(key))
        .unwrap_or_else(|| panic!("no record of {key} in {export}"));
    let comment = &record["comments"][0];
    let id = comment.get("id").cloned();
    id.unwrap_or_else(|| panic!("no first comment id in {record:?}"))
}

#[test]
fn importing_legacy_comment_does_not_renumber_existing_local_comment() {
    let sandbox = crate::sandbox();
    let (a, key) = published_issue(&sandbox);
    a.bead(["comments", "add", &key, "existing local comment"]);
    let before = first_comment_id(&a.export(), &key);
    let legacy = json!({
        "id": "re-legacy",
        "title": "legacy issue",
        "status": "open",
        "priority": 2,
        "issue_type": "task",
        "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-01T00:00:00Z",
        "created_by": "audit",
        "comments": [{
            "id": 41,
            "issue_id": "re-legacy",
            "author": "audit",
            "text": "legacy",
            "created_at": "2026-01-01T00:00:00Z"
        }]
    });
    let src = sandbox.records("legacy.jsonl", &[legacy]);
    a.bead(["import", src.to_str().expect("a UTF-8 path")]);
    let after = first_comment_id(&a.export(), &key);
    assert_eq!(
        after, before,
        "single-machine import renumbered an already exported comment"
    );
}

#[test]
fn import_refuses_a_blank_title_and_a_dependency_of_another_record() {
    let (sandbox, machine) = crate::tracker("refusals");
    let dependency = json!({"issue_id": "ex-a", "depends_on_id": "ex-x", "type": "blocks"});
    let cases = [
        (
            "blank",
            vec![record("ex-a", "   ", json!({}))],
            "has no title",
        ),
        ("empty", vec![record("ex-a", "", json!({}))], "has no title"),
        (
            "elsewhere",
            vec![
                record("ex-a", "a", json!({})),
                record("ex-b", "b", json!({"dependencies": [dependency]})),
            ],
            "lists a dependency of 'ex-a'",
        ),
    ];
    for (name, records, said) in cases {
        let file = sandbox.records(&format!("{name}.jsonl"), &records);
        let imported = machine.run(["import", file.to_str().unwrap(), "--json"]);
        assert_eq!(code(&imported), "VALIDATION", "{name}: {}", imported.stderr);
        assert!(
            imported.stderr.contains(said),
            "{name}: {}",
            imported.stderr
        );
    }
    let listed = machine
        .bead(["list", "--all", "--limit", "0"])
        .expect("a list");
    assert_eq!(listed["total"], json!(0), "{listed:?}");
}

#[test]
fn memories_and_records_without_a_prefix_are_refused() {
    let sandbox = crate::sandbox();
    let mut memory = record("ex-9", "a memory", json!({}));
    if let Json::Object(members) = &mut memory {
        members.insert("_type".into(), json!("memory"));
    }
    let cases = [
        ("memory", memory, "memory"),
        ("unprefixed", record("-1", "x", json!({})), "no prefix"),
    ];
    for (name, record, said) in cases {
        let file = sandbox.records(&format!("{name}.jsonl"), &[record]);
        let machine = beadroll_test_support::Machine::new(&sandbox, name);
        let run = machine.run(["init", "--import", file.to_str().unwrap(), "--json"]);
        assert_eq!(code(&run), "VALIDATION", "{name}: {}", run.stderr);
        assert!(run.stderr.contains(said), "{name}: {}", run.stderr);
    }
}

#[test]
fn a_reimport_that_takes_back_a_dependency_says_so() {
    let (sandbox, machine) = crate::tracker("retract");
    let with = sandbox.records(
        "with.jsonl",
        &[record("ex-7", "seven", blocked_by("ex-7", "ex-99"))],
    );
    let without = sandbox.records("without.jsonl", &[record("ex-7", "seven", json!({}))]);
    machine.bead(["import", with.to_str().unwrap()]);
    let again = machine.bead(["import", without.to_str().unwrap()]).unwrap();
    assert_eq!(again["imported"], json!(0), "{again:?}");
    assert_eq!(again["taken_back"], json!(1), "{again:?}");
    let human = machine.run(["import", without.to_str().unwrap()]);
    assert_eq!(
        human.stdout.trim(),
        "Imported 0 issues",
        "nothing left to take back: {}",
        human.stdout
    );
}

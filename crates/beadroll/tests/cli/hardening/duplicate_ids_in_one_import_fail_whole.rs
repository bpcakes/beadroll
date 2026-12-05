use beadroll_test_support::{Machine, Sandbox, code, json, json_ids, last_line};

use crate::commands::fixtures::record;

fn setup(sandbox: &Sandbox) -> Machine {
    let m = Machine::new(sandbox, "g33");
    m.bead(["init", "--prefix", "ex"]);
    m
}

fn sorted_ids(m: &Machine) -> Vec<String> {
    let listed = m.bead(["list", "--all", "--limit", "0"]).unwrap();
    let mut ids = json_ids(&listed["issues"]);
    ids.sort();
    ids
}

#[test]
fn duplicate_ids_in_one_import_fail_whole() {
    let sandbox = crate::sandbox();
    let m = setup(&sandbox);
    let records = [
        record("ex-a", "first", json!({})),
        record("ex-a", "second", json!({})),
    ];
    let path = sandbox.records("dup.jsonl", &records);
    let proc = m.run(["import", path.to_str().unwrap(), "--json"]);
    assert!(
        !proc.crashed(),
        "import crashed: {}",
        last_line(&proc.stderr)
    );
    assert_ne!(
        proc.returncode(),
        0,
        "import with a repeated id was accepted: {}",
        proc.stdout.trim()
    );
    assert_eq!(code(&proc), "VALIDATION");
    let listed = m.bead(["list", "--all", "--limit", "0"]).unwrap();
    assert_eq!(listed["total"].as_i64(), Some(0), "{listed:?}");
}

#[test]
fn concatenated_export_does_not_double_issues_or_unblock_them() {
    let sandbox = crate::sandbox();
    let m = setup(&sandbox);
    let blocked = json!({"dependencies": [{"depends_on_id": "ex-x", "type": "blocks"}]});
    let one = [record("ex-x", "x", json!({})), record("ex-y", "y", blocked)];
    let twice = [one.clone(), one.clone()].concat();
    let path = sandbox.records("twice.jsonl", &twice);
    let proc = m.run(["import", path.to_str().unwrap(), "--json"]);
    assert!(
        !proc.crashed(),
        "import crashed: {}",
        last_line(&proc.stderr)
    );
    assert_eq!(code(&proc), "VALIDATION", "{}", proc.stdout.trim());
    assert_eq!(sorted_ids(&m), Vec::<String>::new());
    let path = sandbox.records("once.jsonl", &one);
    let imported = m.bead(["import", path.to_str().unwrap()]).unwrap();
    assert_eq!(imported["imported"].as_i64(), Some(2), "{imported:?}");
    assert!(!m.ready().contains("ex-y"));
    assert_eq!(sorted_ids(&m), ["ex-x", "ex-y"]);
}

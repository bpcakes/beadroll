use beadroll_test_support::{Json, Machine, code, json_line};

use crate::fixtures::beads_record;

fn record(key: &str, depends_on: &[(&str, &str)]) -> Json {
    beads_record(key, &key.to_uppercase(), depends_on)
}

#[test]
fn import_refuses_a_self_dependency_whole() {
    let sandbox = crate::sandbox();
    let machine = Machine::new(&sandbox, "self");
    machine.bead(["init", "--prefix", "ex"]);
    for (n, kind) in ["blocks", "related", "parent-child"]
        .into_iter()
        .enumerate()
    {
        let path = sandbox.root().join(format!("self-{kind}.jsonl"));
        let (ok, own) = (format!("ex-ok{n}"), format!("ex-a{n}"));
        let text = json_line(&record(&ok, &[])) + "\n" + &json_line(&record(&own, &[(&own, kind)]));
        std::fs::write(&path, text + "\n").unwrap();
        let path = path.to_str().expect("a UTF-8 path");
        let proc = machine.run(["import", path, "--json"]);
        assert_ne!(
            proc.returncode(),
            0,
            "a {kind} self-dependency was imported: {}",
            proc.stdout
        );
        assert_eq!(code(&proc), "VALIDATION", "{kind}");
        let listed = machine.bead(["list", "--all", "--limit", "0"]);
        let listed = listed.expect("a listing");
        assert_eq!(
            listed.get("total"),
            Some(&Json::from(0)),
            "{kind}: a failed import wrote records"
        );
    }
    let cycles = machine.bead(["dep", "cycles"]).expect("a report of cycles");
    assert_eq!(
        cycles.get("count"),
        Some(&Json::from(0)),
        "imported self-dependencies form cycles"
    );
}

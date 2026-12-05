use std::path::PathBuf;

use beadroll_test_support::{Json, Machine, Sandbox, converge, json, json_line, parse_json};

fn record(key: &str, depends_on: &[&str]) -> Json {
    let title = key.to_uppercase();
    let mut record = json!({
        "id": key,
        "title": title,
        "status": "open",
        "priority": 2,
        "issue_type": "task",
        "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-01T00:00:00Z",
        "created_by": "seed",
    });
    if let (false, Json::Object(members)) = (depends_on.is_empty(), &mut record) {
        let dependencies = depends_on
            .iter()
            .map(|&target| json!({"issue_id": key, "depends_on_id": target, "type": "blocks"}))
            .collect();
        members.insert("dependencies".into(), Json::Array(dependencies));
    }
    record
}

fn path(sandbox: &Sandbox, name: &str) -> PathBuf {
    sandbox.root().join(format!("{name}.jsonl"))
}

fn setup(sandbox: &Sandbox) {
    let (a, b) = (record("ex-a", &["ex-b"]), record("ex-b", &[]));
    for (name, records) in [("a", vec![&a]), ("b", vec![&b]), ("ab", vec![&a, &b])] {
        let text: String = records.into_iter().map(|r| json_line(r) + "\n").collect();
        std::fs::write(path(sandbox, name), text).unwrap();
    }
}

fn file(sandbox: &Sandbox, name: &str) -> String {
    let path = path(sandbox, name);
    path.to_str().expect("a UTF-8 path").to_owned()
}

fn dependency(machine: &Machine, key: &str) -> Json {
    let export = machine.export();
    let record = export
        .lines()
        .map(|line| parse_json(line).unwrap_or_else(|error| panic!("{error}: {line}")))
        .find(|r| r.get("id").expect("an exported id").as_str() == Some(key));
    let record = record.unwrap_or_else(|| panic!("no {key} in the export: {export}"));
    let dependencies = record.get("dependencies").and_then(Json::as_array);
    let first = dependencies.and_then(|d| d.first());
    first
        .unwrap_or_else(|| panic!("{key} exports no dependency: {record:?}"))
        .clone()
}

fn is_string(dependency: &Json, key: &str) -> bool {
    let value = dependency.get(key);
    let value = value.unwrap_or_else(|| panic!("no {key} in {dependency:?}"));
    value.as_str().is_some()
}

#[test]
fn incremental_import_stamps_the_dependency_like_one_shot() {
    let sandbox = crate::sandbox();
    setup(&sandbox);
    let split = Machine::new(&sandbox, "split");
    split.bead(["init", "--prefix", "ex"]);
    split.bead(["import", &file(&sandbox, "a")]);
    split.bead(["import", &file(&sandbox, "b")]);
    let one = Machine::new(&sandbox, "one");
    one.bead(["init", "--prefix", "ex"]);
    one.bead(["import", &file(&sandbox, "ab")]);
    assert!(is_string(&dependency(&one, "ex-a"), "created_at"));
    assert!(is_string(&dependency(&one, "ex-a"), "created_by"));
    let dep = dependency(&split, "ex-a");
    assert!(
        is_string(&dep, "created_at"),
        "incremental import exported a null created_at: {dep:?}"
    );
    assert!(
        is_string(&dep, "created_by"),
        "incremental import exported a null created_by: {dep:?}"
    );
}

#[test]
fn target_imported_on_another_machine_stamps_the_dependency() {
    let sandbox = crate::sandbox();
    setup(&sandbox);
    let (x, y) = (Machine::new(&sandbox, "x"), Machine::new(&sandbox, "y"));
    x.bead(["init", "--prefix", "ex"]);
    x.bead(["sync"]);
    y.bead(["sync"]);
    x.bead(["import", &file(&sandbox, "a")]);
    y.bead(["import", &file(&sandbox, "b")]);
    converge(&[&x, &y]);
    let dep = dependency(&x, "ex-a");
    assert_eq!(dep.get("depends_on_id"), Some(&Json::from("ex-b")));
    assert!(
        is_string(&dep, "created_at"),
        "the synced dependency exported a null created_at: {dep:?}"
    );
    assert!(
        is_string(&dep, "created_by"),
        "the synced dependency exported a null created_by: {dep:?}"
    );
}

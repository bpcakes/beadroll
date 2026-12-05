use beadroll_test_support::{Json, Machine, Sandbox, converge, json, path_text};

fn record(key: &str, depends_on: &[&str]) -> Json {
    let mut record = json!({
        "id": key,
        "title": (key.to_uppercase()),
        "status": "open",
        "priority": 2,
        "issue_type": "task",
        "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-01T00:00:00Z",
        "created_by": "seed",
    });
    if !depends_on.is_empty() {
        let dependencies: Vec<Json> = depends_on
            .iter()
            .map(|d| json!({"issue_id": key, "depends_on_id": (*d), "type": "blocks"}))
            .collect();
        match &mut record {
            Json::Object(members) => members.insert("dependencies".into(), dependencies.into()),
            other => panic!("{other:?} is not an object"),
        };
    }
    record
}

fn edges(machine: &Machine, key: &str) -> Vec<(String, String)> {
    let shown = machine.show(key);
    let Some(dependencies) = shown.get("dependencies") else {
        return Vec::new();
    };
    let dependencies = dependencies
        .as_array()
        .unwrap_or_else(|| panic!("dependencies that are not a list: {shown:?}"));
    let member = |dependency: &Json, name: &str| {
        let value = dependency.get(name).and_then(Json::as_str);
        let value = value.unwrap_or_else(|| panic!("no {name} in {dependency:?}"));
        value.to_owned()
    };
    let mut edges: Vec<(String, String)> = dependencies
        .iter()
        .map(|d| (member(d, "id"), member(d, "dependency_type")))
        .collect();
    edges.sort();
    edges
}

fn pair(sandbox: &Sandbox) -> (Machine, Machine) {
    let m1 = Machine::new(sandbox, "m1");
    m1.bead(["init", "--prefix", "ex"]);
    m1.bead([
        "import",
        path_text(&sandbox.records("a.jsonl", &[record("ex-a", &["ex-b"])])),
    ]);
    m1.bead(["sync"]);
    let m2 = Machine::new(sandbox, "m2");
    m2.bead(["sync"]);
    (m1, m2)
}

#[test]
fn dep_remove_of_a_dangling_key_survives_a_concurrent_target_import() {
    let sandbox = crate::sandbox();
    let (m1, m2) = pair(&sandbox);
    let none: Vec<(String, String)> = Vec::new();
    m2.bead([
        "import",
        path_text(&sandbox.records("b.jsonl", &[record("ex-b", &["ex-a"])])),
    ]);
    m1.bead(["dep", "remove", "ex-a", "ex-b"]);
    assert_eq!(edges(&m1, "ex-a"), none);
    converge(&[&m1, &m2]);
    assert_eq!(
        edges(&m1, "ex-a"),
        none,
        "the dependency m1 took back came back once the concurrent import of ex-b was merged"
    );
    let ready = m1.ready();
    assert!(ready.contains("ex-a"), "ex-a is not in {ready:?}");
    let cycles = m1.bead(["dep", "cycles"]).expect("the cycles");
    let count = cycles
        .get("count")
        .unwrap_or_else(|| panic!("no count in {cycles:?}"));
    assert_eq!(count, &Json::from(0));
}

#[test]
fn reimport_that_drops_the_dependency_survives_a_concurrent_target_import() {
    let sandbox = crate::sandbox();
    let (m1, m2) = pair(&sandbox);
    m2.bead([
        "import",
        path_text(&sandbox.records("b.jsonl", &[record("ex-b", &[])])),
    ]);
    m1.bead([
        "import",
        path_text(&sandbox.records("cleared.jsonl", &[record("ex-a", &[])])),
    ]);
    converge(&[&m1, &m2]);
    assert_eq!(
        edges(&m2, "ex-a"),
        Vec::<(String, String)>::new(),
        "the re-import's retraction was undone by the concurrent import of its target"
    );
}

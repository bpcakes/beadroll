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
        let dependencies = depends_on
            .iter()
            .map(|d| json!({"issue_id": key, "depends_on_id": (*d), "type": "blocks"}))
            .collect::<Vec<_>>();
        let Json::Object(members) = &mut record else {
            unreachable!("a record is an object")
        };
        members.insert("dependencies".into(), Json::Array(dependencies));
    }
    record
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
    assert_eq!(edges(&m2, "ex-a"), []);
    (m1, m2)
}

fn edges(machine: &Machine, key: &str) -> Vec<(String, String)> {
    let shown = machine.show(key);
    let text = |value: &Json| value.as_str().expect("a string").to_owned();
    let mut edges: Vec<(String, String)> =
        shown.get("dependencies").map_or_else(Vec::new, |deps| {
            let deps = deps.as_array().expect("dependencies are a list");
            deps.iter()
                .map(|d| (text(&d["id"]), text(&d["dependency_type"])))
                .collect()
        });
    edges.sort();
    edges
}

fn unseen(machine: &Machine, key: &str) {
    let run = machine.run(["show", key, "--json"]);
    assert_ne!(run.returncode(), 0, "{} already has {key}", machine.name());
}

fn blocks(id: &str) -> Vec<(String, String)> {
    vec![(id.to_owned(), "blocks".to_owned())]
}

#[test]
fn key_retraction_that_sorts_first_holds() {
    let sandbox = crate::sandbox();
    let (m1, m2) = pair(&sandbox);
    unseen(&m1, "ex-b");
    m1.bead(["dep", "remove", "ex-a", "ex-b"]);
    m2.bead([
        "import",
        path_text(&sandbox.records("b.jsonl", &[record("ex-b", &["ex-a"])])),
    ]);
    converge(&[&m1, &m2]);
    assert_eq!(edges(&m1, "ex-a"), []);
    assert_eq!(edges(&m2, "ex-a"), []);
    let cycles = m2.bead(["dep", "cycles"]).expect("dep cycles");
    assert_eq!(cycles["count"].as_i64(), Some(0), "{cycles:?}");
}

#[test]
fn uid_retraction_after_the_target_arrived_holds() {
    let sandbox = crate::sandbox();
    let (m1, m2) = pair(&sandbox);
    m2.bead([
        "import",
        path_text(&sandbox.records("b.jsonl", &[record("ex-b", &["ex-a"])])),
    ]);
    m2.bead(["sync"]);
    m1.bead(["sync"]);
    assert_eq!(edges(&m1, "ex-a"), blocks("ex-b"));
    m1.bead(["dep", "remove", "ex-a", "ex-b"]);
    converge(&[&m1, &m2]);
    assert_eq!(edges(&m1, "ex-a"), []);
    assert_eq!(edges(&m2, "ex-a"), []);
}

#[test]
fn concurrent_explicit_add_survives_a_key_retraction() {
    let sandbox = crate::sandbox();
    let (m1, m2) = pair(&sandbox);
    m2.bead([
        "import",
        path_text(&sandbox.records("b.jsonl", &[record("ex-b", &[])])),
    ]);
    m2.bead(["dep", "remove", "ex-a", "ex-b"]);
    m2.bead(["dep", "add", "ex-a", "ex-b"]);
    unseen(&m1, "ex-b");
    m1.bead(["dep", "remove", "ex-a", "ex-b"]);
    converge(&[&m1, &m2]);
    assert_eq!(edges(&m1, "ex-a"), blocks("ex-b"));
    assert_eq!(edges(&m2, "ex-a"), blocks("ex-b"));
}

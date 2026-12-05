use beadroll_test_support::{Json, Machine, Sandbox, converge, json, json_line, printed_id};

fn record(key: &str, title: &str, depends_on: Option<&str>, kind: &str) -> Json {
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
    if let (Some(depends_on), Json::Object(members)) = (depends_on, &mut record) {
        let dependency = json!({"issue_id": key, "depends_on_id": depends_on, "type": kind});
        members.insert("dependencies".into(), Json::Array(vec![dependency]));
    }
    record
}

fn line(record: &Json) -> String {
    json_line(record) + "\n"
}

fn listed(issue: &Json) -> &[Json] {
    let listed = issue.get("dependencies").and_then(Json::as_array);
    listed.unwrap_or_else(|| panic!("no dependencies in {issue:?}"))
}

fn text(dependency: &Json, key: &str) -> String {
    let value = dependency.get(key).and_then(Json::as_str);
    value
        .unwrap_or_else(|| panic!("no {key} in {dependency:?}"))
        .to_owned()
}

fn dependencies(issue: &Json) -> Vec<(String, String)> {
    let pair = |d: &Json| (text(d, "id"), text(d, "dependency_type"));
    listed(issue).iter().map(pair).collect()
}

fn dependency_ids(issue: &Json) -> Vec<String> {
    listed(issue).iter().map(|d| text(d, "id")).collect()
}

struct Machines {
    m1: Machine,
    m2: Machine,
    m3: Machine,
    q: String,
}

fn machines(sandbox: &Sandbox, kind: &str) -> Machines {
    let (a, b) = (
        sandbox.root().join("a.jsonl"),
        sandbox.root().join("b.jsonl"),
    );
    std::fs::write(&a, line(&record("ex-a", "A", Some("ex-b"), kind))).unwrap();
    std::fs::write(&b, line(&record("ex-b", "B", None, "blocks"))).unwrap();
    let (a, b) = (a.to_str().unwrap(), b.to_str().unwrap());
    let m1 = Machine::new(sandbox, "m1");
    m1.bead(["init", "--prefix", "ex"]);
    m1.bead(["import", a]);
    let q = printed_id(m1.bead(["create", "Q"]));
    m1.bead(["sync"]);
    let (m2, m3) = (Machine::new(sandbox, "m2"), Machine::new(sandbox, "m3"));
    m2.bead(["sync"]);
    m3.bead(["sync"]);
    m3.bead(["import", b]);
    m2.bead(["import", b]);
    assert_eq!(
        dependencies(&m2.show("ex-a")),
        [("ex-b".to_owned(), kind.to_owned())]
    );
    Machines { m1, m2, m3, q }
}

#[test]
fn dep_remove_of_an_imported_dependency_survives_the_merge() {
    let sandbox = crate::sandbox();
    let Machines { m1, m2, m3, .. } = machines(&sandbox, "blocks");
    m2.bead(["dep", "remove", "ex-a", "ex-b"]);
    let none = Json::Array(Vec::new());
    assert_eq!(m2.show("ex-a").get("dependencies"), Some(&none));
    converge(&[&m1, &m2, &m3]);
    let listed = m2
        .bead(["list", "--all", "--limit", "0"])
        .expect("a listing");
    let issues = listed["issues"].as_array().expect("the listing's issues");
    assert_eq!(issues.len(), 4);
    assert_eq!(
        m2.show("ex-a").get("dependencies"),
        Some(&none),
        "the imported dependency m2 took back is live again, bound to the other copy of ex-b"
    );
    assert!(m2.ready().contains("ex-a"));
}

#[test]
fn reparenting_away_from_an_imported_parent_survives_the_merge() {
    let sandbox = crate::sandbox();
    let Machines { m1, m2, m3, q } = machines(&sandbox, "parent-child");
    m2.bead(["update", "ex-a", "--parent", &q]);
    assert_eq!(dependency_ids(&m2.show("ex-a")), std::slice::from_ref(&q));
    converge(&[&m1, &m2, &m3]);
    assert_eq!(
        dependency_ids(&m2.show("ex-a")),
        [q],
        "the imported parent m2 moved ex-a away from is a parent again after the merge"
    );
}

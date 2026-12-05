use beadroll_test_support::{Json, Machine, json, json_line};

#[test]
fn show_and_dep_list_report_an_unresolved_imported_dependency() {
    let sandbox = crate::sandbox();
    let rec = json!({
        "id": "ex-a",
        "title": "A",
        "status": "open",
        "priority": 2,
        "issue_type": "task",
        "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-01T00:00:00Z",
        "created_by": "seed",
        "dependencies": [
            {"issue_id": "ex-a", "depends_on_id": "ex-b", "type": "blocks"},
            {"issue_id": "ex-a", "depends_on_id": "ex-b", "type": null}
        ],
    });
    let path = sandbox.root().join("a.jsonl");
    std::fs::write(&path, json_line(&rec) + "\n").unwrap();
    let machine = Machine::new(&sandbox, "vis");
    machine.bead(["init", "--prefix", "ex"]);
    machine.bead(["import", path.to_str().expect("a UTF-8 path")]);

    assert!(machine.export().contains("ex-b"));
    assert!(machine.ready().contains("ex-a"));
    let shown = json_line(&machine.show("ex-a"));
    assert!(
        shown.contains("ex-b"),
        "show --json hides the pending imported dependency: {shown}"
    );
    let listed = machine.bead(["dep", "list", "ex-a"]).unwrap_or(Json::Null);
    let listed = json_line(&listed);
    assert!(
        listed.contains("ex-b"),
        "dep list --json hides it: {listed}"
    );
    let human = machine.run(["show", "ex-a"]);
    assert_eq!(human.returncode(), 0, "{}", human.stderr);
    assert_eq!(
        human.stdout.matches("ex-b").count(),
        1,
        "human show hides it (or lists it twice): {}",
        human.stdout
    );
    let human_list = machine.run(["dep", "list", "ex-a"]);
    assert!(
        human_list.stdout.contains("ex-b"),
        "human dep list hides it: {}",
        human_list.stdout
    );
    let removed = machine.bead(["dep", "remove", "ex-a", "ex-b"]);
    let removed = removed.expect("dep remove prints the dependency");
    assert_eq!(removed.get("depends_on_id"), Some(&Json::from("ex-b")));
    assert!(
        !json_line(&machine.show("ex-a")).contains("ex-b"),
        "the retracted dependency is still shown"
    );
}

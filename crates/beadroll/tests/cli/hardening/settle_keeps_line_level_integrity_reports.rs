use beadroll_test_support::{Json, Machine, segments_in};

fn problems(machine: &Machine) -> Vec<Json> {
    let info = machine.bead(["info"]).expect("bead info prints a record");
    let integrity = info.get("integrity").expect("info's integrity");
    let rows = integrity.as_array().expect("a list");
    rows.iter()
        .map(|row| row.get("problem").expect("a row's problem").clone())
        .collect()
}

#[test]
fn unreadable_line_stays_reported_when_a_duplicate_forces_a_rebuild() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "lr"]);
    a.bead(["create", "one"]);
    let info = a.bead(["info"]).expect("bead info prints a record");
    let own = info.get("machine").expect("info's machine");
    let own = own.as_str().expect("a machine id");
    let segment = segments_in(&a.store().join("events").join(own))
        .into_iter()
        .next()
        .expect("a segment of the machine's own journal");
    let text = std::fs::read_to_string(&segment).unwrap();
    let first_event = text.lines().next().expect("an event");
    let foreign = a.store().join("events/fffffff0/000001.jsonl");
    std::fs::create_dir(foreign.parent().unwrap()).unwrap();
    std::fs::write(&foreign, "not json\n{}\n").unwrap();
    let not_json = Json::from("line is not valid JSON");
    let alone = problems(&a);
    assert!(alone.contains(&not_json), "{alone:?}");
    std::fs::write(&foreign, format!("not json\n{first_event}\n")).unwrap();
    let with_copy = problems(&a);
    assert!(
        with_copy.contains(&not_json),
        "the damaged line is no longer reported once a copied event forces a rebuild: \
         {with_copy:?}"
    );
}

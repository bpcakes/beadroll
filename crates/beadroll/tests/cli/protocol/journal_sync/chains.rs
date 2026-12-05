use std::path::PathBuf;

use beadroll_test_support::{Json, Machine, json, parse_json};

fn last_segment(machine: &Machine) -> PathBuf {
    let folder = machine.store().join("events").join(machine.id());
    let mut segments = beadroll_test_support::segments_in(&folder);
    segments.pop().expect("a segment")
}

fn tail_of(machine: &Machine) -> String {
    let read = std::fs::read_to_string(last_segment(machine)).expect("the segment");
    let line = read.lines().last().expect("a record");
    let event = parse_json(line).expect("an event");
    event["id"].as_str().expect("an id").to_owned()
}

fn plant_cycle(machine: &Machine, on: &str) {
    let one = beadroll_test_support::events::id_at(1_790_000_000_001, 1);
    let two = beadroll_test_support::events::id_at(1_790_000_000_002, 2);
    let said = |id: &str, deps: Vec<&str>, text: &str| -> Json {
        let deps: Vec<Json> = deps.into_iter().map(Json::from).collect();
        json!({
            "v": 1, "id": id, "replica": "0000000f", "deps": deps,
            "actor": {"agent": "test", "thread": "f"},
            "op": "comment", "issue": on, "data": {"text": text}
        })
    };
    let lines = [
        said(&one, vec![on, &two], "one"),
        said(&two, vec![&one], "two"),
    ];
    let folder = machine.store().join("events").join("0000000f");
    beadroll_store::private_dir(&folder, &beadroll_store::Failpoints::none())
        .expect("the foreign journal's folder");
    let text = beadroll_store::encode_events(&lines).expect("journal lines");
    std::fs::write(folder.join("000001.jsonl"), text).expect("the foreign journal");
}

fn writes_apply(machine: &Machine) {
    let made = machine.bead(["create", "y"]).expect("an issue");
    let key = made["id"].as_str().expect("a key").to_owned();
    let shown = machine.show(&key);
    assert_eq!(shown["title"], Json::from("y"), "{shown:?}");
    let child = machine
        .bead(["create", "z", "--parent", &key])
        .expect("a child");
    assert_eq!(child["id"], Json::from(format!("{key}.1")), "{child:?}");
}

#[test]
fn a_write_beside_a_pending_cycle_builds_on_the_machines_last_record() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["create", "x"]);
    plant_cycle(&a, &tail_of(&a));
    writes_apply(&a);
}

#[test]
fn a_write_builds_on_the_last_record_where_the_clock_went_back() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["create", "x"]);
    let before = tail_of(&a);
    let back = a
        .cmd(["create", "w"])
        .env("BEAD_FAILPOINTS", "clock=offset(-1d)")
        .json();
    assert!(back.is_some(), "a create with the clock turned back");
    let tail = tail_of(&a);
    assert!(tail < before, "{tail} sorts after {before}");
    plant_cycle(&a, &tail);
    writes_apply(&a);
}

fn append_waiting(machine: &Machine, issue: &str) -> String {
    let tail = tail_of(machine);
    let waiting = beadroll_test_support::events::id_at(1_790_000_000_010, 10);
    let missing = beadroll_test_support::events::id_at(1_790_000_000_011, 11);
    let event = json!({
        "v": 1, "id": (waiting.as_str()), "replica": (machine.id().as_str()),
        "deps": [(tail.as_str()), (missing.as_str())],
        "actor": {"agent": "test", "thread": "a"},
        "op": "comment", "issue": issue, "data": {"text": "waits"}
    });
    let last = last_segment(machine);
    let mut text = std::fs::read(&last).expect("the segment");
    text.extend(beadroll_store::encode_events([&event]).expect("a journal line"));
    std::fs::write(&last, text).expect("the segment, appended to");
    waiting
}

#[test]
fn a_release_beside_a_waiting_last_event_builds_on_the_frontier_alone() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let made = a.bead(["create", "x"]).expect("an issue");
    let key = made["id"].as_str().expect("a key").to_owned();
    a.bead(["claim", &key]).expect("a claim");
    assert!(a.show(&key)["claim"]["owner"].as_str().is_some(), "claimed");
    let about = tail_of(&a);
    let waiting = append_waiting(&a, &about);
    let head = beadroll_test_support::events::id_at(1_790_000_000_012, 12);
    let said = |text: &str| -> Json {
        json!({
            "v": 1, "id": (head.as_str()), "replica": "0000000f", "deps": [(waiting.as_str())],
            "actor": {"agent": "test", "thread": "f"},
            "op": "comment", "issue": (about.as_str()), "data": {"text": text}
        })
    };
    let folder = a.store().join("events").join("0000000f");
    beadroll_store::private_dir(&folder, &beadroll_store::Failpoints::none())
        .expect("the foreign journal's folder");
    let lines = [said("one content"), said("another")];
    let text = beadroll_store::encode_events(&lines).expect("journal lines");
    std::fs::write(folder.join("000001.jsonl"), text).expect("the foreign journal");
    a.bead(["release", &key]).expect("a release");
    let shown = a.show(&key);
    assert!(shown["claim"]["owner"].as_str().is_none(), "{shown:?}");
}

use beadroll_test_support::events::{Event, id_at};
use beadroll_test_support::{Json, Machine, json};

use crate::fixtures::{last_event, last_own_segment, plant_comment_cycle, plant_foreign_comments};

fn tail_of(machine: &Machine) -> String {
    last_event(machine)["id"]
        .as_str()
        .expect("an id")
        .to_owned()
}

fn writes_apply(machine: &Machine) {
    let key = machine.create("y");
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
    let a = crate::rust_only(&sandbox, "a").initialized("ex");
    a.bead(["create", "x"]);
    let tail = tail_of(&a);
    plant_comment_cycle(&a, &tail, &tail);
    writes_apply(&a);
}

#[test]
fn a_write_builds_on_the_last_record_where_the_clock_went_back() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a").initialized("ex");
    a.bead(["create", "x"]);
    let before = tail_of(&a);
    let back = a
        .cmd(["create", "w"])
        .env("BEAD_FAILPOINTS", "clock=offset(-1d)")
        .json();
    assert!(back.is_some(), "a create with the clock turned back");
    let tail = tail_of(&a);
    assert!(tail < before, "{tail} sorts after {before}");
    plant_comment_cycle(&a, &tail, &tail);
    writes_apply(&a);
}

fn append_waiting(machine: &Machine, issue: &str) -> String {
    let tail = tail_of(machine);
    let waiting = id_at(1_790_000_000_010, 10);
    let missing = id_at(1_790_000_000_011, 11);
    let event = Event::new(&waiting, "comment")
        .replica(&machine.id())
        .actor(json!({"agent": "test", "thread": "a"}))
        .deps(&[tail, missing])
        .issue(issue)
        .data(json!({"text": "waits"}))
        .json();
    let last = last_own_segment(machine);
    let mut text = std::fs::read(&last).expect("the segment");
    text.extend(beadroll_store::encode_events([&event]).expect("a journal line"));
    std::fs::write(&last, text).expect("the segment, appended to");
    waiting
}

#[test]
fn a_release_beside_a_waiting_last_event_builds_on_the_frontier_alone() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a").initialized("ex");
    let key = a.create("x");
    a.bead(["claim", &key]).expect("a claim");
    assert!(a.show(&key)["claim"]["owner"].as_str().is_some(), "claimed");
    let about = tail_of(&a);
    let waiting = append_waiting(&a, &about);
    let head = id_at(1_790_000_000_012, 12);
    plant_foreign_comments(
        &a,
        &about,
        &[
            (&head, &[&waiting], "one content"),
            (&head, &[&waiting], "another"),
        ],
    );
    a.bead(["release", &key]).expect("a release");
    let shown = a.show(&key);
    assert!(shown["claim"]["owner"].as_str().is_none(), "{shown:?}");
}

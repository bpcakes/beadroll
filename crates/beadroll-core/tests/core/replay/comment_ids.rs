//! A comment's exported id survives what arrives later: a legacy import with the same id, or a
//! comment from another machine whose derived id collides with it and whose event id sorts after
//! it. Colliding derived ids are told apart by event ids alone, never by arrival order.

use beadroll_test_support::{Json, json};

use super::builders::{id_of, serial};

/// A legacy comment imported later with the id a comment made here already exports does not renumber
/// that comment.
#[test]
fn new_comment_integer_survives_collision_with_later_legacy_import() {
    let mut f = serial::Fixture::new();
    let (init, create) = f.base();
    let comment = f.event(
        "comment",
        "a",
        &[id_of(&create)],
        Some(id_of(&create)),
        json!({"text": "existing"}),
    );
    let events = vec![init, create, comment.clone()];
    let before = serial::replayed(&events)
        .hydrated()
        .unwrap()
        .export_records()[0]["comments"][0]["id"]
        .clone();
    let legacy = json!({"legacy_id": (before.clone()), "author": "legacy", "text": "legacy", "created_at": "2020-01-01T00:00:00Z"});
    let data = json!({"key": "ex-two", "fields": {"title": "imported"}, "comments": [legacy], "imported": true});
    let other = f.event("create", "a", &[id_of(&comment)], None, data);
    let after = serial::replayed(&[events, vec![other]].concat());
    let records = after.hydrated().unwrap().export_records();
    let record = records
        .iter()
        .find(|r| r["id"].as_str() == Some("ex-one"))
        .unwrap();
    let existing = &record["comments"][0]["id"];
    assert_eq!(
        *existing, before,
        "later imported legacy ID renumbers an already-exported bead comment"
    );
}

/// Two event ids whose comments derive the same exported id (`comment_id`: the first six bytes of
/// the SHA-256 of the id's text, modulo 2^47, counted from 2^47), found offline by cycle-finding
/// over ids of this shape. The first sorts before the second.
const COLLIDING: [&str; 2] = [
    "019a1111-2222-7000-8000-0d6e558ce628",
    "019a1111-2222-7000-8000-0f60b4311cdd",
];

/// Two comments, from two machines, whose derived ids collide: alone, each exports the same id;
/// together, whichever arrives first, the one whose event id sorts first keeps it and the other
/// counts on to the next. A comment exported first so keeps its id when the colliding comment that
/// arrives sorts after it, and gives it up when that one sorts first (a one-in-10^14 event, the
/// price of every machine exporting the pair alike whatever order it saw them in).
#[test]
fn colliding_derived_ids_are_told_apart_by_event_id_whatever_arrives_first() {
    let mut f = serial::Fixture::new();
    let (init, create) = f.base();
    let on = Some(id_of(&create));
    let comment = |id: &str, replica: &str, text: &str| {
        let data = json!({"text": text});
        serial::built(id, "comment", replica, &[id_of(&create)], on, data)
    };
    let first = comment(COLLIDING[0], "b", "sorts first");
    let second = comment(COLLIDING[1], "c", "sorts second");
    let alone = |event: &Json, text: &str| {
        let state = serial::replayed(&[init.clone(), create.clone(), event.clone()]);
        serial::exported_comment(&state, "ex-one", text).as_i64()
    };
    let derived = alone(&first, "sorts first").expect("a derived id is a number");
    assert_eq!(
        alone(&second, "sorts second"),
        Some(derived),
        "{COLLIDING:?} no longer derive one id: find a pair that does"
    );
    for (arriving, arrival) in [
        ("in order", [&first, &second]),
        ("reversed", [&second, &first]),
    ] {
        let mut events = vec![init.clone(), create.clone()];
        events.extend(arrival.into_iter().cloned());
        let state = serial::replayed(&events);
        assert!(state.integrity().is_empty(), "{arriving}");
        let id = |text| serial::exported_comment(&state, "ex-one", text).as_i64();
        assert_eq!(
            (id("sorts first"), id("sorts second")),
            (Some(derived), Some(derived + 1)),
            "arriving {arriving}"
        );
    }
}

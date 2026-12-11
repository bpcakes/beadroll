use super::super::{Extended, Record, project};
use super::hostile::{HERE, base, event, fields, id, journal, record};
use super::same;
use super::shown::replayed;
use crate::journal::JournalOrder;
use crate::json::{Object, Value};

fn taken_after(flawed: &[Record], problem: &str, batch: Vec<Record>) -> bool {
    let mut held = base();
    held.extend(flawed.iter().cloned());
    let projection = project(journal(&held)).unwrap();
    let integrity = &projection.state().integrity;
    assert!(
        integrity
            .iter()
            .any(|entry| entry.problem.contains(problem)),
        "{integrity:?}"
    );
    let extendable = projection.extendable();
    held.extend(batch.iter().cloned());
    match projection.extend(batch).unwrap() {
        Extended::Applied(extended) => {
            assert!(same(extended.state(), &replayed(&held)));
            assert!(extendable && extended.extendable());
            true
        }
        Extended::Replay => false,
    }
}

fn claim(n: u128, replica: &str, deps: &[u128], claim: Option<u128>) -> Record {
    let mut data = Object::new();
    data.insert("mode".into(), Value::from("online"));
    if let Some(claim) = claim {
        data.insert("takeover".into(), Value::from(id(claim)));
    }
    record(
        event(n, replica, deps, "claim", 2, data),
        replica,
        JournalOrder::Attempt,
    )
}

#[test]
fn a_journal_with_what_replay_reports_is_extended_past_it() {
    const THERE: &str = "0000bb02";
    let set = |n, replica, deps: &[u128]| event(n, replica, deps, "set", 2, fields("x"));
    let mut bad_fields = Object::new();
    bad_fields.insert("fields".into(), Value::from(5));
    let mut no_data = set(4, HERE, &[3]).as_object().cloned().unwrap();
    no_data.insert("data".into(), Value::from(5));
    let mut changed = set(4, HERE, &[3]).as_object().cloned().unwrap();
    changed.insert("note".into(), Value::from("another content"));
    let cases: Vec<(&str, Vec<Record>)> = vec![
        (
            "unknown operation",
            vec![record(
                event(4, HERE, &[3], "future_op", 2, Object::new()),
                HERE,
                JournalOrder::Sequenced,
            )],
        ),
        (
            "fields is not an object",
            vec![record(
                event(4, HERE, &[3], "set", 2, bad_fields),
                HERE,
                JournalOrder::Sequenced,
            )],
        ),
        (
            "data is not an object",
            vec![record(Value::from(no_data), HERE, JournalOrder::Sequenced)],
        ),
        (
            "event is not an object",
            vec![
                record(Value::from(7), HERE, JournalOrder::Sequenced),
                record(set(4, HERE, &[3]), HERE, JournalOrder::Sequenced),
            ],
        ),
        (
            "one event id with different contents",
            vec![
                record(set(4, HERE, &[3]), HERE, JournalOrder::Sequenced),
                record(Value::from(changed), HERE, JournalOrder::Sequenced),
            ],
        ),
        (
            "journal chain broken at position 1 of machine 0000bb02",
            vec![
                record(set(4, THERE, &[3]), THERE, JournalOrder::Sequenced),
                record(set(5, THERE, &[3]), THERE, JournalOrder::Sequenced),
            ],
        ),
        (
            "takeover of a claim its writer had not seen",
            vec![claim(4, HERE, &[3], None), claim(5, THERE, &[3], Some(4))],
        ),
        (
            "takeover names a claim that is not a claim on this issue",
            vec![claim(4, THERE, &[3], Some(2))],
        ),
    ];
    for (problem, flawed) in cases {
        let deps: Vec<u128> = (4..=5)
            .filter(|n| {
                flawed
                    .iter()
                    .any(|r| r.value.get("id") == Some(&Value::from(id(*n))))
            })
            .collect();
        let write = vec![record(set(6, HERE, &deps), HERE, JournalOrder::Sequenced)];
        assert!(taken_after(&flawed, problem, write), "{problem}");
    }
}

#[test]
fn a_takeover_of_an_id_no_event_has_keeps_the_projection_from_extending() {
    let refused = |records: &[Record]| {
        let state = replayed(records);
        let entry = state
            .integrity()
            .iter()
            .find(|entry| entry.event == crate::id::EventId::parse(&id(4)));
        entry.map(|entry| entry.problem.clone())
    };
    let mut held = base();
    held.push(claim(4, HERE, &[3], Some(9)));
    assert_eq!(
        refused(&held).as_deref(),
        Some("takeover names a claim that is not a claim on this issue")
    );
    let projection = project(journal(&held)).unwrap();
    assert!(!projection.extendable());
    let batch = vec![claim(9, HERE, &[4], None)];
    held.extend(batch.iter().cloned());
    assert_eq!(
        refused(&held).as_deref(),
        Some("takeover of a claim its writer had not seen")
    );
    assert!(matches!(
        projection.extend(batch).unwrap(),
        Extended::Replay
    ));
    let mut held = base();
    held.push(claim(4, HERE, &[3], Some(9)));
    let write = vec![record(
        event(5, HERE, &[4], "set", 2, fields("x")),
        HERE,
        JournalOrder::Sequenced,
    )];
    assert!(!taken_after(&held[3..], "not a claim", write));
}

#[test]
fn an_id_with_two_contents_placed_by_less_than_its_causes_keeps_the_projection_from_extending() {
    const THERE: &str = "0000bb02";
    let two = |deps: &[u128]| {
        let first = event(4, THERE, deps, "set", 2, fields("x"));
        let mut second = first.as_object().cloned().unwrap();
        second.insert("note".into(), Value::from("another content"));
        vec![
            record(first, THERE, JournalOrder::Sequenced),
            record(Value::from(second), THERE, JournalOrder::Sequenced),
        ]
    };
    let mut looped = two(&[5]);
    looped.push(record(
        event(5, HERE, &[4], "set", 2, fields("y")),
        HERE,
        JournalOrder::Sequenced,
    ));
    let foreign = (two(&[3, 99]).into_iter())
        .map(|copy| record(copy.value, HERE, JournalOrder::Sequenced))
        .collect();
    for flawed in [looped, two(&[3, 99]), foreign] {
        let mut held = base();
        held.extend(flawed.iter().cloned());
        let projection = project(journal(&held)).unwrap();
        assert!(!projection.extendable());
        let integrity = &projection.state().integrity;
        assert!((integrity.iter()).any(|entry| entry.problem.contains("different contents")));
    }
    let write = vec![record(
        event(5, HERE, &[4], "set", 2, fields("y")),
        HERE,
        JournalOrder::Sequenced,
    )];
    assert!(taken_after(&two(&[3]), "different contents", write));
}

#[test]
fn a_record_of_an_id_found_only_in_another_machines_journal_is_declined() {
    const THERE: &str = "0000bb02";
    let mut flawed = vec![record(
        event(4, THERE, &[3], "set", 2, fields("x")),
        THERE,
        JournalOrder::Sequenced,
    )];
    let copied = event(5, THERE, &[4], "set", 2, fields("y"));
    flawed.push(record(copied.clone(), HERE, JournalOrder::Sequenced));
    let mut other = copied.as_object().cloned().unwrap();
    other.insert("note".into(), Value::from("another content"));
    for own in [copied, Value::from(other)] {
        let mut held = base();
        held.extend(flawed.iter().cloned());
        let batch = vec![record(own, THERE, JournalOrder::Sequenced)];
        held.extend(batch.iter().cloned());
        let after = replayed(&held);
        assert!(
            !(after.integrity().iter()).any(|entry| entry.problem.contains("found only in")),
            "{:?}",
            after.integrity()
        );
        assert!(!taken_after(&flawed, "found only in", batch));
    }
}

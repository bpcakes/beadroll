use super::super::{Extended, project};
use super::hostile::{HERE, base, event, id, journal, record};
use super::shown::replayed;
use super::{TextFile, WriteBack, read_back, read_in, same, whole};
use crate::id::EventId;
use crate::journal::JournalOrder;
use crate::json::{Object, Value};
use crate::projection::Appended;

#[test]
fn superseded_reopen_notes_are_pruned_across_replay_and_extend() {
    let mut records = base();
    let uid = EventId::parse(&id(2)).unwrap();
    let mut last_seq = 3_u128;
    let mut text_sizes = Vec::new();
    let mut file = TextFile::new();
    let mut projection = project(journal(&records)).unwrap();
    projection = read_back(&projection, &mut file, WriteBack::Encoded);

    for cycle in 0..8_u128 {
        let close_seq = last_seq + 1;
        let close_rec = record(
            event(close_seq, HERE, &[last_seq], "close", 2, Object::new()),
            HERE,
            JournalOrder::Sequenced,
        );
        let reopen_seq = last_seq + 2;
        let mut reopen_data = Object::new();
        reopen_data.insert(
            "reason".into(),
            Value::from(format!("reopen cycle {cycle} with repeated handoff note")),
        );
        let reopen_rec = record(
            event(reopen_seq, HERE, &[close_seq], "reopen", 2, reopen_data),
            HERE,
            JournalOrder::Sequenced,
        );
        let batch_records = vec![close_rec, reopen_rec];
        records.extend(batch_records.clone());
        let batch = Appended::from(batch_records);
        let about = projection.about(&batch);
        read_in(projection.state_mut(), &file, Some(about));
        let Extended::Applied(extended) = projection.extend(batch).unwrap() else {
            panic!("cycle {cycle} must extend incrementally");
        };
        projection = read_back(&extended, &mut file, WriteBack::Encoded);
        let hydrated_proj = whole(&projection, &file);
        let full = replayed(&records);
        assert!(same(hydrated_proj.state(), &full), "cycle {cycle}");
        assert_eq!(
            hydrated_proj.state().issue(uid).unwrap().reopen_notes.len(),
            1,
            "only current reopen note should remain after cycle {cycle}"
        );
        let place = projection.state().wanted_texts([uid])[0].1;
        text_sizes.push(place.len);
        last_seq = reopen_seq;
    }

    assert_eq!(
        text_sizes.first(),
        text_sizes.last(),
        "projection text size must stay constant across close/reopen cycles: {text_sizes:?}"
    );

    let mut status_fields = Object::new();
    status_fields.insert("status".into(), Value::from("blocked"));
    let mut set_data = Object::new();
    set_data.insert("fields".into(), Value::from(status_fields));
    let block_rec = record(
        event(last_seq + 1, HERE, &[last_seq], "set", 2, set_data),
        HERE,
        JournalOrder::Sequenced,
    );
    records.push(block_rec.clone());
    let batch = Appended::from(vec![block_rec]);
    let about = projection.about(&batch);
    read_in(projection.state_mut(), &file, Some(about));
    let Extended::Applied(extended) = projection.extend(batch).unwrap() else {
        panic!("set status must extend incrementally");
    };
    let projection = read_back(&extended, &mut file, WriteBack::Encoded);
    let hydrated_proj = whole(&projection, &file);
    let full = replayed(&records);
    assert!(same(hydrated_proj.state(), &full));
    assert!(
        hydrated_proj
            .state()
            .issue(uid)
            .unwrap()
            .reopen_notes
            .is_empty(),
        "superseding status write must prune reopen_notes"
    );
}

#[test]
fn offline_release_retains_handoff_reason_across_projection_roundtrip() {
    let mut records = base();
    let uid = EventId::parse(&id(2)).unwrap();
    let mut offline_claim = Object::new();
    offline_claim.insert("mode".into(), Value::from("offline"));
    records.push(record(
        event(4, HERE, &[3], "claim", 2, offline_claim),
        HERE,
        JournalOrder::Sequenced,
    ));
    let mut release_data = Object::new();
    release_data.insert("reason".into(), Value::from("waiting for review"));
    records.push(record(
        event(5, HERE, &[4], "release", 2, release_data),
        HERE,
        JournalOrder::Sequenced,
    ));

    let full = replayed(&records);
    let projection = project(journal(&records)).unwrap();
    let mut file = TextFile::new();
    let back = read_back(&projection, &mut file, WriteBack::Encoded);
    let hydrated_proj = whole(&back, &file);
    assert!(same(hydrated_proj.state(), &full));
    let hydrated = hydrated_proj
        .state()
        .issue(uid)
        .unwrap()
        .hydrated()
        .unwrap();
    let released = hydrated.released_offline();
    assert_eq!(released.len(), 1);
    assert_eq!(released[0].reason.as_deref(), Some("waiting for review"));
    assert_eq!(released[0].ending, EventId::parse(&id(5)).unwrap());
}

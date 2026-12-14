use super::super::{Extended, Projection, Record, project};
use super::fixture::{HERE, at, base, event, event_id, fields, id, journal, record};
use super::same;
use super::shown::replayed;
use crate::journal::JournalOrder;
use crate::json::{Object, Value};

fn declines(batch: Vec<Record>) -> bool {
    let projection = project(journal(&base())).unwrap();
    let mut all = base();
    all.extend(batch.iter().cloned());
    match projection.extend(batch).unwrap() {
        Extended::Applied(extended) => {
            assert!(same(extended.state(), &replayed(&all)));
            false
        }
        Extended::Replay => true,
    }
}

#[test]
fn a_write_on_the_frontier_is_taken() {
    let batch = vec![at(4, HERE, &[3], "set", 2, fields("third"))];
    assert!(!declines(batch));
}

#[test]
fn every_batch_replay_applies_otherwise_is_declined() {
    let set = |n, deps: &[u128]| event(n, HERE, deps, "set", 2, fields("x"));
    let mut takeover = Object::new();
    takeover.insert("takeover".into(), Value::from(id(3)));
    let mut no_id = Object::new();
    no_id.insert("op".into(), Value::from("set"));
    let cases: Vec<(&str, Vec<Record>)> = vec![
        (
            "a record of an event held",
            vec![record(set(3, &[2]), HERE, JournalOrder::Sequenced)],
        ),
        (
            "another machine's record",
            vec![record(set(4, &[3]), "0000bb02", JournalOrder::Sequenced)],
        ),
        (
            "a record with no id",
            vec![record(Value::from(no_id), HERE, JournalOrder::Sequenced)],
        ),
        (
            "a takeover",
            vec![record(
                event(4, HERE, &[3], "claim", 2, takeover),
                HERE,
                JournalOrder::Attempt,
            )],
        ),
        (
            "a new machine's journal",
            vec![at(4, "0000ff09", &[3], "set", 2, fields("x"))],
        ),
        (
            "a cause behind the frontier",
            vec![record(set(4, &[2]), HERE, JournalOrder::Sequenced)],
        ),
        (
            "a cause no one holds",
            vec![record(set(4, &[3, 99]), HERE, JournalOrder::Sequenced)],
        ),
        (
            "an event that saw nothing",
            vec![record(set(4, &[]), HERE, JournalOrder::Sequenced)],
        ),
        (
            "a malformed payload",
            vec![at(4, HERE, &[3], "set", 2, Object::new())],
        ),
        (
            "one id with two contents",
            vec![
                record(set(4, &[3]), HERE, JournalOrder::Sequenced),
                at(4, HERE, &[3], "set", 2, fields("y")),
            ],
        ),
        (
            "a record that does not build on its predecessor",
            vec![
                record(set(4, &[3]), HERE, JournalOrder::Sequenced),
                record(set(5, &[3]), HERE, JournalOrder::Sequenced),
            ],
        ),
        (
            "a record that does not build on its predecessor, which sorts after it",
            vec![
                record(set(5, &[3]), HERE, JournalOrder::Sequenced),
                record(set(4, &[3]), HERE, JournalOrder::Sequenced),
            ],
        ),
    ];
    for (case, batch) in cases {
        assert!(declines(batch), "{case}");
    }
}

#[test]
fn damaged_bytes_never_read_as_a_projection() {
    let (encoded, _) = project(journal(&base())).unwrap().encode(0);
    for (section, bytes) in [("state", &encoded.state), ("index", &encoded.index)] {
        for cut in 0..bytes.len() {
            let mut damaged = encoded.clone();
            let target = if section == "state" {
                &mut damaged.state
            } else {
                &mut damaged.index
            };
            target.truncate(cut);
            assert!(
                Projection::decode(damaged.clone()).is_err(),
                "{section} cut at {cut}"
            );
        }
        for at in 0..bytes.len() {
            for flip in [0x01, 0x80, 0xff] {
                let mut damaged = encoded.clone();
                let target = if section == "state" {
                    &mut damaged.state
                } else {
                    &mut damaged.index
                };
                if let Some(byte) = target.get_mut(at) {
                    *byte ^= flip;
                }
                let _ = Projection::decode(damaged.clone());
            }
        }
    }
}

fn with_texts() -> (Projection, Vec<u8>) {
    let mut described = Object::new();
    described.insert(
        "description".into(),
        Value::from("why it matters, at length"),
    );
    let mut data = Object::new();
    data.insert("fields".into(), Value::from(described));
    let mut create = fields("other");
    create.insert("key".into(), Value::from("pr-b2"));
    let mut records = base();
    records.push(at(4, HERE, &[3], "set", 2, data));
    records.push(at(5, HERE, &[4], "create", 5, create));
    let (encoded, _) = project(journal(&records)).unwrap().encode(0);
    (Projection::decode(encoded.clone()).unwrap(), encoded.texts)
}

#[test]
fn a_change_to_texts_not_read_in_is_declined_until_they_are() {
    let comment = || {
        let mut data = Object::new();
        data.insert("text".into(), Value::from("noted"));
        vec![at(6, HERE, &[5], "comment", 2, data)]
    };
    let (projection, file) = with_texts();
    assert!(matches!(
        projection.clone().extend(comment()).unwrap(),
        Extended::Replay
    ));
    let retitle = vec![at(6, HERE, &[5], "set", 2, fields("t"))];
    assert!(matches!(
        projection.clone().extend(retitle).unwrap(),
        Extended::Applied(_)
    ));
    let mut read = projection;
    let uid = event_id(2);
    let wanted = read.state().wanted_texts([uid]);
    for (uid, place) in wanted {
        read.state_mut()
            .read_texts(uid, place, place.bytes_in(&file).unwrap())
            .unwrap();
    }
    let Extended::Applied(extended) = read.extend(comment()).unwrap() else {
        panic!("the texts were read in");
    };
    let issue = extended.state().issue(uid).unwrap();
    assert_eq!(issue.comments().len(), 1);
    assert_eq!(
        issue.get(crate::event::Field::Description),
        Some(&Value::from("why it matters, at length"))
    );
}

#[test]
fn damaged_texts_are_never_read_in() {
    let (projection, file) = with_texts();
    for (uid, place) in projection.state().all_wanted_texts() {
        let bytes = place.bytes_in(&file).unwrap();
        for cut in 0..bytes.len() {
            let mut state = projection.state().clone();
            assert!(state.read_texts(uid, place, &bytes[..cut]).is_err());
            assert!(!state.issue(uid).unwrap().texts().here(), "nothing read in");
        }
        for at in 0..bytes.len() {
            let mut damaged = bytes.to_vec();
            damaged[at] ^= 0x01;
            let mut state = projection.state().clone();
            assert!(state.read_texts(uid, place, &damaged).is_err(), "byte {at}");
        }
        let mut state = projection.state().clone();
        state.read_texts(uid, place, bytes).unwrap();
        assert!(state.issue(uid).unwrap().texts().here());
    }
}

#[test]
fn one_issues_texts_are_never_read_in_as_anothers() {
    let (projection, file) = with_texts();
    let wanted = projection.state().all_wanted_texts();
    let [(first, first_at), (second, second_at)] = wanted[..] else {
        panic!("two issues' texts: {wanted:?}");
    };
    let mut state = projection.state().clone();
    assert!(
        state
            .read_texts(first, second_at, second_at.bytes_in(&file).unwrap())
            .is_err()
    );
    assert!(
        state
            .read_texts(second, first_at, first_at.bytes_in(&file).unwrap())
            .is_err()
    );
    assert!(!state.issue(first).unwrap().texts().here());
}

#[test]
fn an_issue_many_records_are_about_has_its_texts_read_once() {
    let (projection, file) = with_texts();
    let (two, five) = (event_id(2), event_id(5));
    let wanted = projection.state().wanted_texts([five, two, two, five, two]);
    assert_eq!(wanted.len(), 2, "{wanted:?}");
    assert!(wanted.windows(2).all(|pair| pair[0].1.at < pair[1].1.at));
    let mut state = projection.state().clone();
    for (uid, place) in &wanted {
        state
            .read_texts(*uid, *place, place.bytes_in(&file).unwrap())
            .unwrap();
    }
    assert!(state.wanted_texts([two, five]).is_empty());
    let (_, place) = wanted[0];
    assert!(state.read_texts(two, place, &[]).is_ok());
}

use super::super::{COMPACTED, Extended, Projection, Record, Unreadable, project};
use super::hostile::{HERE, event, fields, journal, record};
use super::shown::replayed;
use super::{TextFile, WriteBack, answers_alike, read_back, same, whole};
use crate::journal::JournalOrder;
use crate::json::{Object, Value};
use crate::projection::parts::Compaction;

fn created(last: u128) -> Vec<Record> {
    let mut records = vec![record(
        event(1, HERE, &[], "init", 1, Object::new()),
        HERE,
        JournalOrder::Sequenced,
    )];
    for n in 2..=last {
        let mut create = fields("first");
        create.insert("key".into(), Value::from(format!("pr-{n}")));
        records.push(record(
            event(n, HERE, &[n - 1], "create", n, create),
            HERE,
            JournalOrder::Sequenced,
        ));
    }
    records
}

fn retitle(n: u128) -> Record {
    record(
        event(n, HERE, &[n - 1], "set", 2, fields(&format!("title {n}"))),
        HERE,
        JournalOrder::Sequenced,
    )
}

#[test]
fn a_write_back_compacts_the_knowledge_once_it_holds_more_than_an_eighth_more() {
    let mut records = created(81);
    let mut projection = project(journal(&records)).unwrap();
    assert_eq!((projection.known(), projection.compacted()), (80, 80));
    assert!(!projection.compaction_due());
    let mut file = TextFile::new();
    let (mut compacted, mut since, mut compactions) = (80, 0, 0);
    for n in 82..140 {
        records.push(retitle(n));
        let Extended::Applied(extended) = projection.extend(vec![retitle(n)]).unwrap() else {
            panic!("a write on the frontier is taken");
        };
        since += 1;
        assert_eq!(extended.known(), compacted + since, "event {n}");
        let due = since * COMPACTED > compacted;
        assert_eq!(extended.compaction_due(), due, "event {n}");
        let read = read_back(&extended, &mut file, WriteBack::Encoded);
        if due {
            assert_eq!((read.known(), read.compacted()), (81, 81), "event {n}");
            (compacted, since, compactions) = (81, 0, compactions + 1);
        } else {
            assert_eq!(read.known(), compacted + since, "event {n}");
            assert_eq!(read.compacted(), compacted, "event {n}");
        }
        let replayed = replayed(&records);
        assert!(same(whole(&read, &file).state(), &replayed), "event {n}");
        assert!(answers_alike(&read, &replayed), "event {n}");
        projection = read;
    }
    assert_eq!(compactions, 5);
}

#[test]
fn a_projection_of_one_event_compacts_at_the_next_and_one_of_none_has_nothing_to_compact() {
    let projection = project(journal(&[])).unwrap();
    assert_eq!((projection.known(), projection.compacted()), (0, 0));
    assert!(!projection.compaction_due());
    let records = created(2);
    let mut taken = project(journal(&records[..1])).unwrap();
    assert_eq!((taken.known(), taken.compacted()), (1, 1));
    let Extended::Applied(extended) = taken.extend(records[1..].to_vec()).unwrap() else {
        panic!("a write on the frontier is taken");
    };
    taken = *extended;
    assert!(taken.compaction_due());
    let read = read_back(&taken, &mut TextFile::new(), WriteBack::Encoded);
    assert_eq!((read.known(), read.compacted()), (1, 1));
}

#[test]
fn bytes_that_say_more_events_were_compacted_than_are_known_never_read_as_a_projection() {
    let mut projection = project(journal(&created(9))).unwrap();
    projection.compacted = projection.known() + 1;
    let (encoded, _) = projection.encode_with(0, Compaction::Keep);
    assert_eq!(
        Projection::decode(encoded).unwrap_err(),
        Unreadable("the events last compacted")
    );
    projection.compacted = projection.known();
    let (encoded, _) = projection.encode_with(0, Compaction::Keep);
    assert!(Projection::decode(encoded).is_ok());
}

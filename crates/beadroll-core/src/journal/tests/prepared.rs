use super::*;
use crate::work::{Work, counted};

fn matches(a: &Journal, b: &Journal) {
    assert_eq!(a.counter, b.counter);
    assert_eq!(a.raw, b.raw);
    assert_eq!(a.settled, b.settled);
    assert!(a.events.iter().eq(b.events.iter()));
    assert!(a.order.iter().eq(b.order.iter()));
    assert_eq!(a.unplaced, b.unplaced);
    assert_eq!(a.invalid, b.invalid);
    assert_eq!(a.quarantined, b.quarantined);
}

#[test]
fn preparation_preserves_digest_order_conflicts_and_misplaced_records() {
    let first = line(1, "init", None, r#"{"prefix":"ex","unused":[[1],[2]]}"#);
    let second = line(2, "unknown", None, r#"{"imported":true,"unused":{"a":1}}"#);
    let third = line(3, "comment", None, "[]");
    let conflict = line(1, "init", None, r#"{"x":1}"#);
    let mut actual = Journal::new();
    let mut expected = actual.clone();
    for (replica, origin, data) in [
        ("a", "empty", String::new()),
        ("a", "first", format!(" \t{first}\r\n\n{second}\n")),
        ("b", "foreign", third.clone()),
        ("a", "duplicate", format!("{first}\n{third}\n")),
        ("a", "conflict", conflict),
    ] {
        expected.add_segment(data.as_bytes(), replica, origin);
        let bytes = Arc::new(data.into_bytes());
        let mut reader = actual.segment_reader();
        let prepared = reader.parser().parse(Arc::clone(&bytes)).unwrap();
        assert!(prepared.is_for(&bytes));
        let ((), work) = counted(|| prepared.install(&mut reader, &bytes, replica, origin));
        assert_eq!(work.of(Work::JournalLine), 0);
        matches(&actual, &expected);
        actual.settle();
        expected.settle();
        matches(&actual, &expected);
    }
    assert!(actual.event(eid(2)).unwrap().imported());
}

#[test]
fn damaged_or_unidentified_lines_leave_the_entire_segment_to_the_reader() {
    let first = line(1, "init", None, "{}");
    for tail in ["{", "bad\n", "{}\n", "true", "[]\n", "{\n{}\n"] {
        let data = format!("{first}\n{tail}");
        assert!(
            Journal::new()
                .segment_reader()
                .parser()
                .parse(Arc::new(data.into_bytes()))
                .is_none()
        );
    }
}

#[test]
fn a_different_journal_recomputes_digests_using_its_own_keys() {
    let mut source = Journal::new();
    let mut actual = Journal::new();
    let mut expected = actual.clone();
    let mut reader = actual.segment_reader();
    let _ = reader.parser();
    let bytes = Arc::new(segment(&[&line(1, "init", None, "{}")]));
    expected.add_segment(&bytes, "a", "first");
    let prepared = source
        .segment_reader()
        .parser()
        .parse(Arc::clone(&bytes))
        .unwrap();
    let ((), work) = counted(|| prepared.install(&mut reader, &bytes, "a", "first"));
    assert_eq!(work.of(Work::JournalLine), 1);
    matches(&actual, &expected);
}

#[test]
fn mismatched_input_bytes_fall_back_to_expected_segment_bytes() {
    let mut actual = Journal::new();
    let mut expected = actual.clone();
    let first = Arc::new(segment(&[&line(1, "init", None, "{}")]));
    let second = Arc::new(segment(&[&line(2, "init", None, r#"{"prefix":"ex"}"#)]));
    expected.add_segment(&second, "a", "second");
    let mut reader = actual.segment_reader();
    let prepared = reader.parser().parse(Arc::clone(&first)).unwrap();
    assert!(prepared.is_for(&first));
    assert!(!prepared.is_for(&second));
    let ((), work) = counted(|| prepared.install(&mut reader, &second, "a", "second"));
    assert_eq!(work.of(Work::JournalLine), 1);
    matches(&actual, &expected);
}

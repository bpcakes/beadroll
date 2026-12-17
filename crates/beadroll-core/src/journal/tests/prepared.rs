use super::*;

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
    let first = line(1, "init", None, "{}");
    let second = line(2, "unknown", None, "{}");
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
        let mut reader = actual.segment_reader();
        reader
            .parser()
            .parse(Arc::new(data.into_bytes()))
            .unwrap()
            .install(&mut reader, replica, origin);
        matches(&actual, &expected);
        actual.settle();
        expected.settle();
        matches(&actual, &expected);
    }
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
    source
        .segment_reader()
        .parser()
        .parse(bytes)
        .unwrap()
        .install(&mut reader, "a", "first");
    matches(&actual, &expected);
}

use super::*;

fn line_for(n: u64, replica: &str, op: &str, data: &str) -> String {
    let event = id(n);
    format!(
        r#"{{"v":1,"id":"{event}","replica":"{replica}","deps":[],"actor":{{"agent":"t"}},"op":"{op}","issue":"{event}","data":{data}}}"#
    )
}

#[test]
fn a_pending_writer_needs_consistent_records_but_can_use_unfamiliar_operations() {
    let writer = crate::id::ReplicaId::from_u32(17);
    let replica = writer.as_str();
    let first = line_for(1, replica, "claim", "{}");
    let second = line_for(2, replica, "future_op", "{}");
    let foreign = line_for(1, "aaaa0002", "claim", "{}");
    let malformed = line_for(2, replica, "claim", r#"{"mode":false}"#);
    let future = malformed.replace("\"v\":1", "\"v\":2");
    for next in [&second, &future] {
        assert_eq!(
            pending_attempt_writer(&segment(&[&first, next])),
            Some(writer)
        );
    }
    for (a, b) in [
        (&foreign, &second),
        (&second, &foreign),
        (&first, &malformed),
    ] {
        assert_eq!(pending_attempt_writer(&segment(&[a, b])), None);
    }
}

fn reference(journal: &mut Journal, value: Value, replica: &str, order: JournalOrder) {
    let digest = journal.shared.digester.digest_of(&value);
    let admitted = Admitted::for_replay(Envelope::from_value(value), order).unwrap();
    journal.counter += 1;
    let event = Event::from_prepared(
        admitted.into_prepared(),
        digest,
        replica,
        "segment",
        journal.counter,
        &mut journal.shared,
    );
    let id = event.id();
    let first = !journal.events.contains_key(&id) && !journal.unplaced.contains_key(&id);
    journal.raw.push(event.clone());
    if journal.settled && first && event.own() {
        if order == JournalOrder::Sequenced {
            journal
                .order
                .entry(replica.to_owned())
                .or_default()
                .push(id);
        }
        journal.events.insert(id, event);
    } else {
        journal.settled = false;
    }
}

#[test]
fn fresh_ids_keep_order_and_conflicts_defer_the_whole_suffix_until_settlement() {
    use JournalOrder::{Attempt, Sequenced};
    let mut actual = Journal::new();
    let mut expected = actual.clone();
    for (n, op, source, order, data) in [
        (1, "init", "a", Sequenced, "{}"),
        (2, "claim", "a", Attempt, "{}"),
        (3, "init", "a", Sequenced, "{}"),
        (4, "init", "b", Sequenced, "{}"),
        (4, "init", "a", Sequenced, "{}"),
        (6, "init", "a", Sequenced, r#""bad""#),
        (1, "init", "a", Sequenced, "{}"),
        (3, "claim", "a", Attempt, "{}"),
        (5, "comment", "a", Sequenced, "{}"),
    ] {
        let value = parse(line(n, op, None, data).as_bytes()).unwrap().value;
        actual.add(value.clone(), source, "segment", order);
        reference(&mut expected, value, source, order);
        same_journal(&actual, &expected);
        if matches!(n, 4 | 6) {
            actual.settle();
            expected.settle();
            same_journal(&actual, &expected);
        }
    }
    actual.settle();
    expected.settle();
    same_journal(&actual, &expected);
    assert_eq!(actual.invalid.len(), 1);
}

#[test]
fn declared_replicas_keep_their_interned_identity_across_cached_and_foreign_sources() {
    let mut journal = Journal::new();
    let from_a = segment(&[
        &line_for(1, "a", "init", "{}"),
        &line_for(2, "a", "comment", "{}"),
        &line_for(3, "b", "init", "{}"),
        &line_for(4, "a", "comment", "{}"),
    ]);
    let from_b = segment(&[
        &line_for(5, "b", "init", "{}"),
        &line_for(6, "a", "comment", "{}"),
        &line_for(7, "b", "comment", "{}"),
    ]);
    journal.add_segment(&from_a, "a", "part");
    journal.add_segment(&from_b, "b", "part");

    let interned_a = journal.shared.text("a");
    let interned_b = journal.shared.text("b");
    for idx in [0, 1, 3, 5] {
        assert!(Arc::ptr_eq(&interned_a, journal.raw[idx].shared_replica()));
    }
    for idx in [2, 4, 6] {
        assert!(Arc::ptr_eq(&interned_b, journal.raw[idx].shared_replica()));
    }
    for idx in [1, 2, 3] {
        assert!(Arc::ptr_eq(
            journal.raw[0].source(),
            journal.raw[idx].source()
        ));
    }
    for idx in [5, 6] {
        assert!(Arc::ptr_eq(
            journal.raw[4].source(),
            journal.raw[idx].source()
        ));
    }
    for idx in [0, 1, 3, 4, 6] {
        assert!(journal.raw[idx].own());
    }
    for idx in [2, 5] {
        assert!(!journal.raw[idx].own());
    }
}

#[test]
fn same_origin_attempt_and_sequenced_records_keep_distinct_journal_orders() {
    let value = |n: u64, op: &str| parse(line(n, op, None, "{}").as_bytes()).unwrap().value;
    let mut journal = Journal::new();
    journal.add(
        value(1, "init"),
        "a",
        "shared-origin",
        JournalOrder::Sequenced,
    );
    journal.add(
        value(2, "claim"),
        "a",
        "shared-origin",
        JournalOrder::Attempt,
    );
    journal.add(
        value(3, "comment"),
        "a",
        "shared-origin",
        JournalOrder::Sequenced,
    );
    let settled = journal.settled_view();
    assert_eq!(settled.events().len(), 3);
    assert_eq!(
        settled.order().get("a").map(Vec::as_slice),
        Some(&[eid(1), eid(3)][..])
    );
}

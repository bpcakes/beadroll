use super::*;

fn reference(journal: &mut Journal, value: Value, replica: &str, order: JournalOrder) {
    let digest = journal.shared.digester.digest_of(&value);
    let admitted = Admitted::for_replay(Envelope::from_value(value), order).unwrap();
    journal.counter += 1;
    let source = journal.source(replica, "segment", order);
    let event = Event::from_prepared(
        admitted.into_prepared(),
        digest,
        source,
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

fn same(a: &Journal, b: &Journal) {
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
fn fresh_ids_keep_order_and_conflicts_defer_the_whole_suffix_until_settlement() {
    use JournalOrder::{Attempt, Sequenced};
    let mut actual = Journal::new();
    let mut expected = actual.clone();
    for (n, op, source, order) in [
        (1, "init", "a", Sequenced),
        (2, "claim", "a", Attempt),
        (3, "init", "a", Sequenced),
        (4, "init", "b", Sequenced),
        (4, "init", "a", Sequenced),
        (1, "init", "a", Sequenced),
        (3, "claim", "a", Attempt),
        (5, "comment", "a", Sequenced),
    ] {
        let value = parse(line(n, op, None, "{}").as_bytes()).unwrap().value;
        actual.add(value.clone(), source, "segment", order);
        reference(&mut expected, value, source, order);
        same(&actual, &expected);
        if n == 4 {
            actual.settle();
            expected.settle();
            same(&actual, &expected);
        }
    }
    actual.settle();
    expected.settle();
    same(&actual, &expected);
}

#[test]
fn the_declared_replica_keeps_its_interned_identity_even_in_another_journal() {
    let mut journal = Journal::new();
    for (n, machine) in [(1, "a"), (2, "b"), (3, "a")] {
        let data = segment(&[&line(n, "init", None, "{}")]);
        journal.add_segment(&data, machine, "part");
    }
    let declared = journal.shared.text("a");
    for event in &journal.raw {
        assert!(Arc::ptr_eq(&declared, event.shared_replica()));
    }
    assert_eq!(&*journal.raw[1].source().replica, "b");
    assert!(!journal.raw[1].own());
    assert!(journal.raw[2].own());
}

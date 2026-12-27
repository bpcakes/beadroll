use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::super::{
    EVENTS_PER_GROUP, Group, distributed, lane, last_installs, partition, reset_installs,
};
use super::end_to_end::{assert_projections_equal, large_history};
use super::{checked, mixed};
use crate::id::EventId;
use crate::journal::Event;
use crate::json::{Fields, Int, Value};
use crate::order::Order;
use crate::projection::tests::fixture::{HERE, at, fields, id, journal};
use crate::projection::{Record, project, project_with};
use crate::replay::{replay, settle_takeovers};
use crate::testing::creation;

fn two_lane_issues() -> (u128, u128) {
    let first = 2u128;
    let first_lane = lane(EventId::parse(&id(first)).unwrap(), 2);
    let second = (3u128..128)
        .find(|&n| lane(EventId::parse(&id(n)).unwrap(), 2) != first_lane)
        .expect("a second issue in the other lane");
    (first, second)
}

#[test]
fn orphan_targeting_a_later_issue_declines_during_scan_before_workers_run() {
    static PREPARE_CALLS: AtomicUsize = AtomicUsize::new(0);
    fn count_prepare(groups: &[Group<'_>]) {
        PREPARE_CALLS.fetch_add(1, Ordering::Relaxed);
        groups.iter().for_each(Group::apply);
    }

    let mut records = mixed();
    records.push(at(
        222,
        HERE,
        &[221],
        "comment",
        223,
        Fields::new().with("text", "before create").into_object(),
    ));
    records.push(at(223, HERE, &[222], "create", 223, creation("pr-later")));

    PREPARE_CALLS.store(0, Ordering::Relaxed);
    for count in [2, 3, 7] {
        assert!(checked(&records, count, count_prepare).is_none());
    }
    assert_eq!(PREPARE_CALLS.load(Ordering::Relaxed), 0);
}

#[test]
fn periodic_and_skewed_workloads_are_classified_accurately() {
    let (a, b) = two_lane_issues();
    let total = EVENTS_PER_GROUP * 2;
    let build_applying = |rows: &[Record]| {
        let mut events = journal(rows).into_parts().events;
        let applying: Vec<_> = events
            .values_mut()
            .map(|event| Some(Event::take_rest(event)))
            .collect();
        let order: Vec<_> = (0..applying.len()).collect();
        (order, applying)
    };

    for len in [total, total + 173, total + 174, total + 175, total + 176] {
        let alternating: Vec<_> = (1..=(len as u128))
            .map(|i| {
                let target = if i % 2 == 0 { a } else { b };
                at(i, HERE, &[], "set", target, fields("alt"))
            })
            .collect();
        let (alt_order, alt_applying) = build_applying(&alternating);
        assert!(distributed(&alt_order, &alt_applying, 2), "len {len}");
    }

    // Period-8 AAAABBBB at 10,420 where a fixed stride of 336 would alias mod 8.
    let block8: Vec<_> = (1..=(total as u128 + 180))
        .map(|i| {
            let target = if ((i - 1) / 4) % 2 == 0 { a } else { b };
            at(i, HERE, &[], "set", target, fields("block8"))
        })
        .collect();
    let (b8_order, b8_applying) = build_applying(&block8);
    assert!(distributed(&b8_order, &b8_applying, 2));

    let skewed: Vec<_> = (1..=(total as u128))
        .map(|i| {
            let target = if i % 160 == 0 { b } else { a };
            at(i, HERE, &[], "set", target, fields("skew"))
        })
        .collect();
    let (skew_order, skew_applying) = build_applying(&skewed);
    assert!(!distributed(&skew_order, &skew_applying, 2));

    // Clean, self-identifying creates so only the post-routing balance check declines.
    let mut skewed_records = vec![
        at(
            1,
            HERE,
            &[],
            "init",
            1,
            Fields::new().with("prefix", "pr").into_object(),
        ),
        at(a, HERE, &[1], "create", a, creation("pr-a")),
        at(b, HERE, &[a], "create", b, creation("pr-b")),
    ];
    let mut prev = b;
    for step in (b + 1)..=(b + 40) {
        let target = if step == b + 1 { b } else { a };
        skewed_records.push(at(step, HERE, &[prev], "set", target, fields("heavy")));
        prev = step;
    }
    let mut j = journal(&skewed_records);
    let expected = replay(j.clone()).unwrap();
    assert!(expected.integrity.is_empty(), "{:?}", expected.integrity);
    assert!(expected.orphans().is_empty());
    let (order, _) = Order::with_frontier(j.settled_view());
    let mut events = j.into_parts().events;
    let applying: Vec<_> = events
        .values_mut()
        .map(|event| Some(Event::take_rest(event)))
        .collect();
    let mut inert = HashMap::new();
    let takeovers = settle_takeovers(&expected.knowledge, &order.ordered, &applying, &mut inert);
    assert!(inert.is_empty());
    assert!(
        partition(
            2,
            |_| unreachable!("skewed routes must decline before prepare"),
            &expected.knowledge,
            &order.ordered,
            &applying,
            &takeovers,
        )
        .is_none()
    );
}

#[test]
fn project_with_declines_inert_and_generation_overflow_histories() {
    static UNEXPECTED_CALLS: AtomicUsize = AtomicUsize::new(0);
    fn forbid_prepare(groups: &[Group<'_>]) {
        UNEXPECTED_CALLS.fetch_add(1, Ordering::Relaxed);
        groups.iter().for_each(Group::apply);
    }

    let mut with_inert = large_history(EVENTS_PER_GROUP * 2 + 16);
    let last = with_inert.len() as u128;
    with_inert.push(at(
        last + 1,
        HERE,
        &[last],
        "claim",
        2,
        Fields::new()
            .with("mode", "online")
            .with("takeover", id(999_999))
            .into_object(),
    ));
    let j_inert = journal(&with_inert);
    UNEXPECTED_CALLS.store(0, Ordering::Relaxed);
    reset_installs();
    assert_projections_equal(
        &project(j_inert.clone()).unwrap(),
        &project_with(j_inert, 3, forbid_prepare).unwrap(),
    );
    assert_eq!(UNEXPECTED_CALLS.load(Ordering::Relaxed), 0);
    assert_eq!(last_installs(), 0);

    let mut with_overflow = large_history(EVENTS_PER_GROUP * 2 + 16);
    let last = with_overflow.len() as u128;
    with_overflow.push(at(
        last + 1,
        HERE,
        &[last],
        "claim",
        2,
        Fields::new()
            .with("mode", "online")
            .with("generation", Value::Int(Int::from_i128(i128::MAX)))
            .into_object(),
    ));
    let j_overflow = journal(&with_overflow);
    UNEXPECTED_CALLS.store(0, Ordering::Relaxed);
    reset_installs();
    assert_projections_equal(
        &project(j_overflow.clone()).unwrap(),
        &project_with(j_overflow, 3, forbid_prepare).unwrap(),
    );
    assert_eq!(UNEXPECTED_CALLS.load(Ordering::Relaxed), 0);
    assert_eq!(last_installs(), 0);
}

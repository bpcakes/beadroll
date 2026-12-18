use super::{EVENTS_PER_GROUP, Group, MAX_GROUPS, Schedule, distributed, partition};
use crate::journal::{Event, Journal};
use crate::json::{Fields, Object, Value};
use crate::order::Order;
use crate::projection::Record;
use crate::projection::tests::fixture::{HERE, THERE, at, fields, id, journal};
use crate::projection::tests::same;
use crate::replay::{Batch, replay, settle_takeovers};
use crate::state::{Knowledge, State};
use crate::testing::{creation, dependency, imported, labels};

fn mixed() -> Vec<Record> {
    let mut records = vec![at(
        1,
        HERE,
        &[],
        "init",
        1,
        Fields::new()
            .with("prefix", "pr")
            .with("name", "project")
            .into_object(),
    )];
    for n in 2..=17 {
        records.push(at(
            n,
            HERE,
            &[n - 1],
            "create",
            n,
            creation(&format!("pr-{n}")),
        ));
    }
    let mut child = creation("pr-2.1");
    child.insert("parent".into(), Value::from(id(2)));
    records.push(at(18, HERE, &[17, 2], "create", 18, child));
    for n in 19..=218 {
        let issue = 2 + (n * 7) % 17;
        let (op, data) = match n % 10 {
            0 => ("label_add", labels(&["fix", "triage"])),
            1 => ("set", fields(&format!("subject {n}"))),
            2 => (
                "dep_add",
                Fields::new()
                    .with("to", id(2))
                    .with("type", "related")
                    .into_object(),
            ),
            3 => ("label_remove", labels(&["fix"])),
            4 => ("close", Object::new()),
            5 => ("dep_remove", Fields::new().with("to", id(2)).into_object()),
            6 => ("reopen", Fields::new().with("reason", "test").into_object()),
            _ => (
                "comment",
                Fields::new()
                    .with("text", format!("body {n}"))
                    .into_object(),
            ),
        };
        let mut row = at(
            n,
            if n % 2 == 0 { HERE } else { THERE },
            &[n - 1],
            op,
            issue,
            data,
        );
        if let Value::Object(value) = &mut row.value {
            value.insert(
                "actor".into(),
                Fields::new()
                    .with("agent", "agent")
                    .with("thread", format!("thread-{}", n % 5))
                    .into_value(),
            );
        }
        records.push(row);
    }
    records.extend([
        at(
            219,
            HERE,
            &[218],
            "claim",
            2,
            Fields::new().with("mode", "online").into_object(),
        ),
        at(
            220,
            HERE,
            &[219],
            "comment",
            2,
            Fields::new().with("text", "owned").into_object(),
        ),
        at(
            221,
            HERE,
            &[220],
            "release",
            2,
            Fields::new().with("claim", id(219)).into_object(),
        ),
    ]);
    records
}

fn checked(records: &[Record], count: usize, prepare: fn(&[Group<'_>])) -> Option<()> {
    let j = journal(records);
    let expected = replay(j.clone()).unwrap();
    assert!(expected.integrity.is_empty(), "{:?}", expected.integrity);
    assert!(expected.pending.is_empty());
    compare(j, expected, count, prepare)
}

fn compare(mut j: Journal, expected: State, count: usize, prepare: fn(&[Group<'_>])) -> Option<()> {
    let (order, heads) = Order::with_frontier(j.settled_view());
    let mut events = j.into_parts().events;
    let applying: Vec<_> = events
        .values_mut()
        .map(|event| Some(Event::take_rest(event)))
        .collect();
    let mut inert = std::collections::HashMap::new();
    let takeovers = settle_takeovers(&expected.knowledge, &order.ordered, &applying, &mut inert);
    assert!(inert.is_empty());
    assert!(distributed(&order.ordered, &applying, count));
    let grouped = partition(
        count,
        prepare,
        &expected.knowledge,
        &order.ordered,
        &applying,
        &takeovers,
    )?;
    let mut initial = State::new(Knowledge::default());
    initial.placed_heads = heads;
    initial.pending.clone_from(&expected.pending);
    initial.integrity.clone_from(&expected.integrity);
    let mut batch = Batch::new(initial);
    batch.install(grouped);
    let actual = batch.finish(expected.knowledge.clone());
    assert!(same(&expected, &actual));
    Some(())
}

#[test]
fn independent_issues_keep_creation_actor_and_comment_order_with_missing_or_repeated_work() {
    let rows = mixed();
    for count in 2..=MAX_GROUPS {
        checked(&rows, count, |_| {}).expect("caller completes every group");
        checked(&rows, count, |jobs| {
            for job in jobs.iter().rev().step_by(2) {
                job.apply();
                job.apply();
            }
        })
        .expect("caller completes missing groups");
    }
}

#[test]
fn duplicate_issue_keys_are_reserved_in_creation_order_before_workers_run() {
    let mut records = mixed();
    for n in 222..=258 {
        records.push(at(n, HERE, &[n - 1], "create", n, creation("pr-3")));
    }
    records.push(at(259, HERE, &[258], "set", 228, fields("a renamed issue")));
    let expected = replay(journal(&records)).unwrap();
    assert_eq!(expected.renames.len(), 37);
    for count in 2..=MAX_GROUPS {
        checked(&records, count, |groups| {
            for group in groups.iter().rev() {
                group.apply();
            }
        })
        .expect("reservations cross worker boundaries");
    }

    let mut child = creation("pr-3.1");
    child.insert("parent".into(), Value::from(id(222)));
    records.push(at(260, HERE, &[259, 222], "create", 260, child));
    for count in 2..=MAX_GROUPS {
        assert!(checked(&records, count, |_| {}).is_none());
    }
}

#[test]
fn dangling_links_parent_renames_and_orphans_decline_the_fast_path() {
    let mut renamed = creation("pr-other.2");
    renamed.insert("parent".into(), Value::from(id(2)));
    let linked = imported("pr-extra", &[], vec![Value::from(dependency("pr-2", None))]);
    for record in [
        at(222, HERE, &[221], "create", 222, linked),
        at(222, HERE, &[221, 2], "create", 222, renamed),
        at(
            222,
            HERE,
            &[221],
            "dep_remove",
            2,
            Fields::new().with("key", "pr-3").into_object(),
        ),
        at(
            222,
            HERE,
            &[221],
            "comment",
            900,
            Fields::new().with("text", "unassigned").into_object(),
        ),
    ] {
        let mut rows = mixed();
        rows.push(record);
        for count in [2, 3, 7] {
            assert!(checked(&rows, count, |jobs| jobs.iter().for_each(Group::apply)).is_none());
        }
    }
}

#[test]
fn the_group_budget_reserves_the_caller_and_starts_with_up_to_two_helpers() {
    let width = |spare, events| {
        Schedule {
            spare,
            prepare: |_| {},
        }
        .width(events)
    };
    assert_eq!(width(usize::MAX, 0), 0);
    assert_eq!(width(0, usize::MAX), 1);
    assert_eq!(width(1, usize::MAX), 2);
    assert_eq!(width(usize::MAX, usize::MAX), MAX_GROUPS);
    assert_eq!(width(usize::MAX, 8_191), 0);
    for spare in 0..=MAX_GROUPS {
        for events in [8_192, 10_240, EVENTS_PER_GROUP * 4 - 1] {
            assert_eq!(width(spare, events), (spare + 1).min(3));
        }
        for groups in 4..=MAX_GROUPS {
            assert_eq!(
                width(spare, groups * EVENTS_PER_GROUP),
                (spare + 1).min(groups)
            );
        }
    }
}

#[test]
fn a_single_busy_issue_stays_serial_at_every_width() {
    let rows: Vec<_> = (1..=513)
        .map(|i| at(i, HERE, &[], "set", 1, fields("a")))
        .collect();
    let mut events = journal(&rows).into_parts().events;
    let applying: Vec<_> = events
        .values_mut()
        .map(|event| Some(event.take_rest()))
        .collect();
    let order: Vec<_> = (0..applying.len()).collect();
    assert_eq!(order.len(), rows.len());
    for count in 2..=MAX_GROUPS {
        assert!(!distributed(&order, &applying, count));
    }
}

#[test]
fn competing_edits_and_comments_keep_their_causal_order_across_replicas() {
    let mut records = mixed();
    let comment = |text| Fields::new().with("text", text).into_object();
    records.extend([
        at(223, THERE, &[221], "set", 2, fields("theirs")),
        at(225, THERE, &[223], "comment", 3, comment("there")),
        at(222, HERE, &[221], "set", 2, fields("ours")),
        at(224, HERE, &[222], "comment", 4, comment("here")),
        at(226, HERE, &[224, 225], "comment", 2, comment("joined")),
    ]);
    let expected = replay(journal(&records)).unwrap();
    let first = expected.issues().next().unwrap();
    assert_eq!(
        expected.disputed_fields(first),
        [crate::event::Field::Title]
    );
    for count in 2..=MAX_GROUPS {
        checked(&records, count, |groups| {
            groups.iter().rev().for_each(Group::apply);
        })
        .expect("the workers use the full causal history");
    }
}

#[test]
fn installing_the_groups_preserves_pending_events_and_journal_errors() {
    let mut records = mixed();
    records.push(at(222, HERE, &[221, 999], "set", 3, fields("waiting")));
    let mut invalid = at(223, THERE, &[], "set", 3, fields("invalid"));
    invalid.value = Value::Null;
    records.push(invalid);
    let j = journal(&records);
    let expected = replay(j.clone()).unwrap();
    assert_eq!(expected.pending.len(), 1);
    assert_eq!(expected.integrity.len(), 1);
    compare(j, expected, 3, |groups| {
        groups.iter().rev().for_each(Group::apply);
    })
    .expect("only the ordered events are replayed");
}

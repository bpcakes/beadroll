use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use super::super::{
    EVENTS_PER_GROUP, Group, MAX_GROUPS, UNWIND_ONCE, UNWIND_THREAD_NAME, last_installs,
    reset_installs,
};
use super::{checked, mixed};
use crate::journal::{Event, JournalOrder};
use crate::json::{Fields, Object, Value};
use crate::order::Order;
use crate::projection::tests::fixture::{HERE, THERE, at, fields, id, journal};
use crate::projection::tests::same;
use crate::projection::{Record, project, project_with};
use crate::replay::{replay, settle_takeovers};
use crate::testing::{creation, imported, labels};

fn attempt_record(
    n: u128,
    replica: &str,
    deps: &[u128],
    op: &str,
    issue: u128,
    data: Object,
    file: &str,
) -> Record {
    let mut rec = at(n, replica, deps, op, issue, data);
    rec.order = JournalOrder::Attempt;
    rec.origin = format!("events/{replica}/claims/{file}.json");
    rec
}

fn with_place(mut rec: Record, branch: &str) -> Record {
    if let Value::Object(value) = &mut rec.value {
        value.insert(
            "where".into(),
            Fields::new().with("branch", branch).into_value(),
        );
    }
    rec
}

pub(super) fn large_history(total_events: usize) -> Vec<Record> {
    let issue_count: u128 = 32;
    let mut records = Vec::with_capacity(total_events);
    records.push(at(
        1,
        HERE,
        &[],
        "init",
        1,
        Fields::new()
            .with("prefix", "pr")
            .with("name", "large")
            .into_object(),
    ));
    for n in 2..=(issue_count + 1) {
        records.push(at(
            n,
            HERE,
            &[n - 1],
            "create",
            n,
            creation(&format!("pr-{n}")),
        ));
    }
    for step in (issue_count + 2)..=(total_events as u128) {
        let issue = 2 + (step * 7) % issue_count;
        let replica = if step % 2 == 0 { HERE } else { THERE };
        let (op, data) = match step % 8 {
            0 => ("set", fields(&format!("title {step}"))),
            1 => (
                "comment",
                Fields::new()
                    .with("text", format!("note {step}"))
                    .with("author", format!("writer-{}", step % 4))
                    .into_object(),
            ),
            2 => ("label_add", labels(&["perf", "core"])),
            3 => ("label_remove", labels(&["core"])),
            4 => (
                "dep_add",
                Fields::new()
                    .with("to", id(2 + (step % issue_count)))
                    .with(
                        "type",
                        if step % 16 == 4 {
                            "parent-child"
                        } else {
                            "related"
                        },
                    )
                    .into_object(),
            ),
            5 => ("label_set", labels(&["ready"])),
            6 => ("close", Object::new()),
            _ => (
                "reopen",
                Fields::new().with("reason", "retry").into_object(),
            ),
        };
        records.push(at(step, replica, &[step - 1], op, issue, data));
    }
    records
}

pub(super) fn assert_projections_equal(
    expected: &crate::projection::Projection,
    actual: &crate::projection::Projection,
) {
    assert!(same(expected.state(), actual.state()));
    assert_eq!(expected.heads(), actual.heads());
    assert_eq!(expected.placed_heads(), actual.placed_heads());
    let (exp_enc, exp_places) = expected.encode(0);
    let (act_enc, act_places) = actual.encode(0);
    assert_eq!(exp_enc.state, act_enc.state);
    assert_eq!(exp_enc.index, act_enc.index);
    assert_eq!(exp_enc.texts, act_enc.texts);
    assert_eq!(exp_places, act_places);
}

fn tail_fast_path_ops() -> Vec<Record> {
    let imported_create = imported("pr-imp", &["imported"], Vec::new());
    vec![
        at(
            229,
            THERE,
            &[226],
            "claim",
            5,
            Fields::new().with("mode", "offline").into_object(),
        ),
        at(
            230,
            HERE,
            &[228],
            "release",
            4,
            Fields::new().with("claim", id(224)).into_object(),
        ),
        at(231, HERE, &[230], "delete", 6, Object::new()),
        at(232, HERE, &[231], "label_set", 7, labels(&["solo"])),
        at(
            233,
            HERE,
            &[232],
            "comment",
            7,
            Fields::new()
                .with("text", "authored")
                .with("author", "external-reviewer")
                .into_object(),
        ),
        at(234, HERE, &[233], "create", 234, imported_create),
    ]
}

fn claim_and_edge_ops() -> Vec<Record> {
    let mut records = vec![
        with_place(
            at(
                222,
                HERE,
                &[221],
                "dep_add",
                3,
                Fields::new()
                    .with("to", id(2))
                    .with("type", "parent-child")
                    .into_object(),
            ),
            "main",
        ),
        at(
            223,
            THERE,
            &[222],
            "dep_add",
            2,
            Fields::new()
                .with("to", id(3))
                .with("type", "parent-child")
                .into_object(),
        ),
        at(
            224,
            HERE,
            &[223],
            "claim",
            4,
            Fields::new().with("mode", "online").into_object(),
        ),
        at(
            225,
            THERE,
            &[224],
            "claim",
            4,
            Fields::new()
                .with("mode", "online")
                .with("takeover", id(224))
                .with("reason", "handoff")
                .into_object(),
        ),
        with_place(
            at(
                226,
                THERE,
                &[225],
                "comment",
                4,
                Fields::new().with("text", "active work").into_object(),
            ),
            "work-branch",
        ),
        attempt_record(
            227,
            HERE,
            &[226],
            "claim",
            4,
            Fields::new()
                .with("mode", "online")
                .with("takeover", id(225))
                .with("reason", "reclaim")
                .into_object(),
            "reclaim-pair",
        ),
        attempt_record(
            228,
            HERE,
            &[227],
            "release",
            4,
            Fields::new()
                .with("claim", id(227))
                .with("reason", "reclaim")
                .into_object(),
            "reclaim-pair",
        ),
    ];
    records.extend(tail_fast_path_ops());
    records
}

#[test]
fn parent_child_edges_claims_takeovers_reclaims_delete_and_labels_match_serial() {
    let mut records = mixed();
    records.extend(claim_and_edge_ops());
    let mut j = journal(&records);
    let expected = replay(j.clone()).unwrap();
    assert!(!expected.children.is_empty());

    let (order, _) = Order::with_frontier(j.settled_view());
    let mut events = j.into_parts().events;
    let applying: Vec<_> = events
        .values_mut()
        .map(|event| Some(Event::take_rest(event)))
        .collect();
    let mut inert = std::collections::HashMap::new();
    let takeovers = settle_takeovers(&expected.knowledge, &order.ordered, &applying, &mut inert);
    assert!(inert.is_empty());
    assert!(!takeovers.reclaims.is_empty(), "expected a paired reclaim");

    let reclaimed_issue = expected.issue_named(&id(4)).unwrap();
    assert!(reclaimed_issue.claim.is_none());
    assert!(
        !reclaimed_issue.work.released.is_empty(),
        "reclaimed work history must survive"
    );

    for count in 2..=MAX_GROUPS {
        checked(&records, count, |groups| {
            groups.iter().rev().for_each(Group::apply);
        })
        .expect("all fast-path ops match serial replay");
    }
}

#[test]
fn project_with_above_threshold_matches_serial_state_metadata_and_encoded_bytes() {
    assert_eq!(EVENTS_PER_GROUP, 5_120);
    assert_eq!(MAX_GROUPS, 8);

    static SCOPED_CALLS: AtomicUsize = AtomicUsize::new(0);
    fn scoped_prepare(groups: &[Group<'_>]) {
        SCOPED_CALLS.fetch_add(1, Ordering::Relaxed);
        thread::scope(|scope| {
            let workers: Vec<_> = groups
                .iter()
                .skip(1)
                .filter(|group| group.has_work())
                .map(|job| scope.spawn(|| job.apply()))
                .collect();
            if let Some(first) = groups.first() {
                first.apply();
            }
            for worker in workers {
                worker.join().unwrap();
            }
        });
    }

    let records = large_history(EVENTS_PER_GROUP * 2 + 64);
    let j = journal(&records);
    let expected = project(j.clone()).unwrap();
    SCOPED_CALLS.store(0, Ordering::Relaxed);
    reset_installs();
    let actual = project_with(j, 3, scoped_prepare).unwrap();
    assert_eq!(SCOPED_CALLS.load(Ordering::Relaxed), 1);
    assert_eq!(last_installs(), 1);
    assert_projections_equal(&expected, &actual);
}

#[test]
fn worker_unwind_inside_compute_and_skipped_groups_recover_identically() {
    static PANIC_CALLS: AtomicUsize = AtomicUsize::new(0);
    static UNWOUND: AtomicUsize = AtomicUsize::new(0);
    fn unwinding_prepare(groups: &[Group<'_>]) {
        PANIC_CALLS.fetch_add(1, Ordering::Relaxed);
        thread::scope(|scope| {
            let mut active = groups.iter().filter(|group| group.has_work());
            let _skipped = active.next();
            let panicking = active.next().map(|job| {
                thread::Builder::new()
                    .name(UNWIND_THREAD_NAME.into())
                    .spawn_scoped(scope, || job.apply())
                    .unwrap()
            });
            let workers: Vec<_> = active.map(|job| scope.spawn(|| job.apply())).collect();
            if let Some(worker) = panicking
                && worker.join().is_err()
            {
                UNWOUND.fetch_add(1, Ordering::Relaxed);
            }
            for worker in workers {
                worker.join().unwrap();
            }
        });
    }

    let records = large_history(EVENTS_PER_GROUP * 2 + 32);
    let j = journal(&records);
    let expected = project(j.clone()).unwrap();
    PANIC_CALLS.store(0, Ordering::Relaxed);
    UNWOUND.store(0, Ordering::Relaxed);
    UNWIND_ONCE.store(true, Ordering::Release);
    reset_installs();
    let actual = project_with(j, 3, unwinding_prepare).unwrap();
    assert_eq!(PANIC_CALLS.load(Ordering::Relaxed), 1);
    assert_eq!(UNWOUND.load(Ordering::Relaxed), 1);
    assert!(!UNWIND_ONCE.load(Ordering::Acquire));
    assert_eq!(last_installs(), 1);
    assert_projections_equal(&expected, &actual);
}

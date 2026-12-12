mod concurrent_edge_cases;
mod races;

use beadroll_test_support::{Json, Machine, json_ids};

use super::fixtures::machine;

fn waiting_on(machine: &Machine, title: &str, blocker: &str) -> String {
    let waiter = machine.create(title);
    machine.bead(["dep", "add", &waiter, blocker]).unwrap();
    waiter
}

#[track_caller]
fn close_without_unblocking(machine: &Machine, blocker: &str) {
    let closed = machine.bead(["close", blocker, "-r", "done"]).unwrap();
    if let Some(list) = closed[0].get("unblocked") {
        assert_eq!(list, &Json::Array(Vec::new()), "{closed:?}");
    }
}

#[track_caller]
fn close_pair(machine: &Machine, first: &str, second: &str, reason: &str) -> [Json; 2] {
    let closed = machine
        .bead(["close", first, second, "-r", reason])
        .unwrap();
    let Json::Array(rows) = closed else {
        panic!("expected close results, got {closed:?}");
    };
    let pair: [Json; 2] = rows.try_into().expect("two close results");
    assert!(pair[0].get("superseded").is_none(), "{pair:?}");
    pair
}

#[track_caller]
fn unblocked_by_pair(machine: &Machine, first: &str, second: &str, reason: &str) -> Vec<String> {
    let [earlier, last] = close_pair(machine, first, second, reason);
    assert!(earlier.get("unblocked").is_none(), "{earlier:?}");
    json_ids(&last["unblocked"])
}

#[track_caller]
fn assert_no_feedback(row: &Json) {
    assert!(row.get("unblocked").is_none(), "{row:?}");
    assert!(row.get("epic_progress").is_none(), "{row:?}");
}

#[test]
fn close_feedback_excludes_unrelated_remote_work_and_claimed_waiters() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let blocker = a.create("Claimed blocker");
    let waiter = waiting_on(&a, "Waiter", &blocker);
    a.bead(["claim", &blocker]);
    b.bead(["sync"]);

    let _unrelated = b.create("Unrelated remote task");
    b.bead(["claim", &waiter]);

    close_without_unblocking(&a, &blocker);
}

#[test]
fn bulk_close_reports_leaves_unblocked_through_shared_ancestor_on_last_row() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");

    let blocker = a.create("Top blocker");
    let g0 = a.create_with("Chain root", &["--type", "epic"]);
    let g1 = a.create_with("Chain mid", &["--parent", &g0]);
    let leaf1 = a.create_with("Leaf one", &["--parent", &g1]);
    let leaf2 = a.create_with("Leaf two", &["--parent", &g1]);
    let unrelated = a.create("Unrelated close");
    a.bead(["dep", "add", &g0, &blocker]);

    let last_unblocked = unblocked_by_pair(&a, &blocker, &unrelated, "batch");
    assert!(
        last_unblocked.contains(&leaf1) && last_unblocked.contains(&leaf2),
        "batch close must report all leaves unblocked through shared ancestor chain: {last_unblocked:?}"
    );
}

#[test]
fn close_feedback_is_order_independent_for_blocked_epic_and_child() {
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "fb");

    let blocked_epic = |title: &str, n: u8| {
        let epic = m.create_with(title, &["-t", "epic"]);
        let child = m.create_with(&format!("Child A{n}"), &["--parent", &epic]);
        let sibling = m.create_with(&format!("Child C{n}"), &["--parent", &epic]);
        let blocker = m.create(&format!("Blocker B{n}"));
        m.bead(["dep", "add", &epic, &blocker]).unwrap();
        (child, blocker, sibling)
    };

    let (a1, b1, c1) = blocked_epic("Epic one", 1);
    let unblocked_ab = unblocked_by_pair(&m, &a1, &b1, "done");
    assert!(
        unblocked_ab.contains(&c1),
        "closing child before epic blocker must report unblocked sibling: {unblocked_ab:?}"
    );

    let (a2, b2, c2) = blocked_epic("Epic two", 2);
    let unblocked_ba = unblocked_by_pair(&m, &b2, &a2, "done");
    assert!(
        unblocked_ba.contains(&c2),
        "closing epic blocker before child must report unblocked sibling: {unblocked_ba:?}"
    );
}

#[test]
fn recursive_close_of_chain_without_surviving_children_reports_no_unblocked() {
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "rec");
    let head = m.create("Chain 0");
    let mut prev = head.clone();
    for idx in 1..6 {
        prev = m.create_with(&format!("Chain {idx}"), &["--parent", &prev]);
    }
    let rec = m
        .bead(["close", &head, "--recursive", "-r", "done"])
        .unwrap();
    let rec_rows = rec.as_array().unwrap();
    assert_eq!(rec_rows.len(), 6, "{rec:?}");
    assert!(
        rec_rows.iter().all(|row| row.get("unblocked").is_none()),
        "closed chain with no surviving children unblocks nothing: {rec:?}"
    );
}

#[test]
fn closing_blocked_parent_reports_surviving_child_unblocked() {
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "par");

    let blocker = m.create("Parent blocker");
    let parent = m.create("Blocked parent");
    let surviving = m.create_with("Surviving child", &["--parent", &parent]);
    m.bead(["dep", "add", &parent, &blocker]).unwrap();
    let closed_parent = m.bead(["close", &parent, "-r", "done"]).unwrap();
    assert!(
        json_ids(&closed_parent[0]["unblocked"]).contains(&surviving),
        "closing a blocked parent must still report its surviving child as unblocked: {closed_parent:?}"
    );
}

#[test]
fn batch_close_reports_inherited_unblocking_on_last_closed_row() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");

    let ext = a.create("External open blocker");
    let parent = a.create("Blocked parent");
    let child = a.create_with("Child inheriting blocker", &["--parent", &parent]);
    let unrelated = a.create("Unrelated sibling");
    a.bead(["dep", "add", &parent, &ext]);

    let unblocked = unblocked_by_pair(&a, &parent, &unrelated, "done");
    assert!(
        unblocked.contains(&child),
        "closing parent that severed inherited blocker must report child unblocked: {unblocked:?}"
    );
}

#[test]
fn batch_close_attributes_feedback_to_closing_items_not_unchanged_siblings() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");

    let epic1 = a.create_with("Epic one", &["--type", "epic"]);
    let b1 = a.create_with("Blocker one", &["--parent", &epic1]);
    let w1 = waiting_on(&a, "Waiter one", &b1);

    let already = a.create("Already done");
    a.bead(["close", &already, "-r", "earlier"]);

    let rows = close_pair(&a, &b1, &already, "batch");
    assert!(
        json_ids(&rows[0]["unblocked"]).contains(&w1),
        "closing item must receive unblocked feedback: {rows:?}"
    );
    assert_eq!(
        rows[0]["epic_progress"][0]["id"].as_str(),
        Some(epic1.as_str()),
        "closing item must receive epic progress: {rows:?}"
    );
    assert_no_feedback(&rows[1]);

    let with_waiter = |name| {
        let epic = a.create_with(&format!("Epic {name}"), &["--type", "epic"]);
        let task = a.create_with(&format!("Task {name}"), &["--parent", &epic]);
        let waiter = waiting_on(&a, &format!("Wait {name}"), &task);
        (epic, task, waiter)
    };
    let [(epic_a, task_a, wait_a), (epic_b, task_b, wait_b)] = ["A", "B"].map(with_waiter);

    let pair = close_pair(&a, &task_a, &task_b, "pair");
    assert_no_feedback(&pair[0]);
    let p1_unblocked = json_ids(&pair[1]["unblocked"]);
    assert!(p1_unblocked.contains(&wait_a) && p1_unblocked.contains(&wait_b));
    let p1_epics = json_ids(&pair[1]["epic_progress"]);
    assert!(
        p1_epics.contains(&epic_a) && p1_epics.contains(&epic_b),
        "batch epic progress must include both epics: {pair:?}"
    );

    let dup_blocker = a.create("Dup blocker");
    let dup_waiter = waiting_on(&a, "Dup waiter", &dup_blocker);
    let dup = a.bead(["close", &dup_blocker, &dup_blocker]).unwrap();
    let dup_rows = dup.as_array().unwrap();
    assert_eq!(
        dup_rows[0]["unblocked"][0]["id"].as_str(),
        Some(dup_waiter.as_str())
    );
    assert!(dup_rows[1].get("unblocked").is_none(), "{dup_rows:?}");
}

mod concurrent_edge_cases;
mod races;

use beadroll_test_support::{Json, Machine, json_ids};

use super::fixtures::{create, machine};

#[test]
fn close_feedback_excludes_unrelated_remote_work_and_claimed_waiters() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let blocker = create(&a, &["Claimed blocker"]);
    let waiter = create(&a, &["Waiter"]);
    a.bead(["dep", "add", &waiter, &blocker]);
    a.bead(["claim", &blocker]);
    b.bead(["sync"]);

    let _unrelated = create(&b, &["Unrelated remote task"]);
    b.bead(["claim", &waiter]);

    let closed = a.bead(["close", &blocker, "-r", "done"]).unwrap();
    let unblocked = closed[0].get("unblocked").and_then(Json::as_array);
    assert!(
        unblocked.is_none_or(|list| list.is_empty()),
        "claimed waiter and unrelated remote task must not appear in unblocked: {closed:?}"
    );
}

#[test]
fn bulk_close_reports_leaves_unblocked_through_shared_ancestor_on_last_row() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");

    let blocker = create(&a, &["Top blocker"]);
    let g0 = create(&a, &["Chain root", "--type", "epic"]);
    let g1 = create(&a, &["Chain mid", "--parent", &g0]);
    let leaf1 = create(&a, &["Leaf one", "--parent", &g1]);
    let leaf2 = create(&a, &["Leaf two", "--parent", &g1]);
    let unrelated = create(&a, &["Unrelated close"]);
    a.bead(["dep", "add", &g0, &blocker]);

    let bulk = a
        .bead(["close", &blocker, &unrelated, "-r", "batch"])
        .unwrap();
    let bulk_rows = bulk.as_array().unwrap();
    assert!(
        bulk_rows[0].get("unblocked").is_none(),
        "batch unblocked feedback attaches to the last closed item: {bulk_rows:?}"
    );
    let last_unblocked = json_ids(&bulk_rows[1]["unblocked"]);
    assert!(
        last_unblocked.contains(&leaf1) && last_unblocked.contains(&leaf2),
        "batch close must report all leaves unblocked through shared ancestor chain: {bulk_rows:?}"
    );
}

#[test]
fn close_feedback_is_order_independent_for_blocked_epic_and_child() {
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "fb");

    let e1 = create(&m, &["Epic one", "-t", "epic"]);
    let a1 = create(&m, &["Child A1", "--parent", &e1]);
    let c1 = create(&m, &["Child C1", "--parent", &e1]);
    let b1 = create(&m, &["Blocker B1"]);
    m.bead(["dep", "add", &e1, &b1]).unwrap();
    let closed_ab = m.bead(["close", &a1, &b1, "-r", "done"]).unwrap();
    let ab_rows = closed_ab.as_array().unwrap();
    let unblocked_ab = json_ids(&ab_rows[1]["unblocked"]);
    assert!(
        unblocked_ab.contains(&c1),
        "closing child before epic blocker must report unblocked sibling: {closed_ab:?}"
    );

    let e2 = create(&m, &["Epic two", "-t", "epic"]);
    let a2 = create(&m, &["Child A2", "--parent", &e2]);
    let c2 = create(&m, &["Child C2", "--parent", &e2]);
    let b2 = create(&m, &["Blocker B2"]);
    m.bead(["dep", "add", &e2, &b2]).unwrap();
    let closed_ba = m.bead(["close", &b2, &a2, "-r", "done"]).unwrap();
    let ba_rows = closed_ba.as_array().unwrap();
    assert!(
        ba_rows[0].get("unblocked").is_none(),
        "batch feedback attaches to the last closed item: {closed_ba:?}"
    );
    let unblocked_ba = json_ids(&ba_rows[1]["unblocked"]);
    assert!(
        unblocked_ba.contains(&c2),
        "closing epic blocker before child must report unblocked sibling: {closed_ba:?}"
    );
}

#[test]
fn recursive_close_of_chain_without_surviving_children_reports_no_unblocked() {
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "rec");
    let head = create(&m, &["Chain 0"]);
    let mut prev = head.clone();
    for idx in 1..6 {
        prev = create(&m, &[&format!("Chain {idx}"), "--parent", &prev]);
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

    let blocker = create(&m, &["Parent blocker"]);
    let parent = create(&m, &["Blocked parent"]);
    let surviving = create(&m, &["Surviving child", "--parent", &parent]);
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

    let ext = create(&a, &["External open blocker"]);
    let parent = create(&a, &["Blocked parent"]);
    let child = create(&a, &["Child inheriting blocker", "--parent", &parent]);
    let unrelated = create(&a, &["Unrelated sibling"]);
    a.bead(["dep", "add", &parent, &ext]);

    let closed = a
        .bead(["close", &parent, &unrelated, "-r", "done"])
        .unwrap();
    let rows = closed.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(
        rows[0].get("unblocked").is_none(),
        "batch feedback attaches to the last closed item: {rows:?}"
    );
    assert!(
        json_ids(&rows[1]["unblocked"]).contains(&child),
        "closing parent that severed inherited blocker must report child unblocked: {rows:?}"
    );
}

#[test]
fn batch_close_attributes_feedback_to_closing_items_not_unchanged_siblings() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");

    let epic1 = create(&a, &["Epic one", "--type", "epic"]);
    let b1 = create(&a, &["Blocker one", "--parent", &epic1]);
    let w1 = create(&a, &["Waiter one"]);
    a.bead(["dep", "add", &w1, &b1]);

    let already = create(&a, &["Already done"]);
    a.bead(["close", &already, "-r", "earlier"]);

    let single_active = a.bead(["close", &b1, &already, "-r", "batch"]).unwrap();
    let rows = single_active.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(
        json_ids(&rows[0]["unblocked"]).contains(&w1),
        "closing item must receive unblocked feedback: {rows:?}"
    );
    assert_eq!(
        rows[0]["epic_progress"][0]["id"].as_str(),
        Some(epic1.as_str()),
        "closing item must receive epic progress: {rows:?}"
    );
    assert!(rows[1].get("unblocked").is_none(), "{rows:?}");
    assert!(rows[1].get("epic_progress").is_none(), "{rows:?}");

    let epic_a = create(&a, &["Epic A", "--type", "epic"]);
    let task_a = create(&a, &["Task A", "--parent", &epic_a]);
    let wait_a = create(&a, &["Wait A"]);
    a.bead(["dep", "add", &wait_a, &task_a]);

    let epic_b = create(&a, &["Epic B", "--type", "epic"]);
    let task_b = create(&a, &["Task B", "--parent", &epic_b]);
    let wait_b = create(&a, &["Wait B"]);
    a.bead(["dep", "add", &wait_b, &task_b]);

    let both = a.bead(["close", &task_a, &task_b, "-r", "pair"]).unwrap();
    let pair = both.as_array().unwrap();
    assert!(
        pair[0].get("unblocked").is_none() && pair[0].get("epic_progress").is_none(),
        "batch feedback attaches to the last closed item: {pair:?}"
    );
    let p1_unblocked = json_ids(&pair[1]["unblocked"]);
    assert!(p1_unblocked.contains(&wait_a) && p1_unblocked.contains(&wait_b));
    let p1_epics = json_ids(&pair[1]["epic_progress"]);
    assert!(
        p1_epics.contains(&epic_a) && p1_epics.contains(&epic_b),
        "batch epic progress must include both epics: {pair:?}"
    );

    let dup_blocker = create(&a, &["Dup blocker"]);
    let dup_waiter = create(&a, &["Dup waiter"]);
    a.bead(["dep", "add", &dup_waiter, &dup_blocker]);
    let dup = a.bead(["close", &dup_blocker, &dup_blocker]).unwrap();
    let dup_rows = dup.as_array().unwrap();
    assert_eq!(
        dup_rows[0]["unblocked"][0]["id"].as_str(),
        Some(dup_waiter.as_str())
    );
    assert!(dup_rows[1].get("unblocked").is_none(), "{dup_rows:?}");
}

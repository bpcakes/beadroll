use beadroll_test_support::{Json, Machine, json_ids, parse_json};

use super::super::fixtures::{create, machine};

#[test]
fn batch_close_reports_peer_reopened_issue_as_skipped_not_already_closed() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let x = create(&a, &["Reopened by peer"]);
    let y = create(&a, &["Open sibling"]);
    a.bead(["close", &x, "-r", "done"]).unwrap();
    b.bead(["sync"]).unwrap();

    b.bead(["reopen", &x, "-r", "needs rework"]).unwrap();

    let json_run = a.run(["close", &x, &y, "-r", "batch", "--json"]);
    json_run.assert_ok();
    let rows = parse_json(&json_run.stdout).unwrap();
    let items = rows.as_array().unwrap();
    assert_eq!(items.len(), 2, "{items:?}");
    assert_eq!(items[0]["id"].as_str(), Some(x.as_str()));
    assert_eq!(items[0]["status"].as_str(), Some("open"), "{items:?}");
    assert_eq!(
        items[0]["unchanged"].as_str(),
        Some("changed during sync"),
        "peer-reopened issue must not be labeled already closed: {items:?}"
    );
    assert_eq!(items[1]["id"].as_str(), Some(y.as_str()));
    assert_eq!(items[1]["status"].as_str(), Some("closed"), "{items:?}");
    assert!(items[1].get("unchanged").is_none(), "{items:?}");

    let x2 = create(&a, &["Reopened by peer human"]);
    let y2 = create(&a, &["Open sibling human"]);
    a.bead(["close", &x2, "-r", "done"]).unwrap();
    b.bead(["sync"]).unwrap();
    b.bead(["reopen", &x2, "-r", "needs rework"]).unwrap();

    let human = a.run(["close", &x2, &y2, "-r", "batch"]);
    human.assert_ok();
    assert!(
        !human.stdout.contains(&format!("Already closed {x2}")),
        "human output must not say Already closed for a peer-reopened issue: {}",
        human.stdout
    );
    assert!(
        human.stdout.contains(&format!("! Skipped {x2}:")),
        "human output should mark peer-reopened issue skipped: {}",
        human.stdout
    );
    assert!(
        human.stdout.contains("changed during sync (now open)"),
        "human output should explain why no close was written: {}",
        human.stdout
    );
}

#[test]
fn closing_tombstone_does_not_claim_peer_unblocked_dependent() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let deleted = create(&a, &["Deleted blocker"]);
    let peer_blocker = create(&a, &["Peer blocker"]);
    let waiter = create(&a, &["Waiting task"]);
    a.bead(["dep", "add", &waiter, &deleted]).unwrap();
    a.bead(["dep", "add", &waiter, &peer_blocker]).unwrap();
    a.bead(["delete", &deleted, "-r", "obsolete"]).unwrap();
    b.bead(["sync"]).unwrap();

    b.bead(["close", &peer_blocker, "-r", "peer fixed it"])
        .unwrap();

    let closed = a.run(["close", &deleted, "-r", "close tombstone"]);
    closed.assert_ok();
    assert!(
        !closed.stdout.contains("Unblocked (now ready)"),
        "closing a tombstone must not take credit for a peer's unblock: {}",
        closed.stdout
    );

    let deleted2 = create(&a, &["Deleted blocker json"]);
    let peer_blocker2 = create(&a, &["Peer blocker json"]);
    let waiter2 = create(&a, &["Waiting task json"]);
    a.bead(["dep", "add", &waiter2, &deleted2]).unwrap();
    a.bead(["dep", "add", &waiter2, &peer_blocker2]).unwrap();
    a.bead(["delete", &deleted2, "-r", "obsolete"]).unwrap();
    b.bead(["sync"]).unwrap();
    b.bead(["close", &peer_blocker2, "-r", "peer fixed it"])
        .unwrap();

    let closed_json = a
        .bead(["close", &deleted2, "-r", "close tombstone"])
        .unwrap();
    assert!(
        closed_json[0]
            .get("unblocked")
            .and_then(Json::as_array)
            .is_none_or(<[_]>::is_empty),
        "closing a tombstone must not report peer-unblocked dependents in JSON: {closed_json:?}"
    );
}

#[test]
fn closing_standalone_issue_reports_peer_added_parent_epic() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let epic = create(&a, &["Peer-linked epic", "-t", "epic"]);
    let solo = create(&a, &["Standalone child"]);
    b.bead(["sync"]).unwrap();

    b.bead(["update", &solo, "--parent", &epic]).unwrap();

    let human = a.run(["close", &solo, "-r", "finished"]);
    human.assert_ok();
    assert!(
        human.stdout.contains(&format!(
            "Epic {epic}: all 1 children done — ready to close"
        )),
        "closing standalone issue must report peer-added parent epic progress: {}",
        human.stdout
    );

    let epic2 = create(&a, &["Peer-linked epic json", "-t", "epic"]);
    let solo2 = create(&a, &["Standalone child json"]);
    b.bead(["sync"]).unwrap();
    b.bead(["update", &solo2, "--parent", &epic2]).unwrap();

    let closed_json = a.bead(["close", &solo2, "-r", "finished"]).unwrap();
    assert!(
        json_ids(&closed_json[0]["epic_progress"]).contains(&epic2),
        "JSON close feedback must include peer-added parent epic: {closed_json:?}"
    );
}

#[test]
fn stale_concurrent_close_by_same_actor_does_not_blame_takeover() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let key = create(&a, &["Shared-actor claimed issue"]);
    a.bead(["claim", &key, "--actor", "shared-owner"]).unwrap();
    b.bead(["sync"]).unwrap();

    b.bead([
        "close",
        &key,
        "-r",
        "first close",
        "--actor",
        "shared-owner",
    ])
    .unwrap();

    let stale_close = a.run([
        "close",
        &key,
        "-r",
        "second close",
        "--actor",
        "shared-owner",
        "--json",
    ]);
    stale_close.assert_ok();
    let rows = parse_json(&stale_close.stdout).unwrap();
    let superseded = rows[0]["superseded"]
        .as_str()
        .expect("second close of ended claim must be superseded");
    assert!(
        !superseded.contains("another owner took over"),
        "same-actor concurrent close must not attribute staleness to a takeover: {superseded}"
    );
    assert!(
        superseded.contains("already closed"),
        "stale close message should explain the claim was already closed: {superseded}"
    );
}

#[test]
fn batch_close_of_children_under_closed_epics_omits_closed_epic_feedback() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let mut children = Vec::new();
    for idx in 0..4 {
        let epic = create(&a, &[&format!("Closed epic {idx}"), "-t", "epic"]);
        let child = create(&a, &[&format!("Open child {idx}"), "--parent", &epic]);
        a.bead(["close", &epic, "-r", "closed early"]).unwrap();
        children.push(child);
    }
    b.bead(["sync"]).unwrap();
    let _peer_note = create(&b, &["Remote peer change"]);

    let mut args = vec!["close"];
    args.extend(children.iter().map(String::as_str));
    let closed = a.bead(args).unwrap();
    let rows = closed.as_array().unwrap();
    assert_eq!(rows.len(), children.len(), "{rows:?}");
    assert!(
        rows.iter()
            .all(|row| row.get("epic_progress").is_none() && row.get("unblocked").is_none()),
        "closing children of already-closed epics must not emit epic_progress or unblocked: {rows:?}"
    );
}

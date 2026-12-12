use beadroll_test_support::{Json, Machine, json_ids, parse_json};

use super::super::fixtures::races::{
    NO_PUBLISH, during_sibling_sync, publish_key_collision, publish_losing_close, renumbered_key,
};
use super::super::fixtures::{machine, rust_machine};

use super::{assert_no_feedback, close_pair, close_without_unblocking, waiting_on};

fn peer_takes_over(local: &Machine, peer: &Machine, key: &str) {
    local.bead(["claim", key]).unwrap();
    peer.bead(["sync"]).unwrap();
    peer.bead(["takeover", key, "-r", "peer owns it"]).unwrap();
}

#[test]
fn close_omits_candidate_when_only_superseded_cause_lost_its_dependency() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let keep = a.create("Surviving close A");
    let taken = a.create("Superseded close B");
    let waiter = waiting_on(&a, "Waiter X", &taken);
    peer_takes_over(&a, &b, &taken);
    b.bead(["dep", "remove", &waiter, &taken]).unwrap();

    let rows = close_pair(&a, &keep, &taken, "done");
    assert!(
        rows[1]["superseded"].as_str().is_some(),
        "second issue must be superseded by takeover: {rows:?}"
    );
    assert!(
        rows.iter().all(|row| {
            row.get("unblocked")
                .is_none_or(|list| !json_ids(list).contains(&waiter))
        }),
        "waiter whose only cause was superseded must not be attributed to surviving close: {rows:?}"
    );
}

#[test]
fn close_marks_superseded_on_push_warning_and_omits_unblocked() {
    let sandbox = crate::sandbox();
    let a = rust_machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let taken = a.create("Taken issue");
    waiting_on(&a, "Waiter on taken", &taken);
    peer_takes_over(&a, &b, &taken);
    b.bead(["close", &taken, "-r", "peer closed it"]).unwrap();

    let push_failed = a
        .cmd(["close", &taken, "-r", "local stale close", "--json"])
        .failpoints(NO_PUBLISH)
        .run();
    push_failed.assert_ok();
    let rows = parse_json(&push_failed.stdout).unwrap();
    assert!(
        rows[0]["superseded"].as_str().is_some(),
        "fetched peer takeover/close must mark local close superseded on push warning: {rows:?}"
    );
    assert!(
        rows[0]["unpublished"].as_str().is_some(),
        "push warning must still be attached: {rows:?}"
    );
    assert!(
        rows[0].get("unblocked").is_none(),
        "superseded close must not be credited with unblocked work: {rows:?}"
    );
}

#[test]
fn close_omits_unblocked_when_peer_removed_dependency() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let solo = a.create("Solo blocker");
    let solo_waiter = waiting_on(&a, "Solo waiter", &solo);
    b.bead(["sync"]).unwrap();
    b.bead(["dep", "remove", &solo_waiter, &solo]).unwrap();

    let closed = a.bead(["close", &solo, "-r", "done"]).unwrap();
    assert!(
        closed[0].get("unblocked").is_none(),
        "candidate whose dependency was already removed by peer must not appear in unblocked: {closed:?}"
    );
}

fn disputed_child(local: &Machine, peer: &Machine, title: &str) -> String {
    let epic = local.create_with(&format!("{title} epic"), &["--type", "epic"]);
    let child = local.create_with(&format!("{title} child"), &["--parent", &epic]);
    peer.bead(["sync"]).unwrap();
    peer.bead(["update", &child, "--status", "blocked"])
        .unwrap();
    child
}

fn assert_disputed(row: &Json) {
    assert!(row.get("epic_progress").is_none(), "{row:?}");
    assert!(
        row["conflicted"]
            .as_array()
            .is_some_and(|fields| fields.iter().any(|f| f.as_str() == Some("status"))),
        "{row:?}"
    );
}

#[test]
fn disputed_unclaimed_close_warns_and_omits_epic_feedback() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");

    let child = disputed_child(&a, &b, "Unclaimed");
    let disputed_close = a.run(["close", &child, "-r", "done", "--json"]);
    disputed_close.assert_ok();
    let rows = parse_json(&disputed_close.stdout).unwrap();
    assert_disputed(&rows[0]);

    let child2 = disputed_child(&a, &b, "Human conflict");
    let human = a.run(["close", &child2, "-r", "done"]);
    human.assert_ok();
    assert!(
        human.stdout.contains("status has a concurrent conflict"),
        "human close must warn when post-exchange status is disputed: {}",
        human.stdout
    );
}

#[test]
fn unclaimed_close_refreshes_post_sync_key_after_collision() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");

    let blocker = a.create("Unclaimed key collision");
    waiting_on(&a, "Waiter for unclaimed", &blocker);
    b.bead(["sync"]);

    let blocker_uid = publish_key_collision(&a, &b, &blocker);

    let human_close = a.run(["close", &blocker, "-r", "done"]);
    human_close.assert_ok();
    let post_key = renumbered_key(&a, &blocker_uid, &blocker);
    assert!(
        human_close.stdout.contains(&format!("Closed {post_key}:")),
        "unclaimed close must report post-sync key {post_key}, not {blocker}: {}",
        human_close.stdout
    );
}

#[test]
fn same_owner_winning_close_keeps_unblocked_feedback_against_peer_race() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");

    let claimed_blocker = a.create("Claimed race blocker");
    let claimed_waiter = waiting_on(&a, "Waiter for claimed", &claimed_blocker);
    a.bead(["claim", &claimed_blocker, "--actor", "same-owner"]);
    b.bead(["sync"]);

    publish_losing_close(&a, &b, &claimed_blocker, "same-owner");

    let closed = a
        .bead([
            "close",
            &claimed_blocker,
            "-r",
            "mine",
            "--actor",
            "same-owner",
        ])
        .unwrap();
    assert!(
        closed[0].get("superseded").is_none(),
        "winning same-owner close must not be marked superseded: {closed:?}"
    );
    assert!(
        json_ids(&closed[0]["unblocked"]).contains(&claimed_waiter),
        "winning same-owner close must keep unblocked feedback: {closed:?}"
    );
}

#[test]
fn unclaimed_online_close_publishes_before_reporting_unblocked() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let blocker = a.create("Unclaimed blocker");
    let waiter = waiting_on(&a, "Waiting task", &blocker);
    b.bead(["sync"]);

    let second_blocker = b.create("Remote second blocker");
    b.bead(["dep", "add", &waiter, &second_blocker]);

    close_without_unblocking(&a, &blocker);

    b.bead(["sync"]);
    assert_eq!(b.show(&blocker)["status"].as_str(), Some("closed"));
}

fn mixed_close(prepare_sibling: impl FnOnce(&Machine, &Machine) -> String) -> Json {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let epic = a.create_with("Surviving epic", &["--type", "epic"]);
    let child = a.create_with("Surviving child", &["--parent", &epic]);
    let waiter = waiting_on(&a, "Waiter on surviving", &child);
    let sibling = prepare_sibling(&a, &b);

    let [row, other] = close_pair(&a, &child, &sibling, "done");
    let mut unblocked = json_ids(&row["unblocked"]);
    let mut expected = [epic.as_str(), waiter.as_str()];
    unblocked.sort_unstable();
    expected.sort_unstable();
    assert_eq!(unblocked, expected, "{row:?}");
    assert_eq!(json_ids(&row["epic_progress"]), [epic], "{row:?}");
    other
}

#[test]
fn mixed_close_preserves_feedback_for_surviving_issue_when_sibling_is_superseded() {
    let sibling = mixed_close(|a, b| {
        let epic = a.create_with("Superseded epic", &["--type", "epic"]);
        let taken = a.create_with("Superseded child", &["--parent", &epic]);
        waiting_on(a, "Waiter on superseded", &taken);
        peer_takes_over(a, b, &taken);
        b.bead(["close", &taken, "-r", "peer finished it"]).unwrap();
        taken
    });
    assert!(sibling["superseded"].as_str().is_some(), "{sibling:?}");
    assert_no_feedback(&sibling);
}

#[test]
fn mixed_close_preserves_feedback_for_surviving_issue_when_sibling_status_is_disputed() {
    let sibling = mixed_close(|a, b| disputed_child(a, b, "Disputed"));
    assert_disputed(&sibling);
}

#[test]
fn close_detects_superseded_after_sibling_worktree_merge_and_unexchanged_push() {
    let sandbox = crate::sandbox();
    let a = rust_machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let key = a.create("Shared close race");
    peer_takes_over(&a, &b, &key);

    let closed = during_sibling_sync(
        &sandbox,
        &a,
        &["close", &key, "-r", "local close", "--json"],
    );
    let rows = parse_json(&closed.stdout).unwrap();
    assert!(
        rows[0]["superseded"].as_str().is_some(),
        "sibling worktree merge of takeover must mark close superseded even on unexchanged push failure: {rows:?}"
    );
    assert!(
        rows[0]["unpublished"].as_str().is_some(),
        "push failure warning must still accompany superseded: {rows:?}"
    );
}

#[test]
fn unclaimed_close_reports_status_conflict_after_sibling_sync_and_unexchanged_push() {
    let sandbox = crate::sandbox();
    let a = rust_machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let key = a.create("Unclaimed conflict race");
    b.bead(["sync"]).unwrap();
    b.bead(["update", &key, "--status", "blocked"]).unwrap();

    let closed = during_sibling_sync(&sandbox, &a, &["close", &key, "-r", "local close"]);
    assert!(
        closed.stdout.contains("status has a concurrent conflict"),
        "unclaimed close must report sibling-merged status conflict even on unexchanged push: {}",
        closed.stdout
    );
}

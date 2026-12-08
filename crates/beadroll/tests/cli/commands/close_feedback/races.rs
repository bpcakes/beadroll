use beadroll_test_support::events::Event;
use beadroll_test_support::{Gate, Json, Machine, beside, json, json_ids, parse_json};

use super::super::fixtures::{create, first_event_id, machine, rust_machine, write_segment};

#[test]
fn close_omits_candidate_when_only_superseded_cause_lost_its_dependency() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let keep = create(&a, &["Surviving close A"]);
    let taken = create(&a, &["Superseded close B"]);
    let waiter = create(&a, &["Waiter X"]);
    a.bead(["dep", "add", &waiter, &taken]).unwrap();
    a.bead(["claim", &taken]).unwrap();
    b.bead(["sync"]).unwrap();

    b.bead(["takeover", &taken, "-r", "peer owns B"]).unwrap();
    b.bead(["dep", "remove", &waiter, &taken]).unwrap();

    let closed = a.bead(["close", &keep, &taken, "-r", "done"]).unwrap();
    let rows = closed.as_array().unwrap();
    assert_eq!(rows.len(), 2, "{closed:?}");
    assert!(
        rows[0].get("superseded").is_none(),
        "first issue must survive close: {rows:?}"
    );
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
    let taken = create(&a, &["Taken issue"]);
    let waiter = create(&a, &["Waiter on taken"]);
    a.bead(["dep", "add", &waiter, &taken]).unwrap();
    a.bead(["claim", &taken]).unwrap();
    b.bead(["sync"]).unwrap();

    b.bead(["takeover", &taken, "-r", "peer owns it"]).unwrap();
    b.bead(["close", &taken, "-r", "peer closed it"]).unwrap();

    let push_failed = a
        .cmd(["close", &taken, "-r", "local stale close", "--json"])
        .failpoints("publish.result@always=error(REMOTE_UNREACHABLE);backoff@always=skip")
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
    let solo = create(&a, &["Solo blocker"]);
    let solo_waiter = create(&a, &["Solo waiter"]);
    a.bead(["dep", "add", &solo_waiter, &solo]).unwrap();
    b.bead(["sync"]).unwrap();
    b.bead(["dep", "remove", &solo_waiter, &solo]).unwrap();

    let closed = a.bead(["close", &solo, "-r", "done"]).unwrap();
    assert!(
        closed[0].get("unblocked").is_none(),
        "candidate whose dependency was already removed by peer must not appear in unblocked: {closed:?}"
    );
}

#[test]
fn disputed_unclaimed_close_warns_and_omits_epic_feedback() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");

    let epic = create(&a, &["Parent epic", "--type", "epic"]);
    let child = create(&a, &["Unclaimed child", "--parent", &epic]);
    b.bead(["sync"]);
    b.bead(["update", &child, "--status", "blocked"]);

    let disputed_close = a.run(["close", &child, "-r", "done", "--json"]);
    disputed_close.assert_ok();
    let rows = parse_json(&disputed_close.stdout).unwrap();
    assert!(
        rows[0].get("epic_progress").is_none(),
        "disputed close must not credit parent epic_progress: {rows:?}"
    );
    assert!(
        rows[0]["conflicted"]
            .as_array()
            .is_some_and(|d| d.iter().any(|f| f.as_str() == Some("status"))),
        "{rows:?}"
    );

    let epic2 = create(&a, &["Human conflict epic", "--type", "epic"]);
    let child2 = create(&a, &["Human conflict child", "--parent", &epic2]);
    b.bead(["sync"]);
    b.bead(["update", &child2, "--status", "blocked"]);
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

    let blocker = create(&a, &["Unclaimed key collision"]);
    let waiter = create(&a, &["Waiter for unclaimed"]);
    a.bead(["dep", "add", &waiter, &blocker]);
    b.bead(["sync"]);

    let blocker_uid = a.show(&blocker)["uid"].as_str().unwrap().to_owned();
    let a_machine = a.bead(["info"]).unwrap()["machine"]
        .as_str()
        .unwrap()
        .to_owned();
    let init_id = first_event_id(&b, &a_machine);
    let earlier_uid = "01900000-0000-7000-8000-000000000088";
    let earlier_create = Event::new(earlier_uid, "create")
        .replica("c1c2c3d4")
        .deps(&[&init_id])
        .actor(json!({"agent": "codex"}))
        .issue(earlier_uid)
        .data(json!({
            "key": (blocker.as_str()),
            "fields": {"title": "Earlier owner", "issue_type": "task", "priority": 2, "status": "open"}
        }))
        .json();
    write_segment(&b, "c1c2c3d4", &[earlier_create]);
    b.bead(["sync"]);

    let human_close = a.run(["close", &blocker, "-r", "done"]);
    human_close.assert_ok();
    let post_key = a.bead(["show", &blocker_uid, "--by-uid"]).unwrap()[0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(post_key, blocker, "collision must renumber blocker");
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

    let claimed_blocker = create(&a, &["Claimed race blocker"]);
    let claimed_waiter = create(&a, &["Waiter for claimed"]);
    a.bead(["dep", "add", &claimed_waiter, &claimed_blocker]);
    a.bead(["claim", &claimed_blocker, "--actor", "same-owner"]);
    b.bead(["sync"]);

    let shown = a.show(&claimed_blocker);
    let uid = shown["uid"].as_str().unwrap().to_owned();
    let claim_id = shown["claim"]["id"].as_str().unwrap().to_owned();
    let losing_close = Event::new("01ff0000-0000-7000-8000-000000000019", "close")
        .replica("d1d2d3d4")
        .deps(&[&claim_id])
        .actor(json!({"name": "same-owner"}))
        .issue(&uid)
        .data(json!({"claim": (claim_id.as_str()), "reason": "peer later"}))
        .json();
    write_segment(&b, "d1d2d3d4", &[losing_close]);
    b.bead(["sync"]);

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
    let blocker = create(&a, &["Unclaimed blocker"]);
    let waiter = create(&a, &["Waiting task"]);
    a.bead(["dep", "add", &waiter, &blocker]);
    b.bead(["sync"]);

    let second_blocker = create(&b, &["Remote second blocker"]);
    b.bead(["dep", "add", &waiter, &second_blocker]);

    let closed = a.bead(["close", &blocker, "-r", "done"]).unwrap();
    let unblocked = closed[0].get("unblocked").and_then(Json::as_array);
    assert!(
        unblocked.is_none_or(|list| list.is_empty()),
        "online unclaimed close must publish and merge remote blocker before reporting unblocked: {closed:?}"
    );

    b.bead(["sync"]);
    assert_eq!(b.show(&blocker)["status"].as_str(), Some("closed"));
}

#[test]
fn mixed_close_preserves_feedback_for_surviving_issue_when_sibling_is_superseded() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let epic_keep = create(&a, &["Surviving epic", "--type", "epic"]);
    let keep = create(&a, &["Surviving child", "--parent", &epic_keep]);
    let waiter_keep = create(&a, &["Waiter on surviving"]);
    a.bead(["dep", "add", &waiter_keep, &keep]).unwrap();

    let epic_taken = create(&a, &["Superseded epic", "--type", "epic"]);
    let taken = create(&a, &["Superseded child", "--parent", &epic_taken]);
    let waiter_taken = create(&a, &["Waiter on superseded"]);
    a.bead(["dep", "add", &waiter_taken, &taken]).unwrap();
    a.bead(["claim", &taken]).unwrap();
    b.bead(["sync"]).unwrap();

    b.bead(["takeover", &taken, "-r", "peer owns it"]).unwrap();
    b.bead(["close", &taken, "-r", "peer finished it"]).unwrap();

    let closed = a.bead(["close", &keep, &taken, "-r", "done"]).unwrap();
    let rows = closed.as_array().unwrap();
    assert_eq!(rows.len(), 2, "{closed:?}");
    assert!(rows[0].get("superseded").is_none(), "{rows:?}");
    assert!(rows[1]["superseded"].as_str().is_some(), "{rows:?}");
    let unblocked = json_ids(&rows[0]["unblocked"]);
    assert!(
        unblocked.contains(&waiter_keep),
        "surviving close must keep its unblocked feedback: {rows:?}"
    );
    assert!(
        !unblocked.contains(&waiter_taken),
        "superseded close must not credit its dependent: {rows:?}"
    );
    let epics = json_ids(&rows[0]["epic_progress"]);
    assert!(
        epics.contains(&epic_keep),
        "surviving close must keep its epic_progress feedback: {rows:?}"
    );
    assert!(
        !epics.contains(&epic_taken),
        "superseded close must not credit its parent epic: {rows:?}"
    );
    assert!(rows[1].get("unblocked").is_none(), "{rows:?}");
    assert!(rows[1].get("epic_progress").is_none(), "{rows:?}");
}

#[test]
fn mixed_close_preserves_feedback_for_surviving_issue_when_sibling_status_is_disputed() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let epic_keep = create(&a, &["Clean epic", "--type", "epic"]);
    let keep = create(&a, &["Clean child", "--parent", &epic_keep]);
    let waiter_keep = create(&a, &["Waiter on clean"]);
    a.bead(["dep", "add", &waiter_keep, &keep]).unwrap();

    let epic_disputed = create(&a, &["Disputed epic", "--type", "epic"]);
    let disputed = create(&a, &["Disputed child", "--parent", &epic_disputed]);
    b.bead(["sync"]).unwrap();

    b.bead(["update", &disputed, "--status", "blocked"])
        .unwrap();

    let closed = a.bead(["close", &keep, &disputed, "-r", "done"]).unwrap();
    let rows = closed.as_array().unwrap();
    assert_eq!(rows.len(), 2, "{closed:?}");
    assert!(
        rows[1]["conflicted"]
            .as_array()
            .is_some_and(|fields| fields.iter().any(|f| f.as_str() == Some("status"))),
        "{rows:?}"
    );
    assert!(
        json_ids(&rows[0]["unblocked"]).contains(&waiter_keep),
        "surviving close must keep its unblocked feedback despite sibling dispute: {rows:?}"
    );
    let epics = json_ids(&rows[0]["epic_progress"]);
    assert!(
        epics.contains(&epic_keep) && !epics.contains(&epic_disputed),
        "only the surviving close's epic must appear in epic_progress: {rows:?}"
    );
    assert!(rows[1].get("epic_progress").is_none(), "{rows:?}");
}

#[test]
fn close_detects_superseded_after_sibling_worktree_merge_and_unexchanged_push() {
    let sandbox = crate::sandbox();
    let a = rust_machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let key = create(&a, &["Shared close race"]);
    a.bead(["claim", &key]).unwrap();
    b.bead(["sync"]).unwrap();
    b.bead(["takeover", &key, "-r", "peer took over"]).unwrap();

    let gate = Gate::new(&sandbox, "close-sibling-merge");
    let failpoint = format!(
        "fetch.fetched@nth(1)={};publish.result@always=error(REMOTE_UNREACHABLE);backoff@always=skip",
        gate.action()
    );
    let (closed, met) = beside(
        || {
            a.cmd(["close", &key, "-r", "local close", "--json"])
                .failpoints(&failpoint)
                .run()
        },
        |finished| {
            gate.meet(finished, || {
                let pulled = a
                    .cmd(["sync", "--json"])
                    .failpoints(
                        "publish.result@always=error(REMOTE_UNREACHABLE);backoff@always=skip",
                    )
                    .run();
                assert_eq!(pulled.returncode(), 1, "{}", pulled.stdout);
            })
        },
    );
    assert!(met.is_some(), "close never reached fetch.fetched gate");
    closed.assert_ok();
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
    let key = create(&a, &["Unclaimed conflict race"]);
    b.bead(["sync"]).unwrap();
    b.bead(["update", &key, "--status", "blocked"]).unwrap();

    let gate = Gate::new(&sandbox, "unclaimed-close-sibling-merge");
    let failpoint = format!(
        "fetch.fetched@nth(1)={};publish.result@always=error(REMOTE_UNREACHABLE);backoff@always=skip",
        gate.action()
    );
    let (closed, met) = beside(
        || {
            a.cmd(["close", &key, "-r", "local close"])
                .failpoints(&failpoint)
                .run()
        },
        |finished| {
            gate.meet(finished, || {
                let pulled = a
                    .cmd(["sync", "--json"])
                    .failpoints(
                        "publish.result@always=error(REMOTE_UNREACHABLE);backoff@always=skip",
                    )
                    .run();
                assert_eq!(pulled.returncode(), 1, "{}", pulled.stdout);
            })
        },
    );
    assert!(met.is_some(), "close never reached fetch.fetched gate");
    closed.assert_ok();
    assert!(
        closed.stdout.contains("status has a concurrent conflict"),
        "unclaimed close must report sibling-merged status conflict even on unexchanged push: {}",
        closed.stdout
    );
}

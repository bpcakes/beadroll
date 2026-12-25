use super::tests_mine::{
    replay_slice, retract_op, roundtrip_watch_state, seed_mine_from_cursor, seed_mine_state,
    step_mine_stream,
};
use super::tests_mine_history::step_monotonic;
use super::*;
use crate::board::fixtures::{ev_id, msg_ev, open_ev, rep};
use crate::board::{
    ActorMeta, BASELINE_WINDOW_MS, BoardCursor, BoardEvent, BoardOp, ClearAwaiting, InboxOptions,
    InboxScope, MessageAwaitDelta, RetractState, ThreadAwaitDelta, ThreadStatus, is_unseen_event,
    plan_board_inbox_scoped,
};

#[test]
fn personal_watch_restores_retracted_context_root_without_new_personal_message() {
    let caller = BoardCaller::by_handle("georg").unwrap();
    let replica = rep("44444444");
    let now = 1_750_000_000_000;
    let root = ev_id(now, 1);
    let mention = ev_id(now, 2);
    let mut events = vec![
        open_ev(
            root,
            (replica, "alice"),
            vec![],
            "eng",
            "context root",
            "fyi",
            &[],
        ),
        msg_ev(
            mention,
            (replica, "carol"),
            vec![root],
            root,
            "cc @georg",
            None,
            MessageAwaitDelta::default(),
        ),
    ];
    let proj1 = replay_slice(replica, &events);
    let mut state = seed_mine_state(&proj1, &caller, now);
    assert_eq!(step_mine_stream(&proj1, &caller, &mut state, now).len(), 2);
    assert!(!state.watched_threads[&root].root_retracted);

    let retract_id = ev_id(now, 3);
    for (id, dep, target_state) in [
        (retract_id, mention, RetractState::Retracted),
        (ev_id(now, 4), retract_id, RetractState::Active),
    ] {
        events.push(retract_op(id, (replica, "alice"), dep, root, target_state));
        let emitted = step_mine_stream(&replay_slice(replica, &events), &caller, &mut state, now);
        assert_eq!(emitted.len(), 1);
        match (target_state, &emitted[0].payload) {
            (
                RetractState::Retracted,
                WatchEventPayload::Retract {
                    msg_uid,
                    is_root: true,
                    ..
                },
            ) => assert_eq!(*msg_uid, root),
            (
                RetractState::Active,
                WatchEventPayload::Restore {
                    msg_uid,
                    is_root: true,
                    ..
                },
            ) => assert_eq!(*msg_uid, root),
            other => panic!("unexpected payload: {other:?}"),
        }
    }
    assert!(!state.watched_threads[&root].root_retracted);
    assert!(
        state.watched_threads[&root]
            .known_active_messages
            .contains(&root)
    );
}

#[test]
fn personal_watch_withholds_unseen_pre_retracted_message_after_mention_is_retracted() {
    let caller = BoardCaller::by_handle("georg").unwrap();
    let replica = rep("55555555");
    let now = 1_750_000_000_000;
    let root = ev_id(now, 1);
    let hidden = ev_id(now, 2);
    let hide_op = ev_id(now, 3);
    let mention = ev_id(now, 4);
    let mut events = vec![
        open_ev(root, (replica, "alice"), vec![], "eng", "root", "fyi", &[]),
        msg_ev(
            hidden,
            (replica, "alice"),
            vec![root],
            root,
            "pre-retracted unrelated reply",
            None,
            MessageAwaitDelta::default(),
        ),
        retract_op(
            hide_op,
            (replica, "alice"),
            hidden,
            hidden,
            RetractState::Retracted,
        ),
        msg_ev(
            mention,
            (replica, "carol"),
            vec![hide_op],
            root,
            "cc @georg",
            None,
            MessageAwaitDelta::default(),
        ),
    ];
    let proj_initial = replay_slice(replica, &events[..3]);
    let mut state = seed_mine_state(&proj_initial, &caller, now);

    // Delivering the mention delivers root + mention while `hidden` stays deferred_retracted.
    let first = step_mine_stream(&replay_slice(replica, &events), &caller, &mut state, now);
    assert_eq!(first.len(), 2);

    // Retracting the sole mention ends involvement; restoring `hidden` must stay withheld.
    let retract_mention = ev_id(now, 5);
    let restore_hidden = ev_id(now, 6);
    events.extend([
        retract_op(
            retract_mention,
            (replica, "carol"),
            mention,
            mention,
            RetractState::Retracted,
        ),
        retract_op(
            restore_hidden,
            (replica, "alice"),
            retract_mention,
            hidden,
            RetractState::Active,
        ),
    ]);
    let after_restore = replay_slice(replica, &events);
    let emitted = step_mine_stream(&after_restore, &caller, &mut state, now);
    assert!(matches!(
        emitted.as_slice(),
        [WatchEvent {
            payload: WatchEventPayload::Retract { msg_uid, .. },
            ..
        }] if *msg_uid == mention
    ));
    let coverage = ValidatedCoverage::validate_with_projection(&state.cursor, &after_restore);
    assert!(is_unseen_event(&state.cursor, &coverage, root, hidden));
    assert!(
        plan_board_inbox_scoped(
            "main",
            &after_restore,
            &state.cursor,
            &caller,
            None,
            InboxScope::Mine,
            InboxOptions::default(),
        )
        .items
        .is_empty()
    );

    // Re-involving `@georg` delivers the pending restored `hidden` message alongside the new ping.
    let re_mention = ev_id(now, 7);
    events.push(msg_ev(
        re_mention,
        (replica, "carol"),
        vec![restore_hidden],
        root,
        "back in @georg",
        None,
        MessageAwaitDelta::default(),
    ));
    let resumed = step_mine_stream(&replay_slice(replica, &events), &caller, &mut state, now);
    assert_eq!(resumed.len(), 2);
}

#[test]
fn personal_watch_withholds_baseline_covered_pre_retracted_reply_after_involvement_ends() {
    let caller = BoardCaller::by_handle("georg").unwrap();
    let replica = rep("56565656");
    let now = 1_750_000_000_000;
    let two_days_ago = now - 2 * BASELINE_WINDOW_MS;
    let root = ev_id(two_days_ago, 1);
    let old_reply = ev_id(two_days_ago + 1_000, 2);
    let old_retract = ev_id(two_days_ago + 2_000, 3);
    let mut events = vec![
        open_ev(
            root,
            (replica, "alice"),
            vec![],
            "eng",
            "old root",
            "fyi",
            &[],
        ),
        msg_ev(
            old_reply,
            (replica, "alice"),
            vec![root],
            root,
            "two-day-old pre-retracted unrelated reply",
            None,
            MessageAwaitDelta::default(),
        ),
        retract_op(
            old_retract,
            (replica, "alice"),
            old_reply,
            old_reply,
            RetractState::Retracted,
        ),
    ];
    let old_proj = replay_slice(replica, &events);
    let initial_cursor = BoardCursor::seed_initial(&old_proj, &caller, now);
    let old_cov = ValidatedCoverage::validate_with_projection(&initial_cursor, &old_proj);
    assert!(old_cov.covers_by_baseline(root, old_reply));
    assert!(!is_unseen_event(&initial_cursor, &old_cov, root, old_reply));

    let mut state = roundtrip_watch_state(
        &caller,
        seed_mine_from_cursor(&old_proj, &caller, initial_cursor, now),
    );
    let mention = ev_id(now + 1_000, 4);
    events.push(msg_ev(
        mention,
        (replica, "carol"),
        vec![old_retract],
        root,
        "cc @georg",
        None,
        MessageAwaitDelta::default(),
    ));
    let delivered = step_mine_stream(&replay_slice(replica, &events), &caller, &mut state, now);
    assert_eq!(delivered.len(), 1);
    state = roundtrip_watch_state(&caller, state);

    // Withdraw Georg's mention and restore the two-day-old pre-retracted reply: only Retract(mention) may fire.
    let retract_mention = ev_id(now + 2_000, 5);
    let restore_old = ev_id(now + 3_000, 6);
    events.extend([
        retract_op(
            retract_mention,
            (replica, "carol"),
            mention,
            mention,
            RetractState::Retracted,
        ),
        retract_op(
            restore_old,
            (replica, "alice"),
            retract_mention,
            old_reply,
            RetractState::Active,
        ),
    ]);
    let after_restore = replay_slice(replica, &events);
    let emitted = step_mine_stream(&after_restore, &caller, &mut state, now);
    assert!(matches!(
        emitted.as_slice(),
        [WatchEvent {
            payload: WatchEventPayload::Retract { msg_uid, .. },
            ..
        }] if *msg_uid == mention
    ));
}

#[test]
fn personal_watch_stops_streaming_unrelated_state_changes_after_request_is_cleared() {
    let caller = BoardCaller::by_handle("georg").unwrap();
    let replica = rep("66666666");
    let now = 1_750_000_000_000;
    let root = ev_id(now, 1);
    let mut events = vec![open_ev(
        root,
        (replica, "alice"),
        vec![],
        "ops",
        "need quick check",
        "question",
        &["georg"],
    )];
    let empty_proj = replay_slice(replica, &[]);
    let mut state = seed_mine_state(&empty_proj, &caller, now);
    assert_eq!(
        step_mine_stream(&replay_slice(replica, &events), &caller, &mut state, now).len(),
        1
    );

    let clear_id = ev_id(now, 2);
    events.push(BoardEvent {
        id: clear_id,
        replica,
        deps: vec![root],
        actor: ActorMeta::named("alice"),
        op: BoardOp::ThreadAwait {
            thread_uid: root,
            delta: ThreadAwaitDelta {
                await_clear: ClearAwaiting::Clear,
                await_add: vec!["carol".to_owned()],
                ..ThreadAwaitDelta::default()
            },
        },
    });
    let cleared = step_mine_stream(&replay_slice(replica, &events), &caller, &mut state, now);
    assert!(matches!(
        cleared.as_slice(),
        [WatchEvent {
            caller_actionable: false,
            payload: WatchEventPayload::Await {
                previous_caller_actionable: true,
                ..
            },
            ..
        }]
    ));

    let esc_id = ev_id(now, 3);
    let res_id = ev_id(now, 4);
    events.extend([
        BoardEvent {
            id: esc_id,
            replica,
            deps: vec![clear_id],
            actor: ActorMeta::named("alice"),
            op: BoardOp::ThreadAwait {
                thread_uid: root,
                delta: ThreadAwaitDelta {
                    await_add: vec!["dave".to_owned()],
                    kind: Some("blocker".to_owned()),
                    ..ThreadAwaitDelta::default()
                },
            },
        },
        BoardEvent {
            id: res_id,
            replica,
            deps: vec![esc_id],
            actor: ActorMeta::named("carol"),
            op: BoardOp::ThreadStatus {
                thread_uid: root,
                status: ThreadStatus::Resolved,
                reason: Some("settled between alice and carol".to_owned()),
            },
        },
    ]);
    assert!(step_mine_stream(&replay_slice(replica, &events), &caller, &mut state, now).is_empty());

    // Retracting the previously delivered root still notifies Georg.
    events.push(retract_op(
        ev_id(now, 5),
        (replica, "alice"),
        res_id,
        root,
        RetractState::Retracted,
    ));
    let retracted = step_mine_stream(&replay_slice(replica, &events), &caller, &mut state, now);
    assert!(matches!(
        retracted.as_slice(),
        [WatchEvent {
            payload: WatchEventPayload::Retract { msg_uid, is_root: true, .. },
            ..
        }] if *msg_uid == root
    ));
}

#[test]
fn personal_watch_does_not_restore_undelivered_baseline_root_after_clearance() {
    let caller = BoardCaller::by_handle("bob").unwrap();
    let replica = rep("71717171");
    let now = 1_750_000_000_000;
    let two_days_ago = now - 2 * BASELINE_WINDOW_MS;
    let root = ev_id(two_days_ago, 1);
    let mut events = vec![open_ev(
        root,
        (replica, "alice"),
        vec![],
        "ops",
        "old baseline-only question",
        "question",
        &["bob"],
    )];

    let initial_proj = replay_slice(replica, &events);
    let initial_cursor = BoardCursor::seed_initial(&initial_proj, &caller, now);
    let cov = ValidatedCoverage::validate_with_projection(&initial_cursor, &initial_proj);
    assert!(cov.covers_by_baseline(root, root));
    assert!(!cov.covers_by_thread_only(root, root));

    let mut state = roundtrip_watch_state(
        &caller,
        seed_mine_from_cursor(&initial_proj, &caller, initial_cursor, now),
    );
    assert!(
        state.watched_threads[&root]
            .known_active_messages
            .is_empty()
    );
    assert!(state.watched_threads[&root].awaiting.caller_actionable);

    // Clear the ask and retract the old root between polls.
    let clear_id = ev_id(now + 1_000, 2);
    let retract_id = ev_id(now + 2_000, 3);
    events.extend([
        BoardEvent {
            id: clear_id,
            replica,
            deps: vec![root],
            actor: ActorMeta::named("alice"),
            op: BoardOp::ThreadAwait {
                thread_uid: root,
                delta: ThreadAwaitDelta {
                    await_clear: ClearAwaiting::Clear,
                    ..ThreadAwaitDelta::default()
                },
            },
        },
        retract_op(
            retract_id,
            (replica, "alice"),
            clear_id,
            root,
            RetractState::Retracted,
        ),
    ]);
    let cleared = step_monotonic(&replay_slice(replica, &events), &caller, &mut state, now);
    assert_eq!(cleared.len(), 2, "{cleared:?}");
    state = roundtrip_watch_state(&caller, state);

    // Restoring the never-delivered baseline-only root after clearance must emit nothing and clear
    // its suppressed retraction so later involvement cannot leak a stale Restore.
    let restore_id = ev_id(now + 3_000, 4);
    events.push(retract_op(
        restore_id,
        (replica, "alice"),
        retract_id,
        root,
        RetractState::Active,
    ));
    let after_restore = step_monotonic(&replay_slice(replica, &events), &caller, &mut state, now);
    assert!(after_restore.is_empty(), "{after_restore:?}");
    state = roundtrip_watch_state(&caller, state);
    assert!(!state.watched_threads[&root].root_retracted);
    assert!(state.watched_threads[&root].retracted_messages.is_empty());
    assert!(
        state.watched_threads[&root]
            .known_active_messages
            .is_empty()
    );

    // A later mention emits only the new message, never a stale Restore of the old baseline root.
    let mention_id = ev_id(now + 4_000, 5);
    events.push(msg_ev(
        mention_id,
        (replica, "carol"),
        vec![restore_id],
        root,
        "cc @bob",
        None,
        MessageAwaitDelta::default(),
    ));
    let resumed = step_monotonic(&replay_slice(replica, &events), &caller, &mut state, now);
    assert!(matches!(
        resumed.as_slice(),
        [WatchEvent {
            payload: WatchEventPayload::Message { msg_uid, .. },
            ..
        }] if *msg_uid == mention_id
    ));
}

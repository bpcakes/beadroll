use super::tests_mine::{
    replay_slice, retract_op, roundtrip_watch_state, seed_mine_from_cursor, step_mine_stream,
};
use super::tests_mine_history::deliver_cursor;
use super::*;
use crate::board::fixtures::{ev_id, msg_ev, open_ev, rep};
use crate::board::{
    ActorMeta, AwaitAnswerKind, BoardEvent, BoardOp, ClearAwaiting, InboxScope, MessageAwaitDelta,
    RetractState, ThreadAwaitDelta,
};

#[test]
fn personal_watch_fresh_seed_ignores_undelivered_permanently_cleared_standalone_ask() {
    let caller = BoardCaller::by_handle("alice").unwrap();
    let replica = rep("77777777");
    let now = 1_750_000_000_000;
    let (root, ask_id, clear_id, reply_id) =
        (ev_id(now, 1), ev_id(now, 2), ev_id(now, 3), ev_id(now, 4));
    let mut events = vec![
        open_ev(
            root,
            (replica, "bob"),
            vec![],
            "random",
            "Chatter",
            "fyi",
            &[],
        ),
        BoardEvent {
            id: ask_id,
            replica,
            deps: vec![root],
            actor: ActorMeta::named("bob"),
            op: BoardOp::ThreadAwait {
                thread_uid: root,
                delta: ThreadAwaitDelta {
                    await_add: vec!["alice".to_owned()],
                    ..ThreadAwaitDelta::default()
                },
            },
        },
        BoardEvent {
            id: clear_id,
            replica,
            deps: vec![ask_id],
            actor: ActorMeta::named("bob"),
            op: BoardOp::ThreadAwait {
                thread_uid: root,
                delta: ThreadAwaitDelta {
                    await_clear: ClearAwaiting::Clear,
                    ..ThreadAwaitDelta::default()
                },
            },
        },
        msg_ev(
            reply_id,
            (replica, "bob"),
            vec![clear_id],
            root,
            "Never mind, settled",
            None,
            MessageAwaitDelta::default(),
        ),
    ];

    // Alice reads the unfiltered inbox after the standalone ask was permanently cleared; cursor
    // compaction drops the retired ask from deferred_unknown while covering it by thread frontier.
    let initial_proj = replay_slice(replica, &events);
    let cursor = deliver_cursor(&initial_proj, &caller, InboxScope::All, 2, now);
    assert!(cursor.threads[&root].deferred_unknown.is_empty());

    // Retracting reply_id before starting a fresh personal watch must not treat this unrelated
    // thread as retracted personal history.
    let retract_id = ev_id(now, 5);
    events.push(retract_op(
        retract_id,
        (replica, "bob"),
        reply_id,
        reply_id,
        RetractState::Retracted,
    ));
    let seeded = seed_mine_from_cursor(&replay_slice(replica, &events), &caller, cursor, now);
    assert!(!seeded.watched_threads.contains_key(&root));
    let mut state = roundtrip_watch_state(&caller, seeded);

    events.push(retract_op(
        ev_id(now, 6),
        (replica, "bob"),
        retract_id,
        reply_id,
        RetractState::Active,
    ));
    assert!(step_mine_stream(&replay_slice(replica, &events), &caller, &mut state, now).is_empty());
}

#[test]
fn personal_watch_fresh_seed_preserves_auto_return_after_earlier_cleared_ask() {
    let session_b = BoardCaller::by_session("claude", "sess-b", "claude-proj").unwrap();
    let replica = rep("78787878");
    let now = 1_750_000_000_000;
    let (root, clear_dave, ask_bob, bob_answer) =
        (ev_id(now, 1), ev_id(now, 2), ev_id(now, 3), ev_id(now, 4));
    let session_a_actor = ActorMeta {
        name: "claude-proj".to_owned(),
        agent: Some("claude".to_owned()),
        thread: Some("sess-a".to_owned()),
        project: Some("proj".to_owned()),
    };

    let mut events = vec![
        BoardEvent {
            id: root,
            replica,
            deps: vec![],
            actor: session_a_actor.clone(),
            op: BoardOp::ThreadOpen {
                channel: "eng".to_owned(),
                body: "Checking with Dave first".to_owned(),
                kind: "question".to_owned(),
                awaiting: vec!["dave".to_owned()],
            },
        },
        BoardEvent {
            id: clear_dave,
            replica,
            deps: vec![root],
            actor: session_a_actor.clone(),
            op: BoardOp::ThreadAwait {
                thread_uid: root,
                delta: ThreadAwaitDelta {
                    await_clear: ClearAwaiting::Clear,
                    ..ThreadAwaitDelta::default()
                },
            },
        },
        BoardEvent {
            id: ask_bob,
            replica,
            deps: vec![clear_dave],
            actor: session_a_actor,
            op: BoardOp::MessageAdd {
                thread_uid: root,
                body: "Handing to Bob".to_owned(),
                reply_to: Some(root),
                await_delta: MessageAwaitDelta {
                    await_add: vec!["bob".to_owned()],
                    ..MessageAwaitDelta::default()
                },
            },
        },
        msg_ev(
            bob_answer,
            (replica, "bob"),
            vec![ask_bob],
            root,
            "Looks good to ship",
            Some(ask_bob),
            MessageAwaitDelta {
                await_answer: Some(AwaitAnswerKind::Explicit),
                ..MessageAwaitDelta::default()
            },
        ),
    ];

    // Session B reads the thread while Bob's answer makes the auto-return actionable.
    let initial_proj = replay_slice(replica, &events);
    let cursor = deliver_cursor(&initial_proj, &session_b, InboxScope::Mine, 3, now);

    // Bob retracts his answer before Session B starts a fresh personal watch; keeping clear_dave
    // prevents Dave's retired ask from masking the historical auto-return to claude-proj.
    let retract_id = ev_id(now, 5);
    events.push(retract_op(
        retract_id,
        (replica, "bob"),
        bob_answer,
        bob_answer,
        RetractState::Retracted,
    ));
    let seeded = seed_mine_from_cursor(&replay_slice(replica, &events), &session_b, cursor, now);
    assert!(seeded.watched_threads.contains_key(&root));
    let mut state = roundtrip_watch_state(&session_b, seeded);

    events.push(retract_op(
        ev_id(now, 6),
        (replica, "bob"),
        retract_id,
        bob_answer,
        RetractState::Active,
    ));
    let emitted = step_mine_stream(&replay_slice(replica, &events), &session_b, &mut state, now);
    assert!(emitted.iter().any(|ev| matches!(
        ev.payload,
        WatchEventPayload::Restore { msg_uid, .. } if msg_uid == bob_answer
    )));
}

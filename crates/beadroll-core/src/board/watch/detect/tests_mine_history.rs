use super::tests_mine::{
    replay_slice, retract_op, roundtrip_watch_state, seed_mine_from_cursor, step_mine_stream,
};
use super::*;
use crate::board::fixtures::{ev_id, msg_ev, open_ev, rep};
use crate::board::{
    ActorMeta, BoardCursor, BoardEvent, BoardOp, ClearAwaiting, InboxOptions, InboxScope,
    MessageAwaitDelta, RetractState, ThreadAwaitDelta, plan_board_inbox_scoped,
};

pub(super) fn deliver_cursor(
    proj: &BoardProjection,
    caller: &BoardCaller,
    scope: InboxScope,
    expected: usize,
    now: u64,
) -> BoardCursor {
    let mut cursor = BoardCursor::empty(caller, now);
    let plan = plan_board_inbox_scoped(
        "main",
        proj,
        &cursor,
        caller,
        None,
        scope,
        InboxOptions::default(),
    );
    assert_eq!(plan.items.len(), expected);
    cursor.apply_delivery_delta(proj, caller, &plan.deltas["main"], now);
    cursor
}

pub(super) fn step_monotonic(
    proj: &BoardProjection,
    caller: &BoardCaller,
    state: &mut BoardWatchState,
    now: u64,
) -> Vec<WatchEvent> {
    let batch = collect_board_events(
        &CollectBoardInput {
            alias: "main",
            prefix: "msg",
            projection: proj,
            caller,
            current_project: None,
            filter: &WaitFilter::InboxMine,
            stream_mode: StreamMode::Stream,
        },
        state,
        || Ok::<_, ()>(()),
    )
    .unwrap();
    for (tid, thread_state) in batch.silent_tracks {
        state.watched_threads.entry(tid).or_insert(thread_state);
    }
    for (tid, items) in &batch.owned_active_sync {
        apply_owned_active_sync_monotonic(state, proj, *tid, items);
    }
    apply_watch_advances_monotonic(state, proj, caller, &batch.silent_advances, now);
    let advances: Vec<WatchAdvance> = batch.events.iter().map(|ev| ev.advance.clone()).collect();
    apply_watch_advances_monotonic(state, proj, caller, &advances, now);
    batch.events
}

#[test]
fn personal_watch_fresh_seed_retains_active_ask_under_retracted_root_and_skips_cleared_asks() {
    let caller = BoardCaller::by_handle("bob").unwrap();
    let replica = rep("72727272");
    let now = 1_750_000_000_000;

    // Thread 1: active standalone ask remains live under a retracted delivered root -> seeded.
    let (t1_root, t1_ask, t1_retract) = (ev_id(now, 1), ev_id(now, 2), ev_id(now, 3));
    // Thread 2: ask was cleared before a fresh watch starts -> not reconstructed from cursor.
    let (t2_root, t2_clear, t2_retract) = (ev_id(now, 4), ev_id(now, 5), ev_id(now, 6));
    let mut events = vec![
        open_ev(
            t1_root,
            (replica, "alice"),
            vec![],
            "ops",
            "Check t1?",
            "question",
            &[],
        ),
        BoardEvent {
            id: t1_ask,
            replica,
            deps: vec![t1_root],
            actor: ActorMeta::named("alice"),
            op: BoardOp::ThreadAwait {
                thread_uid: t1_root,
                delta: ThreadAwaitDelta {
                    await_add: vec!["bob".to_owned()],
                    ..ThreadAwaitDelta::default()
                },
            },
        },
        open_ev(
            t2_root,
            (replica, "alice"),
            vec![],
            "ops",
            "Check t2?",
            "question",
            &["bob"],
        ),
    ];
    let cursor = deliver_cursor(
        &replay_slice(replica, &events),
        &caller,
        InboxScope::Mine,
        3,
        now,
    );

    events.extend([
        retract_op(
            t1_retract,
            (replica, "alice"),
            t1_ask,
            t1_root,
            RetractState::Retracted,
        ),
        BoardEvent {
            id: t2_clear,
            replica,
            deps: vec![t2_root],
            actor: ActorMeta::named("alice"),
            op: BoardOp::ThreadAwait {
                thread_uid: t2_root,
                delta: ThreadAwaitDelta {
                    await_clear: ClearAwaiting::Clear,
                    ..ThreadAwaitDelta::default()
                },
            },
        },
        retract_op(
            t2_retract,
            (replica, "alice"),
            t2_clear,
            t2_root,
            RetractState::Retracted,
        ),
    ]);
    let seeded = seed_mine_from_cursor(&replay_slice(replica, &events), &caller, cursor, now);
    assert!(seeded.watched_threads.contains_key(&t1_root));
    assert!(!seeded.watched_threads.contains_key(&t2_root));
    let mut state = roundtrip_watch_state(&caller, seeded);

    events.extend([
        retract_op(
            ev_id(now, 7),
            (replica, "alice"),
            t1_retract,
            t1_root,
            RetractState::Active,
        ),
        retract_op(
            ev_id(now, 8),
            (replica, "alice"),
            t2_retract,
            t2_root,
            RetractState::Active,
        ),
    ]);
    let emitted = step_mine_stream(&replay_slice(replica, &events), &caller, &mut state, now);
    assert!(emitted.iter().any(|ev| matches!(
        ev.payload,
        WatchEventPayload::Restore { msg_uid, .. } if msg_uid == t1_root
    )));
    assert!(!emitted.iter().any(|ev| ev.thread_uid == t2_root));
}

#[test]
fn personal_watch_fresh_seed_ignores_undelivered_cleared_standalone_ask() {
    let caller = BoardCaller::by_handle("alice").unwrap();
    let replica = rep("76767676");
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
    let cursor = deliver_cursor(
        &replay_slice(replica, &events),
        &caller,
        InboxScope::All,
        2,
        now,
    );
    assert!(cursor.threads[&root].deferred_unknown.is_empty());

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
fn personal_watch_fresh_seed_ignores_undelivered_retracted_ask_reply() {
    let caller = BoardCaller::by_handle("alice").unwrap();
    let replica = rep("77777777");
    let now = 1_750_000_000_000;
    let (root, ask_reply, retract_ask, retract_root) =
        (ev_id(now, 1), ev_id(now, 2), ev_id(now, 3), ev_id(now, 4));
    let mut events = vec![open_ev(
        root,
        (replica, "bob"),
        vec![],
        "random",
        "Unrelated chatter",
        "fyi",
        &[],
    )];
    let cursor = deliver_cursor(
        &replay_slice(replica, &events),
        &caller,
        InboxScope::All,
        1,
        now,
    );

    events.extend([
        msg_ev(
            ask_reply,
            (replica, "carol"),
            vec![root],
            root,
            "Never seen ask",
            None,
            MessageAwaitDelta {
                await_add: vec!["alice".to_owned()],
                ..MessageAwaitDelta::default()
            },
        ),
        retract_op(
            retract_ask,
            (replica, "carol"),
            ask_reply,
            ask_reply,
            RetractState::Retracted,
        ),
        retract_op(
            retract_root,
            (replica, "bob"),
            retract_ask,
            root,
            RetractState::Retracted,
        ),
    ]);
    let seeded = seed_mine_from_cursor(&replay_slice(replica, &events), &caller, cursor, now);
    assert!(!seeded.watched_threads.contains_key(&root));
    let mut state = roundtrip_watch_state(&caller, seeded);

    events.push(retract_op(
        ev_id(now, 5),
        (replica, "bob"),
        retract_root,
        root,
        RetractState::Active,
    ));
    assert!(step_mine_stream(&replay_slice(replica, &events), &caller, &mut state, now).is_empty());
}

fn alice_ask_reply(
    replica: crate::id::ReplicaId,
    id: EventId,
    dep: EventId,
    root: EventId,
    body: &str,
    clear: ClearAwaiting,
    ask: &[&str],
) -> BoardEvent {
    msg_ev(
        id,
        (replica, "alice"),
        vec![dep],
        root,
        body,
        None,
        MessageAwaitDelta {
            await_clear: clear,
            await_add: ask.iter().map(|s| (*s).to_owned()).collect(),
            ..MessageAwaitDelta::default()
        },
    )
}

#[test]
fn personal_watch_fresh_seed_retains_delivered_retracted_asks_until_actively_cleared() {
    let caller = BoardCaller::by_handle("bob").unwrap();
    let replica = rep("78787878");
    let now = 1_750_000_000_000;
    let open = |id, body, ask| open_ev(id, (replica, "alice"), vec![], "ops", body, "fyi", ask);
    let reply =
        |id, dep, root, clear, ask| alice_ask_reply(replica, id, dep, root, "ask", clear, ask);
    let ret = |id, dep, target, st| retract_op(id, (replica, "alice"), dep, target, st);

    let (t1_root, t1_ret) = (ev_id(now, 1), ev_id(now, 10));
    let (t2_root, t2_ask, t2_ret) = (ev_id(now, 2), ev_id(now, 3), ev_id(now, 11));
    let (t3_root, t3_ask, t3_ret) = (ev_id(now, 4), ev_id(now, 5), ev_id(now, 12));
    let (t4_root, t4_ask, t4_clear, t4_ret) =
        (ev_id(now, 6), ev_id(now, 7), ev_id(now, 8), ev_id(now, 13));
    let (t5_root, t5_clear, t5_ret_clear, t5_ret_root) = (
        ev_id(now, 14),
        ev_id(now, 15),
        ev_id(now, 16),
        ev_id(now, 17),
    );

    let mut events = vec![
        open(t1_root, "t1?", &["bob"]),
        open(t2_root, "t2", &[]),
        reply(t2_ask, t2_root, t2_root, ClearAwaiting::Keep, &["bob"]),
        open(t3_root, "t3", &["carol"]),
        reply(t3_ask, t3_root, t3_root, ClearAwaiting::Clear, &["bob"]),
        open(t4_root, "t4", &[]),
        reply(t4_ask, t4_root, t4_root, ClearAwaiting::Keep, &["bob"]),
        open(t5_root, "t5?", &["bob"]),
    ];
    let cursor = deliver_cursor(
        &replay_slice(replica, &events),
        &caller,
        InboxScope::Mine,
        8,
        now,
    );

    events.extend([
        reply(t4_clear, t4_ask, t4_root, ClearAwaiting::Clear, &[]),
        reply(t5_clear, t5_root, t5_root, ClearAwaiting::Clear, &[]),
        ret(t1_ret, t1_root, t1_root, RetractState::Retracted),
        ret(t2_ret, t2_ask, t2_ask, RetractState::Retracted),
        ret(t3_ret, t3_ask, t3_ask, RetractState::Retracted),
        ret(t4_ret, t4_clear, t4_ask, RetractState::Retracted),
        ret(t5_ret_clear, t5_clear, t5_clear, RetractState::Retracted),
        ret(t5_ret_root, t5_ret_clear, t5_root, RetractState::Retracted),
    ]);
    let seeded = seed_mine_from_cursor(&replay_slice(replica, &events), &caller, cursor, now);
    for tid in [t1_root, t2_root, t3_root, t5_root] {
        assert!(seeded.watched_threads.contains_key(&tid), "missing {tid}");
    }
    assert!(!seeded.watched_threads.contains_key(&t4_root));

    let mut state = roundtrip_watch_state(&caller, seeded);
    for (seq, (dep, target)) in [
        (t1_ret, t1_root),
        (t2_ret, t2_ask),
        (t3_ret, t3_ask),
        (t4_ret, t4_ask),
        (t5_ret_root, t5_root),
    ]
    .into_iter()
    .enumerate()
    {
        events.push(ret(
            ev_id(now, 20 + seq as u128),
            dep,
            target,
            RetractState::Active,
        ));
    }
    let emitted = step_mine_stream(&replay_slice(replica, &events), &caller, &mut state, now);
    let restored: Vec<EventId> = emitted
        .iter()
        .filter_map(|ev| match ev.payload {
            WatchEventPayload::Restore { msg_uid, .. } => Some(msg_uid),
            _ => None,
        })
        .collect();
    assert_eq!(restored, vec![t1_root, t2_ask, t3_ask, t5_root]);
    assert!(!emitted.iter().any(|ev| ev.thread_uid == t4_root));
}

use super::tests_mine::{
    replay_slice, retract_op, roundtrip_watch_state, seed_mine_from_cursor, seed_mine_state,
    step_mine_stream,
};
use super::*;
use crate::board::fixtures::{ev_id, msg_ev, open_ev, rep};
use crate::board::{
    ActorMeta, AwaitAnswerKind, BoardCursor, BoardEvent, BoardOp, ClearAwaiting, InboxOptions,
    InboxScope, MessageAwaitDelta, RetractState, ThreadAwaitDelta, ThreadStatus,
    plan_board_inbox_scoped,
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
fn personal_watch_fresh_seed_retains_delivered_request_after_standalone_clearance() {
    let caller = BoardCaller::by_handle("bob").unwrap();
    let replica = rep("72727272");
    let now = 1_750_000_000_000;
    let (root, clear_id, retract_id) = (ev_id(now, 1), ev_id(now, 2), ev_id(now, 3));
    let mut events = vec![open_ev(
        root,
        (replica, "alice"),
        vec![],
        "ops",
        "Check t1?",
        "question",
        &["bob"],
    )];
    let cursor = deliver_cursor(
        &replay_slice(replica, &events),
        &caller,
        InboxScope::Mine,
        1,
        now,
    );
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
    let seeded = seed_mine_from_cursor(&replay_slice(replica, &events), &caller, cursor, now);
    assert!(seeded.watched_threads.contains_key(&root));
    let mut state = roundtrip_watch_state(&caller, seeded);

    events.push(retract_op(
        ev_id(now, 4),
        (replica, "alice"),
        retract_id,
        root,
        RetractState::Active,
    ));
    let emitted = step_mine_stream(&replay_slice(replica, &events), &caller, &mut state, now);
    assert!(matches!(
        emitted.as_slice(),
        [WatchEvent {
            payload: WatchEventPayload::Restore { msg_uid, .. },
            ..
        }] if *msg_uid == root
    ));
}

#[test]
fn personal_watch_fresh_seed_retains_retracted_clear_reply() {
    let caller = BoardCaller::by_handle("bob").unwrap();
    let replica = rep("75757575");
    let now = 1_750_000_000_000;
    let (root, clear_reply, retract_reply, retract_root) =
        (ev_id(now, 4), ev_id(now, 5), ev_id(now, 6), ev_id(now, 7));

    let mut events = vec![
        open_ev(
            root,
            (replica, "alice"),
            vec![],
            "ops",
            "Check t2?",
            "question",
            &["bob"],
        ),
        msg_ev(
            clear_reply,
            (replica, "alice"),
            vec![root],
            root,
            "Never mind",
            None,
            MessageAwaitDelta {
                await_clear: ClearAwaiting::Clear,
                ..MessageAwaitDelta::default()
            },
        ),
    ];
    let cursor = deliver_cursor(
        &replay_slice(replica, &events),
        &caller,
        InboxScope::All,
        2,
        now,
    );

    events.extend([
        retract_op(
            retract_reply,
            (replica, "alice"),
            clear_reply,
            clear_reply,
            RetractState::Retracted,
        ),
        retract_op(
            retract_root,
            (replica, "alice"),
            retract_reply,
            root,
            RetractState::Retracted,
        ),
    ]);
    let seeded = seed_mine_from_cursor(&replay_slice(replica, &events), &caller, cursor, now);
    assert!(seeded.watched_threads.contains_key(&root));
    let mut state = roundtrip_watch_state(&caller, seeded);

    events.push(retract_op(
        ev_id(now, 12),
        (replica, "alice"),
        retract_root,
        root,
        RetractState::Active,
    ));
    let emitted = step_mine_stream(&replay_slice(replica, &events), &caller, &mut state, now);
    assert!(emitted.iter().any(|ev| matches!(
        ev.payload,
        WatchEventPayload::Restore { msg_uid, .. } if msg_uid == root
    )));
}

#[test]
fn personal_watch_fresh_seed_ignores_undelivered_retracted_ask_on_unrelated_thread() {
    let caller = BoardCaller::by_handle("bob").unwrap();
    let replica = rep("76767676");
    let now = 1_750_000_000_000;
    let (root, undelivered_ask, retract_ask, retract_root) =
        (ev_id(now, 8), ev_id(now, 9), ev_id(now, 10), ev_id(now, 11));

    let mut events = vec![open_ev(
        root,
        (replica, "alice"),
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
            undelivered_ask,
            (replica, "carol"),
            vec![root],
            root,
            "Never seen ask",
            None,
            MessageAwaitDelta {
                await_add: vec!["bob".to_owned()],
                ..MessageAwaitDelta::default()
            },
        ),
        retract_op(
            retract_ask,
            (replica, "carol"),
            undelivered_ask,
            undelivered_ask,
            RetractState::Retracted,
        ),
        retract_op(
            retract_root,
            (replica, "alice"),
            retract_ask,
            root,
            RetractState::Retracted,
        ),
    ]);
    let seeded = seed_mine_from_cursor(&replay_slice(replica, &events), &caller, cursor, now);
    assert!(!seeded.watched_threads.contains_key(&root));
    let mut state = roundtrip_watch_state(&caller, seeded);

    events.push(retract_op(
        ev_id(now, 13),
        (replica, "alice"),
        retract_root,
        root,
        RetractState::Active,
    ));
    assert!(step_mine_stream(&replay_slice(replica, &events), &caller, &mut state, now).is_empty());
}

#[test]
fn personal_watch_fresh_seed_ignores_retracted_mismatched_choice_answers() {
    let session_b = BoardCaller::by_session("claude", "sess-b", "claude-proj").unwrap();
    let replica = rep("73737373");
    let now = 1_750_000_000_000;
    let root = ev_id(now, 1);
    let bad_answer = ev_id(now, 2);

    let question_body = "Ship now?\n\nOptions:\n- `yes`: Ship\n- `no`: Hold";
    let bogus_choice = format!("Choice: yes \"Ship\"\n[bead choice v1 {}]", "0".repeat(64));
    let sibling_actor = ActorMeta {
        name: "claude-proj".to_owned(),
        agent: Some("claude".to_owned()),
        thread: Some("sess-a".to_owned()),
        project: Some("proj".to_owned()),
    };

    let mut events = vec![
        open_ev(
            root,
            (replica, "alice"),
            vec![],
            "release",
            question_body,
            "decision",
            &["claude-proj"],
        ),
        BoardEvent {
            id: bad_answer,
            replica,
            deps: vec![root],
            actor: sibling_actor,
            op: BoardOp::MessageAdd {
                thread_uid: root,
                body: bogus_choice,
                reply_to: Some(root),
                await_delta: MessageAwaitDelta {
                    await_answer: Some(AwaitAnswerKind::Explicit),
                    ..MessageAwaitDelta::default()
                },
            },
        },
    ];
    let proj_before = replay_slice(replica, &events);
    assert!(
        proj_before
            .mismatched_answers(proj_before.thread(root).unwrap())
            .contains(&bad_answer)
    );
    let cursor = deliver_cursor(&proj_before, &session_b, InboxScope::Mine, 2, now);

    let retract_ans = ev_id(now, 3);
    let retract_root = ev_id(now, 4);
    events.extend([
        retract_op(
            retract_ans,
            (replica, "claude-proj"),
            bad_answer,
            bad_answer,
            RetractState::Retracted,
        ),
        retract_op(
            retract_root,
            (replica, "alice"),
            retract_ans,
            root,
            RetractState::Retracted,
        ),
    ]);
    let seeded = seed_mine_from_cursor(&replay_slice(replica, &events), &session_b, cursor, now);
    assert!(seeded.watched_threads.contains_key(&root));
    let mut state = roundtrip_watch_state(&session_b, seeded);

    events.push(retract_op(
        ev_id(now, 5),
        (replica, "alice"),
        retract_root,
        root,
        RetractState::Active,
    ));
    let emitted = step_mine_stream(&replay_slice(replica, &events), &session_b, &mut state, now);
    assert!(emitted.iter().any(|ev| matches!(
        ev.payload,
        WatchEventPayload::Restore { msg_uid, .. } if msg_uid == root
    )));
}

#[test]
fn personal_watch_suppressed_state_changes_stay_silent_when_participation_resumes() {
    let caller = BoardCaller::by_handle("georg").unwrap();
    let replica = rep("74747474");
    let now = 1_750_000_000_000;
    let root = ev_id(now, 1);
    let georg_reply = ev_id(now, 2);
    let mut events = vec![
        open_ev(
            root,
            (replica, "alice"),
            vec![],
            "eng",
            "Thread root",
            "fyi",
            &[],
        ),
        msg_ev(
            georg_reply,
            (replica, "georg"),
            vec![root],
            root,
            "My note",
            None,
            MessageAwaitDelta::default(),
        ),
    ];

    let initial_proj = replay_slice(replica, &events);
    let mut state = seed_mine_state(&initial_proj, &caller, now);
    assert_eq!(
        step_monotonic(&initial_proj, &caller, &mut state, now).len(),
        1
    );

    // Retract Georg's reply so involvement ends.
    let retract_georg = ev_id(now, 3);
    events.push(retract_op(
        retract_georg,
        (replica, "georg"),
        georg_reply,
        georg_reply,
        RetractState::Retracted,
    ));
    assert_eq!(
        step_monotonic(&replay_slice(replica, &events), &caller, &mut state, now).len(),
        1
    );

    // While uninvolved, escalate, resolve, and add an unrelated awaiting handle.
    let esc_id = ev_id(now, 4);
    let res_id = ev_id(now, 5);
    events.extend([
        BoardEvent {
            id: esc_id,
            replica,
            deps: vec![retract_georg],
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
            actor: ActorMeta::named("alice"),
            op: BoardOp::ThreadStatus {
                thread_uid: root,
                status: ThreadStatus::Resolved,
                reason: Some("settled".to_owned()),
            },
        },
    ]);
    assert!(step_monotonic(&replay_slice(replica, &events), &caller, &mut state, now).is_empty());
    state = roundtrip_watch_state(&caller, state);

    // Restoring Georg's reply resumes participation without resurfacing the suppressed Escalate,
    // Status, or unrelated Await notifications.
    events.push(retract_op(
        ev_id(now, 6),
        (replica, "georg"),
        res_id,
        georg_reply,
        RetractState::Active,
    ));
    let resumed = step_monotonic(&replay_slice(replica, &events), &caller, &mut state, now);
    assert!(
        matches!(
            resumed.as_slice(),
            [WatchEvent {
                kind,
                status: ThreadStatus::Resolved,
                payload: WatchEventPayload::Restore { msg_uid, .. },
                ..
            }] if *msg_uid == georg_reply && kind == "blocker"
        ),
        "{resumed:?}"
    );
}

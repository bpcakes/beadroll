use super::*;
use crate::board::fixtures::{encode_all, ev_id, msg_ev, open_ev, rep};
use crate::board::{
    ActorMeta, BoardCursor, BoardEvent, BoardJournal, BoardOp, ClearAwaiting, InboxOptions,
    InboxScope, MessageAwaitDelta, RetractState, ThreadAwaitDelta, ThreadStatus, is_unseen_event,
    plan_board_inbox, plan_board_inbox_scoped,
};
use crate::id::ReplicaId;

fn replay_slice(replica: ReplicaId, slice: &[BoardEvent]) -> BoardProjection {
    let mut journal = BoardJournal::new();
    journal.add_segment(&encode_all(slice), replica, "seg");
    journal.replay()
}

fn seed_mine_state(proj: &BoardProjection, caller: &BoardCaller, now: u64) -> BoardWatchState {
    seed_board_watch_state(
        SeedBoardInput {
            key: BoardKey {
                store_id: "main".to_owned(),
                generation: "first".to_owned(),
            },
            projection: proj,
            caller,
            current_project: None,
            now_ms: now,
        },
        WatchBaseline::InboxScoped(BoardCursor::empty(caller, now), InboxScope::Mine),
    )
}

fn step_mine_stream(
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
    for ev in &batch.events {
        apply_watch_advance(state, proj, caller, &ev.advance, now);
    }
    batch.events
}

fn mine_watch_base_events(now: u64) -> ([EventId; 3], Vec<BoardEvent>) {
    let replica = rep("22222222");
    let noise_thread = ev_id(now, 1);
    let noise_reply = ev_id(now, 2);
    let noise_retract = ev_id(now, 3);
    let keep_reply = ev_id(now, 4);
    let own_thread = ev_id(now, 5);
    let events = vec![
        open_ev(
            noise_thread,
            (replica, "alice"),
            vec![],
            "repo/general",
            "project chatter",
            "fyi",
            &[],
        ),
        msg_ev(
            noise_reply,
            (replica, "bob"),
            vec![noise_thread],
            noise_thread,
            "retracted chatter",
            None,
            MessageAwaitDelta::default(),
        ),
        BoardEvent {
            id: noise_retract,
            replica,
            deps: vec![noise_reply],
            actor: ActorMeta::named("bob"),
            op: BoardOp::MessageRetract {
                message_uid: noise_reply,
                state: RetractState::Retracted,
                reason: None,
            },
        },
        msg_ev(
            keep_reply,
            (replica, "bob"),
            vec![noise_retract],
            noise_thread,
            "still uninvolved",
            None,
            MessageAwaitDelta::default(),
        ),
        open_ev(
            own_thread,
            (replica, "georg"),
            vec![],
            "other",
            "my thread",
            "question",
            &[],
        ),
    ];
    ([noise_thread, keep_reply, own_thread], events)
}

#[test]
fn inbox_mine_filter_ignores_uninvolved_chatter_and_delivers_context_when_mentioned() {
    let caller = BoardCaller::by_handle("georg").unwrap();
    let replica = rep("22222222");
    let now = 1_750_000_000_000;
    let ([noise_thread, keep_reply, own_thread], mut events) = mine_watch_base_events(now);
    let proj1 = replay_slice(replica, &events);
    let seeded = seed_board_watch_state(
        SeedBoardInput {
            key: BoardKey {
                store_id: "main".to_owned(),
                generation: "first".to_owned(),
            },
            projection: &proj1,
            caller: &caller,
            current_project: Some("repo"),
            now_ms: now,
        },
        WatchBaseline::InboxScoped(BoardCursor::empty(&caller, now), InboxScope::Mine),
    );
    assert!(seeded.watched_threads.contains_key(&own_thread));
    assert!(!seeded.watched_threads.contains_key(&noise_thread));

    let collect_for = |projection: &BoardProjection| {
        let input = CollectBoardInput {
            alias: "main",
            prefix: "msg",
            projection,
            caller: &caller,
            current_project: Some("repo"),
            filter: &WaitFilter::InboxMine,
            stream_mode: StreamMode::Stream,
        };
        collect_board_events(&input, &seeded, || Ok::<_, ()>(())).unwrap()
    };
    let collected1 = collect_for(&proj1);
    assert!(collected1.events.is_empty() && collected1.silent_tracks.is_empty());

    let resolve_noise = ev_id(now, 6);
    let resolve_own = ev_id(now, 7);
    for (id, dep, target) in [
        (resolve_noise, keep_reply, noise_thread),
        (resolve_own, own_thread, own_thread),
    ] {
        events.push(BoardEvent {
            id,
            replica,
            deps: vec![dep],
            actor: ActorMeta::named("alice"),
            op: BoardOp::ThreadStatus {
                thread_uid: target,
                status: ThreadStatus::Resolved,
                reason: None,
            },
        });
    }
    let collected2 = collect_for(&replay_slice(replica, &events));
    assert_eq!(collected2.events.len(), 1);
    assert_eq!(collected2.events[0].thread_uid, own_thread);

    let mention_georg = ev_id(now, 8);
    events.push(msg_ev(
        mention_georg,
        (replica, "carol"),
        vec![resolve_noise],
        noise_thread,
        "cc @georg please verify",
        None,
        MessageAwaitDelta::default(),
    ));
    let collected3 = collect_for(&replay_slice(replica, &events));
    let noise_msgs: Vec<EventId> = collected3
        .events
        .iter()
        .filter(|ev| ev.thread_uid == noise_thread)
        .filter_map(|ev| match &ev.payload {
            WatchEventPayload::Message { msg_uid, .. } => Some(*msg_uid),
            _ => None,
        })
        .collect();
    assert_eq!(noise_msgs, vec![noise_thread, keep_reply, mention_georg]);
}

#[test]
fn personal_watch_excludes_unrelated_threads_previously_read_in_unfiltered_inbox() {
    let caller = BoardCaller::by_handle("georg").unwrap();
    let replica = rep("33333333");
    let now = 1_750_000_000_000;
    let unrelated = ev_id(now, 1);
    let mut events = vec![open_ev(
        unrelated,
        (replica, "alice"),
        vec![],
        "general",
        "unrelated post",
        "fyi",
        &[],
    )];
    let proj1 = replay_slice(replica, &events);

    let mut cursor = BoardCursor::empty(&caller, now);
    let plan = plan_board_inbox(
        "main",
        &proj1,
        &cursor,
        &caller,
        None,
        InboxOptions::default(),
    );
    assert_eq!(plan.items.len(), 1);
    cursor.apply_delivery_delta(&proj1, &caller, &plan.deltas["main"], now);
    assert!(cursor.threads.contains_key(&unrelated));

    let seeded = seed_board_watch_state(
        SeedBoardInput {
            key: BoardKey {
                store_id: "main".to_owned(),
                generation: "first".to_owned(),
            },
            projection: &proj1,
            caller: &caller,
            current_project: None,
            now_ms: now,
        },
        WatchBaseline::InboxScoped(cursor, InboxScope::Mine),
    );
    assert!(!seeded.watched_threads.contains_key(&unrelated));

    events.push(BoardEvent {
        id: ev_id(now, 2),
        replica,
        deps: vec![unrelated],
        actor: ActorMeta::named("alice"),
        op: BoardOp::ThreadStatus {
            thread_uid: unrelated,
            status: ThreadStatus::Resolved,
            reason: None,
        },
    });
    let proj2 = replay_slice(replica, &events);
    let mut state = seeded;
    assert!(step_mine_stream(&proj2, &caller, &mut state, now).is_empty());
}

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
        events.push(BoardEvent {
            id,
            replica,
            deps: vec![dep],
            actor: ActorMeta::named("alice"),
            op: BoardOp::MessageRetract {
                message_uid: root,
                state: target_state,
                reason: None,
            },
        });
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

fn retract_op(
    id: EventId,
    (replica, actor_name): (ReplicaId, &str),
    dep: EventId,
    message_uid: EventId,
    state: RetractState,
) -> BoardEvent {
    BoardEvent {
        id,
        replica,
        deps: vec![dep],
        actor: ActorMeta::named(actor_name),
        op: BoardOp::MessageRetract {
            message_uid,
            state,
            reason: None,
        },
    }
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

    // Clearing Georg's ask emits the personal Await clearance once.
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

    // Subsequent escalation, non-caller await change, and resolution emit nothing to Georg.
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
    events.push(BoardEvent {
        id: ev_id(now, 5),
        replica,
        deps: vec![res_id],
        actor: ActorMeta::named("alice"),
        op: BoardOp::MessageRetract {
            message_uid: root,
            state: RetractState::Retracted,
            reason: None,
        },
    });
    let retracted = step_mine_stream(&replay_slice(replica, &events), &caller, &mut state, now);
    assert!(matches!(
        retracted.as_slice(),
        [WatchEvent {
            payload: WatchEventPayload::Retract { msg_uid, is_root: true, .. },
            ..
        }] if *msg_uid == root
    ));
}

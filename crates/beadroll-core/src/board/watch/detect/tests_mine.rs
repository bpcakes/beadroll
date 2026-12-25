use std::collections::BTreeMap;

use super::*;
use crate::board::fixtures::{encode_all, ev_id, msg_ev, open_ev, rep};
use crate::board::watch::{
    WAIT_CURSOR_VERSION, WaitCursorFile, decode_wait_cursor_file, encode_wait_cursor_file,
};
use crate::board::{
    ActorMeta, BoardCursor, BoardEvent, BoardJournal, BoardOp, InboxOptions, InboxScope,
    MessageAwaitDelta, RetractState, ThreadAwaitDelta, ThreadStatus, plan_board_inbox,
    plan_board_inbox_scoped,
};
use crate::id::ReplicaId;

pub(super) fn replay_slice(replica: ReplicaId, slice: &[BoardEvent]) -> BoardProjection {
    let mut journal = BoardJournal::new();
    journal.add_segment(&encode_all(slice), replica, "seg");
    journal.replay()
}

pub(super) fn seed_mine_state(
    proj: &BoardProjection,
    caller: &BoardCaller,
    now: u64,
) -> BoardWatchState {
    seed_mine_from_cursor(proj, caller, BoardCursor::empty(caller, now), now)
}

pub(super) fn seed_mine_from_cursor(
    proj: &BoardProjection,
    caller: &BoardCaller,
    cursor: BoardCursor,
    now: u64,
) -> BoardWatchState {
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
        WatchBaseline::InboxScoped(cursor, InboxScope::Mine),
    )
}

pub(super) fn roundtrip_watch_state(
    caller: &BoardCaller,
    state: BoardWatchState,
) -> BoardWatchState {
    let key = state.key.clone();
    let file = WaitCursorFile {
        version: WAIT_CURSOR_VERSION,
        caller_binding: caller.key().to_owned(),
        filter: WaitFilter::InboxMine,
        boards: BTreeMap::from([(key.clone(), state)]),
    };
    let (_, bytes) = encode_wait_cursor_file(file).unwrap();
    decode_wait_cursor_file(&bytes)
        .unwrap()
        .boards
        .remove(&key)
        .unwrap()
}

pub(super) fn step_mine_stream(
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
        apply_owned_active_sync_in_memory(state, proj, *tid, items);
    }
    for advance in &batch.silent_advances {
        apply_watch_advance(state, proj, caller, advance, now);
    }
    for ev in &batch.events {
        apply_watch_advance(state, proj, caller, &ev.advance, now);
    }
    batch.events
}

pub(super) fn retract_op(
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
        retract_op(
            noise_retract,
            (replica, "bob"),
            noise_reply,
            noise_reply,
            RetractState::Retracted,
        ),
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
    let retract_unrelated = ev_id(now, 2);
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

    // Even if retracted before seeding and restored later, a never-personal thread is excluded.
    events.push(retract_op(
        retract_unrelated,
        (replica, "alice"),
        unrelated,
        unrelated,
        RetractState::Retracted,
    ));
    let mut state = seed_mine_from_cursor(&replay_slice(replica, &events), &caller, cursor, now);
    assert!(!state.watched_threads.contains_key(&unrelated));

    events.extend([
        retract_op(
            ev_id(now, 3),
            (replica, "alice"),
            retract_unrelated,
            unrelated,
            RetractState::Active,
        ),
        BoardEvent {
            id: ev_id(now, 4),
            replica,
            deps: vec![ev_id(now, 3)],
            actor: ActorMeta::named("alice"),
            op: BoardOp::ThreadStatus {
                thread_uid: unrelated,
                status: ThreadStatus::Resolved,
                reason: None,
            },
        },
    ]);
    assert!(step_mine_stream(&replay_slice(replica, &events), &caller, &mut state, now).is_empty());
}

fn read_mine_cursor(
    proj: &BoardProjection,
    caller: &BoardCaller,
    expected_items: usize,
    now: u64,
) -> BoardCursor {
    let mut cursor = BoardCursor::empty(caller, now);
    let plan = plan_board_inbox_scoped(
        "main",
        proj,
        &cursor,
        caller,
        None,
        InboxScope::Mine,
        InboxOptions::default(),
    );
    assert_eq!(plan.items.len(), expected_items);
    cursor.apply_delivery_delta(proj, caller, &plan.deltas["main"], now);
    cursor
}

fn escalate_and_resolve(
    replica: ReplicaId,
    thread_uid: EventId,
    after: EventId,
    esc_id: EventId,
    res_id: EventId,
) -> [BoardEvent; 2] {
    [
        BoardEvent {
            id: esc_id,
            replica,
            deps: vec![after],
            actor: ActorMeta::named("alice"),
            op: BoardOp::ThreadAwait {
                thread_uid,
                delta: ThreadAwaitDelta {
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
                thread_uid,
                status: ThreadStatus::Resolved,
                reason: None,
            },
        },
    ]
}

#[test]
fn personal_watch_seeded_during_initial_retraction_emits_restore_without_unrelated_noise() {
    let caller = BoardCaller::by_handle("georg").unwrap();
    let replica = rep("34343434");
    let now = 1_750_000_000_000;
    let direct_root = ev_id(now, 1);
    let context_root = ev_id(now, 2);
    let mention_reply = ev_id(now, 3);
    let mut events = vec![
        open_ev(
            direct_root,
            (replica, "alice"),
            vec![],
            "eng",
            "hey @georg check this",
            "fyi",
            &[],
        ),
        open_ev(
            context_root,
            (replica, "alice"),
            vec![],
            "eng",
            "ordinary root",
            "fyi",
            &[],
        ),
        msg_ev(
            mention_reply,
            (replica, "carol"),
            vec![context_root],
            context_root,
            "ping @georg",
            None,
            MessageAwaitDelta::default(),
        ),
    ];
    let cursor = read_mine_cursor(&replay_slice(replica, &events), &caller, 3, now);

    let (retract_direct, retract_reply) = (ev_id(now, 4), ev_id(now, 5));
    for (id, actor, target) in [
        (retract_direct, "alice", direct_root),
        (retract_reply, "carol", mention_reply),
    ] {
        events.push(retract_op(
            id,
            (replica, actor),
            target,
            target,
            RetractState::Retracted,
        ));
    }
    let seeded = seed_mine_from_cursor(&replay_slice(replica, &events), &caller, cursor, now);
    let mut state = roundtrip_watch_state(&caller, seeded);

    // Unrelated escalation and resolution while mention_reply stays retracted stay silent and
    // do not resurface when involvement resumes.
    let (esc_id, res_id) = (ev_id(now, 6), ev_id(now, 7));
    events.extend(escalate_and_resolve(
        replica,
        context_root,
        retract_reply,
        esc_id,
        res_id,
    ));
    assert!(step_mine_stream(&replay_slice(replica, &events), &caller, &mut state, now).is_empty());
    state = roundtrip_watch_state(&caller, state);

    for (id, actor, dep, target) in [
        (ev_id(now, 8), "alice", retract_direct, direct_root),
        (ev_id(now, 9), "carol", res_id, mention_reply),
    ] {
        events.push(retract_op(
            id,
            (replica, actor),
            dep,
            target,
            RetractState::Active,
        ));
    }
    let emitted = step_mine_stream(&replay_slice(replica, &events), &caller, &mut state, now);
    let restored: Vec<EventId> = emitted
        .iter()
        .map(|ev| match &ev.payload {
            WatchEventPayload::Restore { msg_uid, .. } => *msg_uid,
            other => panic!("unexpected non-restore event after quiet period: {other:?}"),
        })
        .collect();
    assert_eq!(restored, vec![direct_root, mention_reply]);
}

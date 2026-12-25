use std::collections::BTreeMap;

use super::*;
use crate::board::fixtures::{encode_all, ev_id, open_ev, rep};
use crate::board::{ActorMeta, BoardCursor, BoardEvent, BoardJournal, BoardOp, ThreadAwaitDelta};

#[test]
fn first_compound_ask_records_each_receipt_only_when_advanced() {
    let caller = BoardCaller::by_handle("georg").unwrap();
    let replica = rep("11111111");
    let now = 1_750_000_000_000;
    let thread = ev_id(now, 1);
    let op_id = ev_id(now, 2);
    let mut journal = BoardJournal::new();
    journal.add_segment(
        &encode_all(&[
            open_ev(
                thread,
                (replica, "georg"),
                vec![],
                "eng",
                "request",
                "question",
                &[],
            ),
            BoardEvent {
                id: op_id,
                replica,
                deps: vec![thread],
                actor: ActorMeta::named("alice"),
                op: BoardOp::ThreadAwait {
                    thread_uid: thread,
                    delta: ThreadAwaitDelta {
                        await_add: vec!["georg".to_owned()],
                        kind: Some("blocker".to_owned()),
                        ..ThreadAwaitDelta::default()
                    },
                },
            },
        ]),
        replica,
        "seg",
    );
    let projection = journal.replay();
    let mut state = BoardWatchState {
        key: BoardKey {
            store_id: "main".to_owned(),
            generation: "first".to_owned(),
        },
        caller_key: caller.key().to_owned(),
        cursor: BoardCursor::empty(&caller, now),
        watched_threads: BTreeMap::new(),
    };
    let input = CollectBoardInput {
        alias: "main",
        prefix: "msg",
        projection: &projection,
        caller: &caller,
        current_project: None,
        filter: &WaitFilter::Inbox,
        stream_mode: StreamMode::Stream,
    };
    let result = collect_board_events(&input, &state, || Ok::<_, ()>(())).unwrap();
    let [escalate, ask] = result.events.as_slice() else {
        panic!("expected escalation followed by ask")
    };
    let WatchAdvance::Escalate {
        initial_thread_state: Some(seed),
        ..
    } = &escalate.advance
    else {
        panic!("missing initial thread visibility")
    };
    assert!(seed.delivered_escalate_ops.is_empty());
    assert!(!seed.awaiting.caller_actionable);
    let WatchAdvance::Await {
        op_delivery: Some((delivered, digest)),
        initial_thread_state: None,
        ..
    } = &ask.advance
    else {
        panic!("expected the ask to deliver the operation without reseeding")
    };
    assert_eq!(*delivered, op_id);
    assert_eq!(Some(*digest), projection.ancestry().ancestry_digest(op_id));

    let mut existing = state.clone();
    existing.watched_threads.insert(thread, seed.clone());
    let mut persisted = state.clone();
    for event in [escalate, ask] {
        let line = &event.advance;
        apply_watch_advance(&mut state, &projection, &caller, line, now);
        for pending in [&mut existing, &mut persisted] {
            apply_watch_advances_monotonic(
                pending,
                &projection,
                &caller,
                std::slice::from_ref(line),
                now,
            );
            assert_eq!(pending, &state);
        }
        let current = &state.watched_threads[&thread];
        let first = matches!(line, WatchAdvance::Escalate { .. });
        assert_eq!(current.delivered_escalate_ops.contains_key(&op_id), first);
        assert_eq!(current.awaiting.caller_actionable, !first);
    }
}

fn mine_watch_base_events(now: u64) -> ([EventId; 3], Vec<BoardEvent>) {
    use crate::board::fixtures::msg_ev;
    use crate::board::{MessageAwaitDelta, RetractState};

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
    use crate::board::fixtures::msg_ev;
    use crate::board::{InboxScope, MessageAwaitDelta, ThreadStatus};

    let caller = BoardCaller::by_handle("georg").unwrap();
    let replica = rep("22222222");
    let now = 1_750_000_000_000;
    let ([noise_thread, keep_reply, own_thread], mut events) = mine_watch_base_events(now);
    let replay_events = |slice: &[BoardEvent]| {
        let mut journal = BoardJournal::new();
        journal.add_segment(&encode_all(slice), replica, "seg");
        journal.replay()
    };
    let proj1 = replay_events(&events);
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
    let collected2 = collect_for(&replay_events(&events));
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
    let collected3 = collect_for(&replay_events(&events));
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
    use crate::board::{InboxOptions, InboxScope, ThreadStatus, plan_board_inbox};

    let caller = BoardCaller::by_handle("georg").unwrap();
    let replica = rep("33333333");
    let now = 1_750_000_000_000;
    let unrelated = ev_id(now, 1);
    let events = vec![open_ev(
        unrelated,
        (replica, "alice"),
        vec![],
        "general",
        "unrelated post",
        "fyi",
        &[],
    )];
    let mut journal = BoardJournal::new();
    journal.add_segment(&encode_all(&events), replica, "seg1");
    let proj1 = journal.replay();

    // Georg reads Alice's unrelated post via the unfiltered inbox so cursor.threads records it.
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

    let mut phase2 = events;
    phase2.push(BoardEvent {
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
    let mut journal2 = BoardJournal::new();
    journal2.add_segment(&encode_all(&phase2), replica, "seg2");
    let proj2 = journal2.replay();
    let collected = collect_board_events(
        &CollectBoardInput {
            alias: "main",
            prefix: "msg",
            projection: &proj2,
            caller: &caller,
            current_project: None,
            filter: &WaitFilter::InboxMine,
            stream_mode: StreamMode::Stream,
        },
        &seeded,
        || Ok::<_, ()>(()),
    )
    .unwrap();
    assert!(collected.events.is_empty());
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

#[test]
fn personal_watch_restores_retracted_context_root_without_new_personal_message() {
    use crate::board::fixtures::msg_ev;
    use crate::board::{InboxScope, MessageAwaitDelta, RetractState};

    let caller = BoardCaller::by_handle("georg").unwrap();
    let replica = rep("44444444");
    let now = 1_750_000_000_000;
    let root = ev_id(now, 1);
    let mention = ev_id(now, 2);
    let replay_slice = |slice: &[BoardEvent]| {
        let mut journal = BoardJournal::new();
        journal.add_segment(&encode_all(slice), replica, "seg");
        journal.replay()
    };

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
    let proj1 = replay_slice(&events);
    let mut state = seed_board_watch_state(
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
        WatchBaseline::InboxScoped(BoardCursor::empty(&caller, now), InboxScope::Mine),
    );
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
        let emitted = step_mine_stream(&replay_slice(&events), &caller, &mut state, now);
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

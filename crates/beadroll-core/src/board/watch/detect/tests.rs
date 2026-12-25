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

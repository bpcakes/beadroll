use super::tests_mine::{replay_slice, retract_op, roundtrip_watch_state, seed_mine_state};
use super::tests_mine_history::step_monotonic;
use super::*;
use crate::board::fixtures::{ev_id, msg_ev, open_ev, rep};
use crate::board::{
    ActorMeta, BoardEvent, BoardOp, MessageAwaitDelta, RetractState, ThreadAwaitDelta, ThreadStatus,
};

fn escalate_op(
    id: EventId,
    replica: crate::id::ReplicaId,
    dep: EventId,
    thread_uid: EventId,
    kind: &str,
) -> BoardEvent {
    BoardEvent {
        id,
        replica,
        deps: vec![dep],
        actor: ActorMeta::named("alice"),
        op: BoardOp::ThreadAwait {
            thread_uid,
            delta: ThreadAwaitDelta {
                kind: Some(kind.to_owned()),
                ..ThreadAwaitDelta::default()
            },
        },
    }
}

#[test]
fn personal_watch_suppressed_state_changes_stay_silent_when_participation_resumes() {
    let caller = BoardCaller::by_handle("georg").unwrap();
    let replica = rep("74747474");
    let now = 1_750_000_000_000;
    let (root, georg_reply) = (ev_id(now, 1), ev_id(now, 2));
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

    let (esc_id, res_id) = (ev_id(now, 4), ev_id(now, 5));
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

#[test]
fn personal_watch_coalesces_concurrent_ended_escalations_into_one_silent_advance() {
    let caller = BoardCaller::by_handle("bob").unwrap();
    let replica = rep("84848484");
    let now = 1_750_000_000_000;
    let (root, bob_reply, ret_bob) = (ev_id(now, 1), ev_id(now, 2), ev_id(now, 3));
    let mut events = vec![
        open_ev(root, (replica, "alice"), vec![], "ops", "root", "fyi", &[]),
        msg_ev(
            bob_reply,
            (replica, "bob"),
            vec![root],
            root,
            "joined",
            None,
            MessageAwaitDelta::default(),
        ),
    ];
    let mut state = seed_mine_state(&replay_slice(replica, &events), &caller, now);
    assert_eq!(
        step_monotonic(&replay_slice(replica, &events), &caller, &mut state, now).len(),
        1
    );
    events.push(retract_op(
        ret_bob,
        (replica, "bob"),
        bob_reply,
        bob_reply,
        RetractState::Retracted,
    ));
    assert_eq!(
        step_monotonic(&replay_slice(replica, &events), &caller, &mut state, now).len(),
        1
    );

    let head_ids: Vec<EventId> = (0_u32..64)
        .map(|i| ev_id(now + u64::from(i) + 1, u128::from(10 + i)))
        .collect();
    for &head in &head_ids {
        events.push(escalate_op(head, replica, ret_bob, root, "blocker"));
    }
    let proj = replay_slice(replica, &events);
    let batch = collect_board_events(
        &CollectBoardInput {
            alias: "main",
            prefix: "msg",
            projection: &proj,
            caller: &caller,
            current_project: None,
            filter: &WaitFilter::InboxMine,
            stream_mode: StreamMode::Stream,
        },
        &state,
        || Ok::<_, ()>(()),
    )
    .unwrap();
    assert!(batch.events.is_empty());
    let escalate_advances: Vec<_> = batch
        .silent_advances
        .iter()
        .filter(|adv| matches!(adv, WatchAdvance::Escalate { .. }))
        .collect();
    assert_eq!(escalate_advances.len(), 1);
    assert!(batch.silent_advances.len() <= 2);
    apply_watch_advances_monotonic(&mut state, &proj, &caller, &batch.silent_advances, now);
    state = roundtrip_watch_state(&caller, state);
    assert_eq!(
        state.watched_threads[&root].delivered_escalate_ops.len(),
        64
    );

    // Resuming participation emits only Restore, not 64 bogus Escalate events.
    events.push(retract_op(
        ev_id(now + 200, 1),
        (replica, "bob"),
        ret_bob,
        bob_reply,
        RetractState::Active,
    ));
    let resumed = step_monotonic(&replay_slice(replica, &events), &caller, &mut state, now);
    assert!(matches!(
        resumed.as_slice(),
        [WatchEvent {
            payload: WatchEventPayload::Restore { msg_uid, .. },
            ..
        }] if *msg_uid == bob_reply
    ));

    // Replacing one escalation head's payload under the same EventId changes its digest and still
    // redelivers it.
    let replaced_id = head_ids[0];
    if let Some(ev) = events.iter_mut().find(|ev| ev.id == replaced_id) {
        *ev = escalate_op(replaced_id, replica, ret_bob, root, "decision");
    }
    let redelivered = step_monotonic(&replay_slice(replica, &events), &caller, &mut state, now);
    assert!(
        redelivered.iter().any(|ev| matches!(
            ev.payload,
            WatchEventPayload::Escalate {
                op_uid: Some(uid),
                ..
            } if uid == replaced_id
        )),
        "{redelivered:?}"
    );
}

#[test]
fn personal_watch_suppresses_preexisting_escalations_when_participation_begins_or_resumes() {
    let caller = BoardCaller::by_handle("bob").unwrap();
    let replica = rep("85858585");
    let now = 1_750_000_000_000;

    // Case 1: Fresh seed after Bob's reply was retracted and Alice escalated.
    let (t1_root, t1_bob, t1_ret, t1_esc) =
        (ev_id(now, 1), ev_id(now, 2), ev_id(now, 3), ev_id(now, 4));
    let mut events = vec![
        open_ev(t1_root, (replica, "alice"), vec![], "ops", "t1", "fyi", &[]),
        msg_ev(
            t1_bob,
            (replica, "bob"),
            vec![t1_root],
            t1_root,
            "my reply",
            None,
            MessageAwaitDelta::default(),
        ),
        retract_op(
            t1_ret,
            (replica, "bob"),
            t1_bob,
            t1_bob,
            RetractState::Retracted,
        ),
        escalate_op(t1_esc, replica, t1_ret, t1_root, "blocker"),
    ];
    let mut state = roundtrip_watch_state(
        &caller,
        seed_mine_state(&replay_slice(replica, &events), &caller, now),
    );
    events.push(retract_op(
        ev_id(now, 5),
        (replica, "bob"),
        t1_esc,
        t1_bob,
        RetractState::Active,
    ));
    let t1_resumed = step_monotonic(&replay_slice(replica, &events), &caller, &mut state, now);
    assert!(
        !t1_resumed
            .iter()
            .any(|ev| matches!(ev.payload, WatchEventPayload::Escalate { .. })),
        "must not emit bogus blocker->blocker escalate: {t1_resumed:?}"
    );

    // Case 2: Thread enters via mention concurrently with an unseen escalation (`take_initial`),
    // then Bob replies to begin participating.
    let (t2_root, t2_esc, t2_mention) = (ev_id(now, 10), ev_id(now, 11), ev_id(now, 12));
    events.extend([
        open_ev(t2_root, (replica, "alice"), vec![], "ops", "t2", "fyi", &[]),
        escalate_op(t2_esc, replica, t2_root, t2_root, "blocker"),
        msg_ev(
            t2_mention,
            (replica, "carol"),
            vec![t2_root],
            t2_root,
            "cc @bob",
            None,
            MessageAwaitDelta::default(),
        ),
    ]);
    let entered = step_monotonic(&replay_slice(replica, &events), &caller, &mut state, now);
    assert_eq!(entered.len(), 2);
    state = roundtrip_watch_state(&caller, state);

    events.push(msg_ev(
        ev_id(now, 13),
        (replica, "bob"),
        vec![t2_mention],
        t2_root,
        "on it",
        None,
        MessageAwaitDelta::default(),
    ));
    let after_reply = step_monotonic(&replay_slice(replica, &events), &caller, &mut state, now);
    assert!(
        after_reply.is_empty(),
        "joining participation must not emit bogus blocker->blocker escalate: {after_reply:?}"
    );
}

fn ended_participation_fixture(
    replica: crate::id::ReplicaId,
    caller: &BoardCaller,
    now: u64,
) -> (EventId, EventId, EventId, Vec<BoardEvent>, BoardWatchState) {
    let (root, bob_reply, ret_bob) = (ev_id(now, 1), ev_id(now, 2), ev_id(now, 3));
    let mut events = vec![
        open_ev(root, (replica, "alice"), vec![], "ops", "root", "fyi", &[]),
        msg_ev(
            bob_reply,
            (replica, "bob"),
            vec![root],
            root,
            "joined",
            None,
            MessageAwaitDelta::default(),
        ),
    ];
    let mut state = seed_mine_state(&replay_slice(replica, &events), caller, now);
    assert_eq!(
        step_monotonic(&replay_slice(replica, &events), caller, &mut state, now).len(),
        1
    );
    events.push(retract_op(
        ret_bob,
        (replica, "bob"),
        bob_reply,
        bob_reply,
        RetractState::Retracted,
    ));
    assert_eq!(
        step_monotonic(&replay_slice(replica, &events), caller, &mut state, now).len(),
        1
    );
    (root, bob_reply, ret_bob, events, state)
}

#[test]
fn partial_stale_escalation_batch_preserves_valid_receipts_and_redelivers_replaced_head() {
    let caller = BoardCaller::by_handle("bob").unwrap();
    let replica = rep("86868686");
    let now = 1_750_000_000_000;
    let (root, bob_reply, ret_bob, base_events, persisted) =
        ended_participation_fixture(replica, &caller, now);

    // Test both when the replaced head is the higher winner (`esc_b`) and when the unchanged head
    // is the winner (`esc_b`).
    let (esc_a, esc_b) = (ev_id(now + 10, 10), ev_id(now + 20, 20));
    for (unchanged, replaced) in [(esc_a, esc_b), (esc_b, esc_a)] {
        let mut disk_state = roundtrip_watch_state(&caller, persisted.clone());
        let mut events = base_events.clone();
        events.extend([
            escalate_op(esc_a, replica, ret_bob, root, "blocker"),
            escalate_op(esc_b, replica, ret_bob, root, "blocker"),
        ]);
        let old_proj = replay_slice(replica, &events);
        let batch = collect_board_events(
            &CollectBoardInput {
                alias: "main",
                prefix: "msg",
                projection: &old_proj,
                caller: &caller,
                current_project: None,
                filter: &WaitFilter::InboxMine,
                stream_mode: StreamMode::Stream,
            },
            &disk_state,
            || Ok::<_, ()>(()),
        )
        .unwrap();
        assert!(batch.events.is_empty());

        // Replace `replaced` under the same EventId before monotonic disk persistence.
        if let Some(ev) = events.iter_mut().find(|ev| ev.id == replaced) {
            *ev = escalate_op(replaced, replica, ret_bob, root, "decision");
        }
        let fresh_proj = replay_slice(replica, &events);
        apply_watch_advances_monotonic(
            &mut disk_state,
            &fresh_proj,
            &caller,
            &batch.silent_advances,
            now,
        );
        disk_state = roundtrip_watch_state(&caller, disk_state);
        assert!(
            disk_state.watched_threads[&root]
                .delivered_escalate_ops
                .contains_key(&unchanged)
        );
        assert!(
            !disk_state.watched_threads[&root]
                .delivered_escalate_ops
                .contains_key(&replaced)
        );

        // Restart watch after participation resumes: only the replaced head surfaces.
        events.push(retract_op(
            ev_id(now + 100, 1),
            (replica, "bob"),
            ret_bob,
            bob_reply,
            RetractState::Active,
        ));
        let resumed = step_monotonic(
            &replay_slice(replica, &events),
            &caller,
            &mut disk_state,
            now,
        );
        let escalated_uids: Vec<EventId> = resumed
            .iter()
            .filter_map(|ev| match ev.payload {
                WatchEventPayload::Escalate { op_uid, .. } => op_uid,
                _ => None,
            })
            .collect();
        assert_eq!(escalated_uids, vec![replaced], "{resumed:?}");
    }
}

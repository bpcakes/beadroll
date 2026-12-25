use super::tests_mine::{
    replay_slice, retract_op, roundtrip_watch_state, seed_mine_from_cursor, step_mine_stream,
};
use super::tests_mine_history::{deliver_cursor, step_monotonic};
use super::*;
use crate::board::fixtures::{ev_id, msg_ev, open_ev, rep};
use crate::board::{
    ActorMeta, BASELINE_WINDOW_MS, BoardCursor, BoardEvent, BoardOp, ClearAwaiting, InboxScope,
    MessageAwaitDelta, RetractState, ThreadAwaitDelta,
};
use crate::id::ReplicaId;

fn reply_note(
    replica: ReplicaId,
    id: EventId,
    who: &str,
    dep: EventId,
    root: EventId,
    body: &str,
) -> BoardEvent {
    msg_ev(
        id,
        (replica, who),
        vec![dep],
        root,
        body,
        None,
        MessageAwaitDelta::default(),
    )
}

fn clear_await_op(
    replica: ReplicaId,
    id: EventId,
    dep: EventId,
    thread_uid: EventId,
) -> BoardEvent {
    BoardEvent {
        id,
        replica,
        deps: vec![dep],
        actor: ActorMeta::named("alice"),
        op: BoardOp::ThreadAwait {
            thread_uid,
            delta: ThreadAwaitDelta {
                await_clear: ClearAwaiting::Clear,
                ..ThreadAwaitDelta::default()
            },
        },
    }
}

#[test]
fn personal_watch_withholds_undelivered_baseline_root_restore_when_involvement_renews() {
    let caller = BoardCaller::by_handle("bob").unwrap();
    let replica = rep("81818181");
    let now = 1_750_000_000_000;
    let old = now - 2 * BASELINE_WINDOW_MS;
    let ret = |id, who, dep, target, st| retract_op(id, (replica, who), dep, target, st);

    // r1: undelivered baseline root restored in the same poll as a new `@bob` mention.
    // r2: undelivered baseline root that itself mentions `@bob` restored with no new activity.
    let (r1, c1, ret_r1) = (ev_id(old, 1), ev_id(now, 2), ev_id(now, 3));
    let (r2, c2, ret_r2) = (ev_id(old, 4), ev_id(now, 5), ev_id(now, 6));
    let mut events = vec![
        open_ev(
            r1,
            (replica, "alice"),
            vec![],
            "ops",
            "Secret baseline",
            "question",
            &["bob"],
        ),
        open_ev(
            r2,
            (replica, "alice"),
            vec![],
            "ops",
            "Old mention @bob",
            "question",
            &["bob"],
        ),
    ];

    let initial_proj = replay_slice(replica, &events);
    let cursor = BoardCursor::seed_initial(&initial_proj, &caller, now);
    let mut state = roundtrip_watch_state(
        &caller,
        seed_mine_from_cursor(&initial_proj, &caller, cursor, now),
    );

    events.extend([
        clear_await_op(replica, c1, r1, r1),
        ret(ret_r1, "alice", c1, r1, RetractState::Retracted),
        clear_await_op(replica, c2, r2, r2),
        ret(ret_r2, "alice", c2, r2, RetractState::Retracted),
    ]);
    assert_eq!(
        step_monotonic(&replay_slice(replica, &events), &caller, &mut state, now).len(),
        4
    );

    let (rest_r1, new_mention, rest_r2) = (ev_id(now, 7), ev_id(now, 8), ev_id(now, 9));
    events.extend([
        ret(rest_r1, "alice", ret_r1, r1, RetractState::Active),
        reply_note(replica, new_mention, "carol", rest_r1, r1, "renew @bob"),
        ret(rest_r2, "alice", ret_r2, r2, RetractState::Active),
    ]);
    let emitted = step_monotonic(&replay_slice(replica, &events), &caller, &mut state, now);
    assert!(
        matches!(
            emitted.as_slice(),
            [WatchEvent {
                payload: WatchEventPayload::Message { msg_uid, .. },
                ..
            }] if *msg_uid == new_mention
        ),
        "must emit only the new mention, never undelivered baseline roots: {emitted:?}"
    );
    assert!(!state.watched_threads[&r1].root_retracted);
    assert!(!state.watched_threads[&r2].root_retracted);

    // Retracting r1 again still invalidates `new_mention`.
    events.push(ret(
        ev_id(now, 10),
        "alice",
        new_mention,
        r1,
        RetractState::Retracted,
    ));
    let retracted = step_monotonic(&replay_slice(replica, &events), &caller, &mut state, now);
    assert!(matches!(
        retracted.as_slice(),
        [WatchEvent {
            payload: WatchEventPayload::Retract { msg_uid, is_root: true, .. },
            ..
        }] if *msg_uid == r1
    ));
}

#[test]
fn personal_watch_tracks_subsequent_root_retraction_after_fresh_seed_with_retracted_baseline_root()
{
    let caller = BoardCaller::by_handle("bob").unwrap();
    let replica = rep("82828282");
    let now = 1_750_000_000_000;
    let old = now - 2 * BASELINE_WINDOW_MS;
    let ret = |id, who, dep, target, st| retract_op(id, (replica, who), dep, target, st);
    let (root, bob_reply, ret_reply, ret_root) =
        (ev_id(old, 1), ev_id(now, 2), ev_id(now, 3), ev_id(now, 4));
    let mut events = vec![
        open_ev(
            root,
            (replica, "alice"),
            vec![],
            "ops",
            "old root",
            "fyi",
            &[],
        ),
        reply_note(replica, bob_reply, "bob", root, root, "my note"),
    ];
    let cursor = BoardCursor::seed_initial(&replay_slice(replica, &events), &caller, now);

    events.extend([
        ret(
            ret_reply,
            "bob",
            bob_reply,
            bob_reply,
            RetractState::Retracted,
        ),
        ret(ret_root, "alice", ret_reply, root, RetractState::Retracted),
    ]);
    let seeded = seed_mine_from_cursor(&replay_slice(replica, &events), &caller, cursor, now);
    assert!(seeded.watched_threads[&root].root_retracted);
    assert!(
        !seeded.watched_threads[&root]
            .retracted_messages
            .contains(&root)
    );
    let mut state = roundtrip_watch_state(&caller, seeded);

    let (rest_root, rest_reply) = (ev_id(now, 5), ev_id(now, 6));
    events.extend([
        ret(rest_root, "alice", ret_root, root, RetractState::Active),
        ret(
            rest_reply,
            "bob",
            rest_root,
            bob_reply,
            RetractState::Active,
        ),
    ]);
    let restored = step_monotonic(&replay_slice(replica, &events), &caller, &mut state, now);
    assert!(matches!(
        restored.as_slice(),
        [WatchEvent {
            payload: WatchEventPayload::Restore { msg_uid, .. },
            ..
        }] if *msg_uid == bob_reply
    ));
    state = roundtrip_watch_state(&caller, state);
    assert!(!state.watched_threads[&root].root_retracted);

    events.push(ret(
        ev_id(now, 7),
        "alice",
        rest_reply,
        root,
        RetractState::Retracted,
    ));
    let emitted = step_monotonic(&replay_slice(replica, &events), &caller, &mut state, now);
    assert!(
        matches!(
            emitted.as_slice(),
            [WatchEvent {
                payload: WatchEventPayload::Retract { msg_uid, is_root: true, .. },
                ..
            }] if *msg_uid == root
        ),
        "{emitted:?}"
    );
}

#[test]
fn personal_watch_attributes_restored_ask_without_picking_unrelated_prior_retraction() {
    let caller = BoardCaller::by_handle("bob").unwrap();
    let replica = rep("83838383");
    let now = 1_750_000_000_000;
    let (root, ask_carol, ret_carol, ask_bob, ret_bob, rest_bob) = (
        ev_id(now, 1),
        ev_id(now, 2),
        ev_id(now, 3),
        ev_id(now, 4),
        ev_id(now, 5),
        ev_id(now + 60, 6),
    );
    let mut events = vec![open_ev(
        root,
        (replica, "alice"),
        vec![],
        "ops",
        "Check @bob",
        "fyi",
        &[],
    )];
    let cursor = deliver_cursor(
        &replay_slice(replica, &events),
        &caller,
        InboxScope::Mine,
        1,
        now,
    );

    events.extend([
        msg_ev(
            ask_carol,
            (replica, "dave"),
            vec![root],
            root,
            "ask carol",
            None,
            MessageAwaitDelta {
                await_add: vec!["carol".to_owned()],
                ..MessageAwaitDelta::default()
            },
        ),
        retract_op(
            ret_carol,
            (replica, "dave"),
            ask_carol,
            ask_carol,
            RetractState::Retracted,
        ),
        msg_ev(
            ask_bob,
            (replica, "alice"),
            vec![ret_carol],
            root,
            "ask bob",
            None,
            MessageAwaitDelta {
                await_add: vec!["bob".to_owned()],
                ..MessageAwaitDelta::default()
            },
        ),
        retract_op(
            ret_bob,
            (replica, "alice"),
            ask_bob,
            ask_bob,
            RetractState::Retracted,
        ),
    ]);
    let mut state = seed_mine_from_cursor(&replay_slice(replica, &events), &caller, cursor, now);

    events.push(retract_op(
        rest_bob,
        (replica, "alice"),
        ret_bob,
        ask_bob,
        RetractState::Active,
    ));
    let emitted = step_mine_stream(&replay_slice(replica, &events), &caller, &mut state, now);
    let await_ev = emitted
        .iter()
        .find(|ev| matches!(ev.payload, WatchEventPayload::Await { .. }))
        .expect("expected Await event");
    assert!(
        matches!(
            &await_ev.payload,
            WatchEventPayload::Await {
                op_uid: Some(uid),
                by: Some(by),
                at_ms: Some(at),
                ..
            } if *uid == rest_bob && by == "alice" && *at == now + 60
        ),
        "must attribute to Bob's restore, not Carol's old retraction: {await_ev:?}"
    );
}

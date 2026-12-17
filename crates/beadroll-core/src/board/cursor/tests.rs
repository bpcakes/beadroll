use std::collections::BTreeSet;

use super::*;
use crate::board::event::{
    ActorMeta, BoardEvent, BoardOp, MessageAwaitDelta, RetractState, ThreadStatus,
    encode_board_event,
};
use crate::board::journal::BoardJournal;
use crate::board::state::BoardProjection;
use crate::id::{EventId, ReplicaId};

pub(super) const HOUR_MS: u64 = 60 * 60 * 1_000;
pub(super) const DAY_MS: u64 = 24 * HOUR_MS;

pub(super) fn rep(hex: &str) -> ReplicaId {
    ReplicaId::parse(hex).unwrap()
}

pub(super) fn id_at(ms: u64, seq: u16) -> EventId {
    let raw: u128 = (u128::from(ms) << 80)
        | (0x7u128 << 76)
        | (u128::from(seq & 0x0fff) << 64)
        | (0b10u128 << 62)
        | u128::from(seq.wrapping_add(1));
    EventId::from_u128(raw)
}

pub(super) fn actor(name: &str) -> ActorMeta {
    ActorMeta::named(name)
}

fn session_actor(name: &str, agent: &str, thread: &str) -> ActorMeta {
    ActorMeta {
        name: name.to_owned(),
        agent: Some(agent.to_owned()),
        thread: Some(thread.to_owned()),
        project: Some("beadroll".to_owned()),
    }
}

pub(super) fn encode(ev: &BoardEvent) -> Vec<u8> {
    encode_board_event(ev).unwrap()
}

pub(super) fn open_ev(
    id: EventId,
    replica: ReplicaId,
    deps: Vec<EventId>,
    who: ActorMeta,
    channel: &str,
    body: &str,
) -> BoardEvent {
    BoardEvent {
        id,
        replica,
        deps,
        actor: who,
        op: BoardOp::ThreadOpen {
            channel: channel.to_owned(),
            body: body.to_owned(),
            kind: "fyi".to_owned(),
            awaiting: Vec::new(),
        },
    }
}

pub(super) fn reply_ev(
    id: EventId,
    replica: ReplicaId,
    deps: Vec<EventId>,
    who: ActorMeta,
    thread_uid: EventId,
    body: &str,
) -> BoardEvent {
    BoardEvent {
        id,
        replica,
        deps,
        actor: who,
        op: BoardOp::MessageAdd {
            thread_uid,
            body: body.to_owned(),
            reply_to: None,
            await_delta: MessageAwaitDelta::default(),
        },
    }
}

pub(super) fn status_ev(
    id: EventId,
    replica: ReplicaId,
    deps: Vec<EventId>,
    who: ActorMeta,
    thread_uid: EventId,
    status: ThreadStatus,
) -> BoardEvent {
    BoardEvent {
        id,
        replica,
        deps,
        actor: who,
        op: BoardOp::ThreadStatus {
            thread_uid,
            status,
            reason: None,
        },
    }
}

pub(super) fn retract_ev(
    id: EventId,
    replica: ReplicaId,
    deps: Vec<EventId>,
    who: ActorMeta,
    message_uid: EventId,
    state: RetractState,
) -> BoardEvent {
    BoardEvent {
        id,
        replica,
        deps,
        actor: who,
        op: BoardOp::MessageRetract {
            message_uid,
            state,
            reason: None,
        },
    }
}

pub(super) fn replay_events(events: &[BoardEvent]) -> BoardProjection {
    let mut journal = BoardJournal::new();
    for ev in events {
        let bytes = encode(ev);
        journal.add_segment(&bytes, ev.replica, "seg");
    }
    journal.replay()
}

#[test]
fn cursor_codec_round_trips_and_rejects_malformed_inputs() {
    let caller = BoardCaller::by_session("claude", "sess:with:colons", "claude-beadroll").unwrap();
    let r = rep("aaaaaaaa");
    let t1 = id_at(10_000, 1);
    let m1 = id_at(11_000, 2);
    let proj = replay_events(&[
        open_ev(t1, r, vec![], actor("alice"), "general", "hello"),
        reply_ev(m1, r, vec![t1], actor("bob"), t1, "reply"),
    ]);

    let mut cursor = BoardCursor::empty(&caller, 12_345);
    cursor
        .baseline_heads
        .push(HeadRef::from_ancestry(proj.ancestry(), t1).unwrap());
    cursor.unassigned_unknown.insert(id_at(9_000, 9));
    cursor.threads.insert(
        t1,
        ThreadCursor {
            heads: vec![HeadRef::from_ancestry(proj.ancestry(), m1).unwrap()],
            deferred_retracted: BTreeSet::from([m1]),
            deferred_unknown: BTreeSet::from([id_at(10_500, 3)]),
            retracted_overflow_digest: Some(proj.ancestry().ancestry_digest(t1).unwrap()),
            unknown_overflow_digest: Some(proj.ancestry().ancestry_digest(m1).unwrap()),
        },
    );
    cursor.unassigned_unknown_overflow_digest = Some(proj.ancestry().ancestry_digest(t1).unwrap());

    let encoded = cursor.encode().unwrap();
    let decoded = BoardCursor::decode(&encoded).unwrap();
    assert_eq!(decoded, cursor);
    assert!(decoded.matches_caller(&caller));
    assert_eq!(decoded.handle, "claude-beadroll");

    // Reject bad version, bad handle, mismatched caller/handle, self-dep, duplicate keys.
    assert!(matches!(
        BoardCursor::decode(br#"{"version": 2, "caller": "handle:georg", "handle": "georg", "last_used_ms": 1, "baseline_heads": [], "unassigned_unknown": [], "threads": {}}"#),
        Err(CursorError::UnsupportedVersion(2))
    ));
    assert!(BoardCursor::decode(br#"{"version": 1, "caller": "handle:all", "handle": "all", "last_used_ms": 1, "baseline_heads": [], "unassigned_unknown": [], "threads": {}}"#).is_err());
    assert!(BoardCursor::decode(br#"{"version": 1, "caller": "handle:bob", "handle": "alice", "last_used_ms": 1, "baseline_heads": [], "unassigned_unknown": [], "threads": {}}"#).is_err());
    assert!(BoardCursor::decode(b"\xff").is_err());
    assert!(BoardCursor::decode(br#"{"version": 1, "version": 1}"#).is_err());

    let mut bad_self_dep = cursor.clone();
    bad_self_dep.baseline_heads[0].deps.push(DepDigest {
        id: t1,
        ancestry_digest: proj.ancestry().ancestry_digest(t1).unwrap(),
    });
    assert!(bad_self_dep.encode().is_err());
}

#[test]
fn session_ownership_shows_sibling_sessions_with_same_handle() {
    let s1 = BoardCaller::by_session("claude", "s1", "claude-beadroll").unwrap();
    let s2_actor = session_actor("claude-beadroll", "claude", "s2");
    let s1_actor = session_actor("claude-beadroll", "claude", "s1");
    let handle_caller = BoardCaller::by_handle("claude-beadroll").unwrap();

    assert!(s1.owns(&s1_actor));
    assert!(!s1.owns(&s2_actor));
    assert!(handle_caller.owns(&s1_actor));
    assert!(handle_caller.owns(&s2_actor));
}

#[test]
fn fresh_open_thread_message_not_swallowed_by_concurrent_unrelated_resolve_at_cursor_creation() {
    let r = rep("aaaaaaaa");
    let now_ms = 10 * DAY_MS;
    let t_closed = id_at(now_ms - 3 * HOUR_MS, 1);
    let t_open = id_at(now_ms - 2 * HOUR_MS, 2);
    // Resolving t_closed depends on the global frontier including t_open.
    let resolve_closed = id_at(now_ms - HOUR_MS, 3);

    let proj = replay_events(&[
        open_ev(t_closed, r, vec![], actor("alice"), "ops", "closed work"),
        open_ev(t_open, r, vec![t_closed], actor("bob"), "dev", "fresh open"),
        status_ev(
            resolve_closed,
            r,
            vec![t_open],
            actor("alice"),
            t_closed,
            ThreadStatus::Resolved,
        ),
    ]);

    let georg = BoardCaller::by_handle("georg").unwrap();
    let cursor = BoardCursor::seed_initial(&proj, &georg, now_ms);
    assert!(cursor.baseline_heads.is_empty());
    assert!(cursor.threads.contains_key(&t_closed));
    assert!(!cursor.threads.contains_key(&t_open));

    let plan = plan_board_inbox(
        "main",
        &proj,
        &cursor,
        &georg,
        None,
        InboxOptions::default(),
    );
    let ids: Vec<EventId> = plan.items.iter().map(|it| it.event_id).collect();
    assert_eq!(ids, vec![t_open]);
}

#[test]
fn monday_offline_post_delivers_against_tuesday_baseline_and_future_stamp_defense_holds() {
    let r1 = rep("aaaaaaaa");
    let r2 = rep("bbbbbbbb");
    let monday_ms = 10 * DAY_MS;
    let tuesday_ms = monday_ms + 2 * DAY_MS;

    // Pre-Tuesday history: an old root, a future-stamped skewed event with an old descendant,
    // plus a fresh future-stamped event with NO old descendant, plus a recent event with a
    // clock-skewed old descendant.
    let old_root = id_at(monday_ms, 1);
    let skewed_future_old_parent = id_at(tuesday_ms + 5 * HOUR_MS, 2);
    let old_child_of_future = id_at(monday_ms + HOUR_MS, 3);
    let fresh_future_no_old_desc = id_at(tuesday_ms + 4 * HOUR_MS, 4);
    let recent_parent = id_at(tuesday_ms - 2 * HOUR_MS, 5);
    let skewed_old_child_of_recent = id_at(monday_ms + 2 * HOUR_MS, 6);

    let tuesday_events = vec![
        open_ev(old_root, r1, vec![], actor("alice"), "general", "old root"),
        reply_ev(
            skewed_future_old_parent,
            r1,
            vec![old_root],
            actor("alice"),
            old_root,
            "future with old child",
        ),
        reply_ev(
            old_child_of_future,
            r1,
            vec![skewed_future_old_parent],
            actor("alice"),
            old_root,
            "old child",
        ),
        open_ev(
            fresh_future_no_old_desc,
            r1,
            vec![old_child_of_future],
            actor("alice"),
            "general",
            "fresh future",
        ),
        open_ev(
            recent_parent,
            r1,
            vec![old_child_of_future],
            actor("alice"),
            "general",
            "recent parent",
        ),
        reply_ev(
            skewed_old_child_of_recent,
            r1,
            vec![recent_parent],
            actor("alice"),
            recent_parent,
            "clock skewed old child",
        ),
    ];

    let tuesday_proj = replay_events(&tuesday_events);
    let georg = BoardCaller::by_handle("georg").unwrap();
    let cursor = BoardCursor::seed_initial(&tuesday_proj, &georg, tuesday_ms);

    let baseline_ids: Vec<EventId> = cursor.baseline_heads.iter().map(|h| h.id).collect();
    assert_eq!(baseline_ids, vec![old_child_of_future]);

    // On Wednesday, a Monday-offline post arrives concurrently from r2 (not reached by baseline).
    let monday_offline = id_at(monday_ms + 30 * 60 * 1_000, 9);
    let mut wednesday_events = tuesday_events;
    wednesday_events.push(open_ev(
        monday_offline,
        r2,
        vec![],
        actor("bob"),
        "ops",
        "offline monday post",
    ));
    let wednesday_proj = replay_events(&wednesday_events);

    let plan = plan_board_inbox(
        "main",
        &wednesday_proj,
        &cursor,
        &georg,
        None,
        InboxOptions::default(),
    );
    let unseen: BTreeSet<EventId> = plan.items.iter().map(|it| it.event_id).collect();
    assert!(unseen.contains(&monday_offline));
    assert!(unseen.contains(&fresh_future_no_old_desc));
    assert!(unseen.contains(&recent_parent));
    assert!(unseen.contains(&skewed_old_child_of_recent));
    assert!(!unseen.contains(&old_root));
    assert!(!unseen.contains(&skewed_future_old_parent));
    assert!(!unseen.contains(&old_child_of_future));
}

#[test]
fn honest_in_window_reply_stops_slow_clock_grandchild_from_swallowing_future_ancestor() {
    let r = rep("aaaaaaaa");
    let now_ms = 12 * DAY_MS;
    let fast_clock_recent = id_at(now_ms + 6 * HOUR_MS, 7);
    let honest_in_window = id_at(now_ms - HOUR_MS, 8);
    let slow_clock_grandchild = id_at(now_ms - 3 * DAY_MS, 10);

    let proj = replay_events(&[
        open_ev(
            fast_clock_recent,
            r,
            vec![],
            actor("alice"),
            "general",
            "fast clock recent root",
        ),
        reply_ev(
            honest_in_window,
            r,
            vec![fast_clock_recent],
            actor("bob"),
            fast_clock_recent,
            "honest recent reply",
        ),
        reply_ev(
            slow_clock_grandchild,
            r,
            vec![honest_in_window],
            actor("carol"),
            fast_clock_recent,
            "slow vm grandchild",
        ),
    ]);
    let georg = BoardCaller::by_handle("georg").unwrap();
    let cursor = BoardCursor::seed_initial(&proj, &georg, now_ms);
    assert!(cursor.baseline_heads.is_empty());
    let plan = plan_board_inbox(
        "main",
        &proj,
        &cursor,
        &georg,
        None,
        InboxOptions::default(),
    );
    let unseen: BTreeSet<EventId> = plan.items.iter().map(|it| it.event_id).collect();
    assert!(unseen.contains(&fast_clock_recent));
    assert!(unseen.contains(&honest_in_window));
    assert!(unseen.contains(&slow_clock_grandchild));
}

#[test]
fn foreign_fork_replacement_and_trimmed_head_mutated_ancestor_detected_via_digests() {
    let r = rep("aaaaaaaa");
    let now_ms = 20 * DAY_MS;
    let d = id_at(now_ms - 3 * HOUR_MS, 1);
    let h = id_at(now_ms - 2 * HOUR_MS, 2);

    let original_proj = replay_events(&[
        open_ev(d, r, vec![], actor("alice"), "general", "original D"),
        reply_ev(h, r, vec![d], actor("bob"), d, "reply H"),
    ]);

    let georg = BoardCaller::by_handle("georg").unwrap();
    let mut cursor = BoardCursor::empty(&georg, now_ms);
    let plan = plan_board_inbox(
        "main",
        &original_proj,
        &cursor,
        &georg,
        None,
        InboxOptions::default(),
    );
    assert_eq!(plan.items.len(), 2);
    cursor.apply_delivery_delta(&original_proj, &georg, &plan.deltas["main"], now_ms);
    assert_eq!(
        plan_board_inbox(
            "main",
            &original_proj,
            &cursor,
            &georg,
            None,
            InboxOptions::default()
        )
        .items
        .len(),
        0
    );

    // 1. Covered-ancestor replacement: D -> D', H remains with same ID but new transitive digest.
    let replaced_ancestor_proj = replay_events(&[
        open_ev(d, r, vec![], actor("alice"), "general", "MUTATED D"),
        reply_ev(h, r, vec![d], actor("bob"), d, "reply H"),
    ]);
    let plan_after_replace = plan_board_inbox(
        "main",
        &replaced_ancestor_proj,
        &cursor,
        &georg,
        None,
        InboxOptions::default(),
    );
    let ids: Vec<EventId> = plan_after_replace
        .items
        .iter()
        .map(|i| i.event_id)
        .collect();
    assert_eq!(ids, vec![d, h]);

    // 2. Trimmed head with UNCHANGED ancestor D: degrades safely to D (zero redelivery).
    let trimmed_unchanged_proj = replay_events(&[open_ev(
        d,
        r,
        vec![],
        actor("alice"),
        "general",
        "original D",
    )]);
    let plan_trimmed_ok = plan_board_inbox(
        "main",
        &trimmed_unchanged_proj,
        &cursor,
        &georg,
        None,
        InboxOptions::default(),
    );
    assert!(plan_trimmed_ok.items.is_empty());

    // 3. Trimmed head with MUTATED ancestor D': dep digest mismatches so degradation is rejected.
    let trimmed_mutated_proj = replay_events(&[open_ev(
        d,
        r,
        vec![],
        actor("alice"),
        "general",
        "MUTATED D",
    )]);
    let plan_trimmed_mut = plan_board_inbox(
        "main",
        &trimmed_mutated_proj,
        &cursor,
        &georg,
        None,
        InboxOptions::default(),
    );
    let ids: Vec<EventId> = plan_trimmed_mut.items.iter().map(|i| i.event_id).collect();
    assert_eq!(ids, vec![d]);
}

use super::tests::{DAY_MS, HOUR_MS, actor, id_at, rep, replay_events as replay};
use super::*;
use crate::board::event::{
    BoardEvent, BoardOp, ClearAwaiting, MessageAwaitDelta, RetractState, ThreadAwaitDelta,
};
use crate::board::state::BoardProjection;
use crate::id::{EventId, ReplicaId};

fn open_ev(
    id: EventId,
    replica: ReplicaId,
    deps: Vec<EventId>,
    who: &str,
    channel: &str,
    body: &str,
    awaiting: Vec<String>,
) -> BoardEvent {
    BoardEvent {
        id,
        replica,
        deps,
        actor: actor(who),
        op: BoardOp::ThreadOpen {
            channel: channel.to_owned(),
            body: body.to_owned(),
            kind: "fyi".to_owned(),
            awaiting,
        },
    }
}

fn reply_ev(
    id: EventId,
    replica: ReplicaId,
    deps: Vec<EventId>,
    who: &str,
    thread_uid: EventId,
    reply_to: Option<EventId>,
    body: &str,
) -> BoardEvent {
    BoardEvent {
        id,
        replica,
        deps,
        actor: actor(who),
        op: BoardOp::MessageAdd {
            thread_uid,
            body: body.to_owned(),
            reply_to,
            await_delta: MessageAwaitDelta::default(),
        },
    }
}

#[test]
fn retracted_root_hides_concurrent_replies_until_restored() {
    let r1 = rep("aaaaaaaa");
    let r2 = rep("bbbbbbbb");
    let now_ms = 10 * DAY_MS;
    let georg = BoardCaller::by_handle("georg").unwrap();

    let root = id_at(now_ms - 3 * HOUR_MS, 1);
    let reply = id_at(now_ms - 2 * HOUR_MS, 2);
    let retract_root = id_at(now_ms - 2 * HOUR_MS + 100, 3);
    let restore_root = id_at(now_ms - HOUR_MS, 4);

    let hidden = replay(&[
        open_ev(root, r1, vec![], "alice", "general", "root", vec![]),
        reply_ev(
            reply,
            r2,
            vec![root],
            "bob",
            root,
            Some(root),
            "concurrent reply",
        ),
        BoardEvent {
            id: retract_root,
            replica: r1,
            deps: vec![root],
            actor: actor("alice"),
            op: BoardOp::MessageRetract {
                message_uid: root,
                state: RetractState::Retracted,
                reason: Some("mistake".to_owned()),
            },
        },
    ]);

    let cursor = BoardCursor::empty(&georg, now_ms);
    let plan = plan_board_inbox(
        "main",
        &hidden,
        &cursor,
        &georg,
        None,
        InboxOptions::default(),
    );
    assert!(plan.items.is_empty());

    let restored = replay(&[
        open_ev(root, r1, vec![], "alice", "general", "root", vec![]),
        reply_ev(
            reply,
            r2,
            vec![root],
            "bob",
            root,
            Some(root),
            "concurrent reply",
        ),
        BoardEvent {
            id: retract_root,
            replica: r1,
            deps: vec![root],
            actor: actor("alice"),
            op: BoardOp::MessageRetract {
                message_uid: root,
                state: RetractState::Retracted,
                reason: Some("mistake".to_owned()),
            },
        },
        BoardEvent {
            id: restore_root,
            replica: r1,
            deps: vec![retract_root],
            actor: actor("alice"),
            op: BoardOp::MessageRetract {
                message_uid: root,
                state: RetractState::Active,
                reason: None,
            },
        },
    ]);
    let plan = plan_board_inbox(
        "main",
        &restored,
        &cursor,
        &georg,
        None,
        InboxOptions::default(),
    );
    assert_eq!(
        plan.items.iter().map(|i| i.event_id).collect::<Vec<_>>(),
        vec![root, reply]
    );
}

fn build_priority_fixture(now_ms: u64) -> ([EventId; 6], BoardProjection) {
    let r = rep("aaaaaaaa");
    let open = |id, who, ch, body| open_ev(id, r, vec![], who, ch, body, vec![]);
    let t_elsewhere = id_at(now_ms - 6 * HOUR_MS, 1);
    let t_project = id_at(now_ms - 5 * HOUR_MS, 2);
    let t_participated = id_at(now_ms - 4 * HOUR_MS, 3);
    let p_reply = id_at(now_ms - 4 * HOUR_MS + 100, 4);
    let t_replied = id_at(now_ms - 3 * HOUR_MS, 5);
    let r_reply = id_at(now_ms - 3 * HOUR_MS + 100, 6);
    let t_mentioned = id_at(now_ms - 2 * HOUR_MS, 7);
    let t_await = id_at(now_ms - HOUR_MS, 8);
    let standalone_ask = id_at(now_ms - HOUR_MS + 100, 9);

    let proj = replay(&[
        open(t_elsewhere, "alice", "random", "elsewhere"),
        open(t_project, "alice", "beadroll/sync", "project"),
        open(t_participated, "georg", "other", "my thread"),
        reply_ev(
            p_reply,
            r,
            vec![t_participated],
            "bob",
            t_participated,
            None,
            "update",
        ),
        open(t_replied, "georg", "other", "my question"),
        reply_ev(
            r_reply,
            r,
            vec![t_replied],
            "bob",
            t_replied,
            Some(t_replied),
            "direct reply",
        ),
        open(t_mentioned, "alice", "random", "cc @georg please look"),
        open(t_await, "alice", "random", "decision needed"),
        BoardEvent {
            id: standalone_ask,
            replica: r,
            deps: vec![t_await],
            actor: actor("alice"),
            op: BoardOp::ThreadAwait {
                thread_uid: t_await,
                delta: ThreadAwaitDelta {
                    await_replace: None,
                    await_add: vec!["georg".to_owned()],
                    await_clear: ClearAwaiting::Keep,
                    kind: Some("approval".to_owned()),
                },
            },
        },
    ]);
    (
        [
            t_await,
            t_mentioned,
            t_replied,
            t_participated,
            t_project,
            t_elsewhere,
        ],
        proj,
    )
}

#[test]
fn priority_ranking_orders_all_tiers_and_renders_standalone_await() {
    let now_ms = 12 * DAY_MS;
    let georg = BoardCaller::by_handle("georg").unwrap();
    let (
        [
            t_await,
            t_mentioned,
            t_replied,
            t_participated,
            t_project,
            t_elsewhere,
        ],
        proj,
    ) = build_priority_fixture(now_ms);

    let cursor = BoardCursor::empty(&georg, now_ms);
    let plan = plan_board_inbox(
        "main",
        &proj,
        &cursor,
        &georg,
        Some("beadroll"),
        InboxOptions::default(),
    );

    let thread_priorities: Vec<(EventId, InboxPriority)> = plan
        .items
        .iter()
        .map(|it| (it.thread_uid, it.priority))
        .collect();
    assert_eq!(
        thread_priorities,
        vec![
            (t_await, InboxPriority::AwaitingYou),
            (t_await, InboxPriority::AwaitingYou),
            (t_mentioned, InboxPriority::Mentioned),
            (t_replied, InboxPriority::RepliedToYou),
            (t_participated, InboxPriority::Participated),
            (t_project, InboxPriority::ProjectChannel),
            (t_elsewhere, InboxPriority::Elsewhere),
        ]
    );
    assert!(matches!(
        plan.items[1].kind,
        InboxItemKind::AwaitAndEscalate { .. }
    ));
}

#[test]
fn causal_prefix_limit_cross_thread_path_and_active_thread_append_revalidation() {
    let r = rep("aaaaaaaa");
    let now_ms = 15 * DAY_MS;
    let georg = BoardCaller::by_handle("georg").unwrap();

    // Cross-thread causal path: m1 (in t1) -> x (in t2) -> m2 (in t1).
    // Even if m2 has a smaller EventId than m1 (clock skew), poset_order MUST put m1 before m2!
    let t1 = id_at(now_ms - 5 * HOUR_MS, 1);
    let m1 = id_at(now_ms - 3 * HOUR_MS, 10);
    let x_t2 = id_at(now_ms - 4 * HOUR_MS, 2);
    let m2 = id_at(now_ms - 4 * HOUR_MS + 50, 3);

    let proj1 = replay(&[
        open_ev(
            t1,
            r,
            vec![],
            "alice",
            "dev",
            "t1 root",
            vec!["georg".to_owned()],
        ),
        reply_ev(m1, r, vec![t1], "bob", t1, None, "m1 before cross-thread"),
        open_ev(x_t2, r, vec![m1], "carol", "other", "t2 bridge", vec![]),
        reply_ev(m2, r, vec![x_t2], "bob", t1, None, "m2 after bridge"),
    ]);

    let mut cursor = BoardCursor::empty(&georg, now_ms);
    let first = plan_board_inbox(
        "main",
        &proj1,
        &cursor,
        &georg,
        None,
        InboxOptions {
            limit: InboxLimit::from_cli(2),
            body_budget_bytes: INBOX_BODY_BUDGET_BYTES,
        },
    );
    assert_eq!(
        first.items.iter().map(|i| i.event_id).collect::<Vec<_>>(),
        vec![t1, m1]
    );
    assert!(first.has_more);

    // Active-thread concurrent append between render and commit: m3 lands on t1 before commit.
    let m3 = id_at(now_ms - HOUR_MS, 20);
    let proj2 = replay(&[
        open_ev(
            t1,
            r,
            vec![],
            "alice",
            "dev",
            "t1 root",
            vec!["georg".to_owned()],
        ),
        reply_ev(m1, r, vec![t1], "bob", t1, None, "m1 before cross-thread"),
        open_ev(x_t2, r, vec![m1], "carol", "other", "t2 bridge", vec![]),
        reply_ev(m2, r, vec![x_t2], "bob", t1, None, "m2 after bridge"),
        reply_ev(m3, r, vec![m2], "bob", t1, None, "concurrent m3"),
    ]);
    cursor.apply_delivery_delta(&proj2, &georg, &first.deltas["main"], now_ms);

    // m1 committed cleanly (digest still matched), while m2 and m3 remain unseen in poset order!
    let next = plan_board_inbox(
        "main",
        &proj2,
        &cursor,
        &georg,
        None,
        InboxOptions::default(),
    );
    assert_eq!(
        next.items.iter().map(|i| i.event_id).collect::<Vec<_>>(),
        vec![m2, m3, x_t2]
    );

    // If a fork mutated m2 between render and commit, delta revalidation rejects m2 conservatively.
    let mut forked_cursor = cursor.clone();
    let forked_proj = replay(&[
        open_ev(
            t1,
            r,
            vec![],
            "alice",
            "dev",
            "t1 root",
            vec!["georg".to_owned()],
        ),
        reply_ev(m1, r, vec![t1], "bob", t1, None, "m1 before cross-thread"),
        open_ev(x_t2, r, vec![m1], "carol", "other", "t2 bridge", vec![]),
        reply_ev(m2, r, vec![x_t2], "bob", t1, None, "FORKED m2"),
        reply_ev(m3, r, vec![m2], "bob", t1, None, "concurrent m3"),
    ]);
    forked_cursor.apply_delivery_delta(&forked_proj, &georg, &next.deltas["main"], now_ms);
    let retry = plan_board_inbox(
        "main",
        &forked_proj,
        &forked_cursor,
        &georg,
        None,
        InboxOptions::default(),
    );
    assert!(retry.items.iter().any(|i| i.event_id == m2));
    assert!(retry.items.iter().any(|i| i.event_id == m3));
}

#[test]
fn trimmed_delivered_leaf_preserves_verified_delivered_ancestors() {
    let r = rep("aaaaaaaa");
    let now_ms = 15 * DAY_MS;
    let georg = BoardCaller::by_handle("georg").unwrap();
    let t1 = id_at(now_ms - 5 * HOUR_MS, 1);
    let m1 = id_at(now_ms - 4 * HOUR_MS, 2);

    let full_proj = replay(&[
        open_ev(t1, r, vec![], "alice", "dev", "t1 root", vec![]),
        reply_ev(m1, r, vec![t1], "bob", t1, None, "leaf m1"),
    ]);
    let mut cursor = BoardCursor::empty(&georg, now_ms);
    let plan = plan_board_inbox(
        "main",
        &full_proj,
        &cursor,
        &georg,
        None,
        InboxOptions::default(),
    );
    assert_eq!(plan.items.len(), 2);

    // Before commit, a foreign fork trims leaf m1 while preserving root t1 unchanged.
    let trimmed_proj = replay(&[open_ev(t1, r, vec![], "alice", "dev", "t1 root", vec![])]);
    cursor.apply_delivery_delta(&trimmed_proj, &georg, &plan.deltas["main"], now_ms);
    assert!(
        plan_board_inbox(
            "main",
            &trimmed_proj,
            &cursor,
            &georg,
            None,
            InboxOptions::default()
        )
        .items
        .is_empty()
    );
}

#[test]
fn body_budget_stops_at_32k_and_oversized_first_item_makes_utf8_safe_progress() {
    let r = rep("aaaaaaaa");
    let now_ms = 18 * DAY_MS;
    let georg = BoardCaller::by_handle("georg").unwrap();

    // 1 ASCII prefix + 4-byte emojis ensures byte offset 32,768 lands mid-codepoint.
    let huge_body = format!("a{}", "🚀".repeat(10_000));
    assert!(huge_body.len() > INBOX_BODY_BUDGET_BYTES);
    let small_body = "small follow-up";

    let t1 = id_at(now_ms - 3 * HOUR_MS, 1);
    let m1 = id_at(now_ms - 2 * HOUR_MS, 2);
    let m2 = id_at(now_ms - HOUR_MS, 3);

    let proj = replay(&[
        open_ev(t1, r, vec![], "alice", "general", &huge_body, vec![]),
        reply_ev(m1, r, vec![t1], "bob", t1, None, &"a".repeat(20_000)),
        reply_ev(m2, r, vec![m1], "bob", t1, None, small_body),
    ]);

    let mut cursor = BoardCursor::empty(&georg, now_ms);
    // CLI limit 0 means Unlimited, not zero-progress.
    let p1 = plan_board_inbox(
        "main",
        &proj,
        &cursor,
        &georg,
        None,
        InboxOptions {
            limit: InboxLimit::from_cli(0),
            body_budget_bytes: INBOX_BODY_BUDGET_BYTES,
        },
    );
    assert_eq!(p1.items.len(), 1);
    assert_eq!(p1.items[0].event_id, t1);
    assert!(p1.items[0].truncated);
    assert!(p1.has_more);
    let preview = p1.items[0].body_preview.as_deref().unwrap();
    assert_eq!(preview.len(), INBOX_BODY_BUDGET_BYTES - 3);
    assert!(preview.starts_with('a'));
    assert!(preview[1..].chars().all(|c| c == '🚀'));
    cursor.apply_delivery_delta(&proj, &georg, &p1.deltas["main"], now_ms);

    let p2 = plan_board_inbox(
        "main",
        &proj,
        &cursor,
        &georg,
        None,
        InboxOptions::default(),
    );
    assert_eq!(
        p2.items.iter().map(|i| i.event_id).collect::<Vec<_>>(),
        vec![m1, m2]
    );
    assert!(!p2.items[0].truncated);
    assert!(!p2.has_more);
    cursor.apply_delivery_delta(&proj, &georg, &p2.deltas["main"], now_ms);

    let m3 = id_at(now_ms - 30 * 60 * 1_000, 4);
    let m4 = id_at(now_ms - 20 * 60 * 1_000, 5);
    let proj_two_medium = replay(&[
        open_ev(t1, r, vec![], "alice", "general", &huge_body, vec![]),
        reply_ev(m1, r, vec![t1], "bob", t1, None, &"a".repeat(20_000)),
        reply_ev(m2, r, vec![m1], "bob", t1, None, small_body),
        reply_ev(m3, r, vec![m2], "bob", t1, None, &"b".repeat(20_000)),
        reply_ev(m4, r, vec![m3], "bob", t1, None, &"c".repeat(20_000)),
    ]);
    let p3 = plan_board_inbox(
        "main",
        &proj_two_medium,
        &cursor,
        &georg,
        None,
        InboxOptions::default(),
    );
    assert_eq!(
        p3.items.iter().map(|i| i.event_id).collect::<Vec<_>>(),
        vec![m3]
    );
    assert!(!p3.items[0].truncated);
    assert!(p3.has_more);
}

use super::tests::{
    DAY_MS, HOUR_MS, actor, id_at, ids_of, message_ev, open_awaiting_ev, open_ev, plan_default,
    rep, replay_events as replay, reply_ev, retract_ev,
};
use super::*;
use crate::board::event::{BoardEvent, BoardOp, ClearAwaiting, RetractState, ThreadAwaitDelta};
use crate::board::state::BoardProjection;
use crate::id::EventId;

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

    let mut events = vec![
        open_ev(root, r1, vec![], actor("alice"), "general", "root"),
        message_ev(
            reply,
            r2,
            vec![root],
            actor("bob"),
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
    ];
    let hidden = replay(&events);

    let cursor = BoardCursor::empty(&georg, now_ms);
    let plan = plan_default(&hidden, &cursor, &georg);
    assert!(plan.items.is_empty());

    events.push(retract_ev(
        restore_root,
        r1,
        vec![retract_root],
        actor("alice"),
        root,
        RetractState::Active,
    ));
    let restored = replay(&events);
    let plan = plan_default(&restored, &cursor, &georg);
    assert_eq!(ids_of(&plan), vec![root, reply]);
}

fn build_priority_fixture_events(now_ms: u64) -> ([EventId; 6], Vec<BoardEvent>) {
    let r = rep("aaaaaaaa");
    let open = |id, who, ch, body| open_ev(id, r, vec![], actor(who), ch, body);
    let t_elsewhere = id_at(now_ms - 6 * HOUR_MS, 1);
    let t_project = id_at(now_ms - 5 * HOUR_MS, 2);
    let t_participated = id_at(now_ms - 4 * HOUR_MS, 3);
    let p_reply = id_at(now_ms - 4 * HOUR_MS + 100, 4);
    let t_replied = id_at(now_ms - 3 * HOUR_MS, 5);
    let r_reply = id_at(now_ms - 3 * HOUR_MS + 100, 6);
    let t_mentioned = id_at(now_ms - 2 * HOUR_MS, 7);
    let t_await = id_at(now_ms - HOUR_MS, 8);
    let standalone_ask = id_at(now_ms - HOUR_MS + 100, 9);

    let events = vec![
        open(t_elsewhere, "alice", "random", "elsewhere"),
        open(t_project, "alice", "beadroll/sync", "project"),
        open(t_participated, "georg", "other", "my thread"),
        reply_ev(
            p_reply,
            r,
            vec![t_participated],
            actor("bob"),
            t_participated,
            "update",
        ),
        open(t_replied, "georg", "other", "my question"),
        message_ev(
            r_reply,
            r,
            vec![t_replied],
            actor("bob"),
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
    ];
    (
        [
            t_await,
            t_mentioned,
            t_replied,
            t_participated,
            t_project,
            t_elsewhere,
        ],
        events,
    )
}

fn build_priority_fixture(now_ms: u64) -> ([EventId; 6], BoardProjection) {
    let (ids, events) = build_priority_fixture_events(now_ms);
    (ids, replay(&events))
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

    let m3 = id_at(now_ms - HOUR_MS, 20);
    let history = |m2_body: &str| {
        [
            open_awaiting_ev(
                t1,
                r,
                vec![],
                actor("alice"),
                "dev",
                "t1 root",
                vec!["georg".to_owned()],
            ),
            reply_ev(m1, r, vec![t1], actor("bob"), t1, "m1 before cross-thread"),
            open_ev(x_t2, r, vec![m1], actor("carol"), "other", "t2 bridge"),
            reply_ev(m2, r, vec![x_t2], actor("bob"), t1, m2_body),
            reply_ev(m3, r, vec![m2], actor("bob"), t1, "concurrent m3"),
        ]
    };
    let events = history("m2 after bridge");
    let proj1 = replay(&events[..4]);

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
    assert_eq!(ids_of(&first), vec![t1, m1]);
    assert!(first.has_more);

    // Active-thread concurrent append between render and commit: m3 lands on t1 before commit.
    let proj2 = replay(&events);
    cursor.apply_delivery_delta(&proj2, &georg, &first.deltas["main"], now_ms);

    // m1 committed cleanly (digest still matched), while m2 and m3 remain unseen in poset order!
    let next = plan_default(&proj2, &cursor, &georg);
    assert_eq!(ids_of(&next), vec![m2, m3, x_t2]);

    // If a fork mutated m2 between render and commit, delta revalidation rejects m2 conservatively.
    let mut forked_cursor = cursor.clone();
    let forked_proj = replay(&history("FORKED m2"));
    forked_cursor.apply_delivery_delta(&forked_proj, &georg, &next.deltas["main"], now_ms);
    let retry = plan_default(&forked_proj, &forked_cursor, &georg);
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

    let events = [
        open_ev(t1, r, vec![], actor("alice"), "dev", "t1 root"),
        reply_ev(m1, r, vec![t1], actor("bob"), t1, "leaf m1"),
    ];
    let full_proj = replay(&events);
    let mut cursor = BoardCursor::empty(&georg, now_ms);
    let plan = plan_default(&full_proj, &cursor, &georg);
    assert_eq!(plan.items.len(), 2);

    // Before commit, a foreign fork trims leaf m1 while preserving root t1 unchanged.
    let trimmed_proj = replay(&events[..1]);
    cursor.apply_delivery_delta(&trimmed_proj, &georg, &plan.deltas["main"], now_ms);
    assert!(
        plan_default(&trimmed_proj, &cursor, &georg)
            .items
            .is_empty()
    );
}

#[test]
fn preview_byte_limit_preserves_whole_graphemes() {
    for cluster in ["👨‍👩‍👧‍👦", "e\u{301}", "🇳🇿", "👍🏽", "\r\n"] {
        let body = format!("a{cluster}b");
        for bytes in 1..=cluster.len() {
            assert_eq!(truncate_utf8_preview(&body, bytes), ("a", true));
        }
        assert_eq!(
            truncate_utf8_preview(&body, body.len() - 1),
            (&body[..body.len() - 1], true)
        );
        assert_eq!(
            truncate_utf8_preview(&body, body.len()),
            (body.as_str(), false)
        );
    }
}

#[test]
fn a_single_oversized_grapheme_still_advances_the_inbox_cursor() {
    let r = rep("aaaaaaaa");
    let now_ms = 18 * DAY_MS;
    let georg = BoardCaller::by_handle("georg").unwrap();
    let root = id_at(now_ms - HOUR_MS, 1);
    let body = format!("a{}", "\u{301}".repeat(INBOX_BODY_BUDGET_BYTES / 2));
    let projection = replay(&[open_ev(root, r, vec![], actor("alice"), "dev", &body)]);
    let mut cursor = BoardCursor::empty(&georg, now_ms);
    let plan = plan_default(&projection, &cursor, &georg);
    assert_eq!(ids_of(&plan), vec![root]);
    assert!(plan.items[0].truncated);
    assert_eq!(plan.items[0].body_preview.as_deref(), Some(""));
    cursor.apply_delivery_delta(&projection, &georg, &plan.deltas["main"], now_ms);
    assert!(plan_default(&projection, &cursor, &georg).items.is_empty());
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

    let mut events = vec![
        open_ev(t1, r, vec![], actor("alice"), "general", &huge_body),
        reply_ev(m1, r, vec![t1], actor("bob"), t1, &"a".repeat(20_000)),
        reply_ev(m2, r, vec![m1], actor("bob"), t1, small_body),
    ];
    let proj = replay(&events);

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

    let p2 = plan_default(&proj, &cursor, &georg);
    assert_eq!(ids_of(&p2), vec![m1, m2]);
    assert!(!p2.items[0].truncated);
    assert!(!p2.has_more);
    cursor.apply_delivery_delta(&proj, &georg, &p2.deltas["main"], now_ms);

    let m3 = id_at(now_ms - 30 * 60 * 1_000, 4);
    let m4 = id_at(now_ms - 20 * 60 * 1_000, 5);
    events.extend([
        reply_ev(m3, r, vec![m2], actor("bob"), t1, &"b".repeat(20_000)),
        reply_ev(m4, r, vec![m3], actor("bob"), t1, &"c".repeat(20_000)),
    ]);
    let proj_two_medium = replay(&events);
    let p3 = plan_default(&proj_two_medium, &cursor, &georg);
    assert_eq!(ids_of(&p3), vec![m3]);
    assert!(!p3.items[0].truncated);
    assert!(p3.has_more);
}

#[test]
fn mine_scope_delivers_only_personal_tiers_and_catches_up_skipped_threads_once_mentioned() {
    let r = rep("aaaaaaaa");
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
        mut events,
    ) = build_priority_fixture_events(now_ms);
    let proj = replay(&events);

    let mut cursor = BoardCursor::empty(&georg, now_ms);
    let mine_plan = plan_board_inbox_scoped(
        "main",
        &proj,
        &cursor,
        &georg,
        Some("beadroll"),
        InboxScope::Mine,
        InboxOptions::default(),
    );
    let delivered_threads: Vec<EventId> = mine_plan.items.iter().map(|it| it.thread_uid).collect();
    assert_eq!(
        delivered_threads,
        vec![t_await, t_await, t_mentioned, t_replied, t_participated]
    );
    assert_eq!(mine_plan.total_unseen, 5);
    assert!(!mine_plan.has_more);

    cursor.apply_delivery_delta(&proj, &georg, &mine_plan.deltas["main"], now_ms);
    let mine_again = plan_board_inbox_scoped(
        "main",
        &proj,
        &cursor,
        &georg,
        Some("beadroll"),
        InboxScope::Mine,
        InboxOptions::default(),
    );
    assert!(mine_again.items.is_empty());
    assert_eq!(mine_again.total_unseen, 0);

    // ProjectChannel and Elsewhere threads remain unread for an unscoped inbox read.
    let all_plan = plan_board_inbox(
        "main",
        &proj,
        &cursor,
        &georg,
        Some("beadroll"),
        InboxOptions::default(),
    );
    let remaining_threads: Vec<EventId> = all_plan.items.iter().map(|it| it.thread_uid).collect();
    assert_eq!(remaining_threads, vec![t_project, t_elsewhere]);

    // A later @mention on the skipped Elsewhere thread pulls in its earlier root in causal order.
    let mention_reply = id_at(now_ms - 1_000, 99);
    events.push(reply_ev(
        mention_reply,
        r,
        vec![t_elsewhere],
        actor("bob"),
        t_elsewhere,
        "looping in @georg",
    ));
    let updated_proj = replay(&events);
    let catchup = plan_board_inbox_scoped(
        "main",
        &updated_proj,
        &cursor,
        &georg,
        Some("beadroll"),
        InboxScope::Mine,
        InboxOptions::default(),
    );
    assert_eq!(ids_of(&catchup), vec![t_elsewhere, mention_reply]);
}

#[test]
fn mine_scope_keeps_mentioned_thread_eligible_across_paginated_follow_ups() {
    let r = rep("aaaaaaaa");
    let now_ms = 14 * DAY_MS;
    let georg = BoardCaller::by_handle("georg").unwrap();
    let root = id_at(now_ms - 3 * HOUR_MS, 1);
    let follow = id_at(now_ms - 2 * HOUR_MS, 2);
    let proj = replay(&[
        open_ev(root, r, vec![], actor("alice"), "general", "ping @georg"),
        reply_ev(
            follow,
            r,
            vec![root],
            actor("alice"),
            root,
            "ordinary follow-up without mention",
        ),
    ]);
    let page_opts = InboxOptions {
        limit: InboxLimit::from_cli(1),
        body_budget_bytes: INBOX_BODY_BUDGET_BYTES,
    };
    let mut cursor = BoardCursor::empty(&georg, now_ms);
    let page1 = plan_board_inbox_scoped(
        "main",
        &proj,
        &cursor,
        &georg,
        None,
        InboxScope::Mine,
        page_opts,
    );
    assert_eq!(ids_of(&page1), vec![root]);
    assert_eq!(page1.total_unseen, 2);
    assert!(page1.has_more);
    cursor.apply_delivery_delta(&proj, &georg, &page1.deltas["main"], now_ms);

    let page2 = plan_board_inbox_scoped(
        "main",
        &proj,
        &cursor,
        &georg,
        None,
        InboxScope::Mine,
        page_opts,
    );
    assert_eq!(ids_of(&page2), vec![follow]);
    assert_eq!(page2.total_unseen, 1);
    assert!(!page2.has_more);
}

#[test]
fn count_thread_unseen_tracks_messages_and_standalone_asks_without_counting_own_writes() {
    let r = rep("aaaaaaaa");
    let now_ms = 12 * DAY_MS;
    let georg = BoardCaller::by_handle("georg").unwrap();
    let (
        [
            t_await,
            _t_mentioned,
            _t_replied,
            t_participated,
            _t_project,
            t_elsewhere,
        ],
        proj,
    ) = build_priority_fixture(now_ms);

    let mut cursor = BoardCursor::empty(&georg, now_ms);
    assert_eq!(
        count_thread_unseen(&proj, &cursor, &georg, t_await),
        ThreadUnseen {
            messages: 1,
            awaits: 1,
        }
    );
    assert_eq!(
        count_thread_unseen(&proj, &cursor, &georg, t_participated),
        ThreadUnseen {
            messages: 1,
            awaits: 0,
        }
    );

    let plan = plan_board_inbox_scoped(
        "main",
        &proj,
        &cursor,
        &georg,
        Some("beadroll"),
        InboxScope::Mine,
        InboxOptions::default(),
    );
    cursor.apply_delivery_delta(&proj, &georg, &plan.deltas["main"], now_ms);
    assert!(count_thread_unseen(&proj, &cursor, &georg, t_await).is_empty());
    assert!(count_thread_unseen(&proj, &cursor, &georg, t_participated).is_empty());
    assert_eq!(
        count_thread_unseen(&proj, &cursor, &georg, t_elsewhere),
        ThreadUnseen {
            messages: 1,
            awaits: 0,
        }
    );

    // Retracted root hides the thread from unseen counts.
    let retract_id = id_at(now_ms - 500, 77);
    let retracted_proj = replay(&[
        open_ev(
            t_elsewhere,
            r,
            vec![],
            actor("alice"),
            "random",
            "elsewhere",
        ),
        retract_ev(
            retract_id,
            r,
            vec![t_elsewhere],
            actor("alice"),
            t_elsewhere,
            RetractState::Retracted,
        ),
    ]);
    assert!(count_thread_unseen(&retracted_proj, &cursor, &georg, t_elsewhere).is_empty());
}

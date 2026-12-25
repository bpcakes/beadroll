use super::tests::{
    DAY_MS, HOUR_MS, actor, id_at, ids_of, open_ev, rep, replay_events as replay, reply_ev,
};
use super::tests_inbox::build_priority_fixture_events;
use super::*;
use crate::id::EventId;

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

use super::tests::{
    DAY_MS, HOUR_MS, actor, encode, id_at, open_ev, rep, replay_events, reply_ev, retract_ev,
    status_ev,
};
use super::*;
use crate::board::event::{BoardEvent, BoardOp, RetractState, ThreadStatus};
use crate::board::journal::BoardJournal;
use crate::id::EventId;

fn ids_of(plan: &InboxPlan) -> Vec<EventId> {
    plan.items.iter().map(|item| item.event_id).collect()
}

#[test]
fn closed_thread_seeding_preserves_retracted_messages_and_encode_bounded_sheds_deps_first() {
    let r = rep("aaaaaaaa");
    let now_ms = 25 * DAY_MS;
    let georg = BoardCaller::by_handle("georg").unwrap();
    let t1 = id_at(now_ms - 4 * HOUR_MS, 1);
    let m1 = id_at(now_ms - 3 * HOUR_MS, 2);
    let ret1 = id_at(now_ms - 2 * HOUR_MS, 3);
    let close1 = id_at(now_ms - HOUR_MS, 4);
    let undo1 = id_at(now_ms - 30 * 60 * 1_000, 5);

    let closed_proj = replay_events(&[
        open_ev(t1, r, vec![], actor("alice"), "ops", "closed root"),
        reply_ev(m1, r, vec![t1], actor("bob"), t1, "hidden reply"),
        retract_ev(ret1, r, vec![m1], actor("bob"), m1, RetractState::Retracted),
        status_ev(
            close1,
            r,
            vec![ret1],
            actor("alice"),
            t1,
            ThreadStatus::Resolved,
        ),
    ]);
    let cursor = BoardCursor::seed_initial(&closed_proj, &georg, now_ms);
    assert!(cursor.threads[&t1].deferred_retracted.contains(&m1));
    let frontier =
        ThreadCursor::at_frontier(closed_proj.ancestry(), closed_proj.thread(t1).unwrap());
    assert_eq!(frontier.heads, cursor.threads[&t1].heads);
    assert_eq!(frontier.heads[0].id, close1);
    assert!(frontier.deferred_retracted.is_empty());

    let restored_proj = replay_events(&[
        open_ev(t1, r, vec![], actor("alice"), "ops", "closed root"),
        reply_ev(m1, r, vec![t1], actor("bob"), t1, "hidden reply"),
        retract_ev(ret1, r, vec![m1], actor("bob"), m1, RetractState::Retracted),
        status_ev(
            close1,
            r,
            vec![ret1],
            actor("alice"),
            t1,
            ThreadStatus::Resolved,
        ),
        retract_ev(
            undo1,
            r,
            vec![close1],
            actor("bob"),
            m1,
            RetractState::Active,
        ),
    ]);
    let plan = plan_board_inbox(
        "main",
        &restored_proj,
        &cursor,
        &georg,
        None,
        InboxOptions::default(),
    );
    assert_eq!(ids_of(&plan), vec![m1]);

    // encode_bounded tries Format::COMPACT with intact deps BEFORE shedding HeadRef::deps.
    let full = cursor.encode().unwrap();
    let heads = cursor.threads[&t1].heads.as_ptr();
    let (cursor, bytes) = cursor.encode_bounded(full.len()).unwrap();
    assert_eq!(bytes, full);
    assert_eq!(cursor.threads[&t1].heads.as_ptr(), heads);
    let (compact_persisted, compact_bytes) = cursor.encode_bounded(full.len() - 1).unwrap();
    assert!(!compact_persisted.threads[&t1].heads[0].deps.is_empty());
    assert_eq!(
        BoardCursor::decode(&compact_bytes).unwrap(),
        compact_persisted
    );

    // When even compact-with-deps does not fit, it sheds HeadRef::deps cleanly.
    let (shed_persisted, shed_bytes) = compact_persisted
        .encode_bounded(compact_bytes.len() - 1)
        .unwrap();
    let decoded = BoardCursor::decode(&shed_bytes).unwrap();
    assert_eq!(decoded, shed_persisted);
    assert!(decoded.threads.contains_key(&t1));
    assert!(decoded.threads[&t1].heads[0].deps.is_empty());
    assert!(decoded.threads[&t1].deferred_retracted.contains(&m1));
}

#[test]
fn multi_board_tie_breaks_by_alias_and_uses_per_board_callers() {
    let r = rep("aaaaaaaa");
    let now_ms = 12 * DAY_MS;
    let alice = BoardCaller::by_handle("alice").unwrap();
    let bob = BoardCaller::by_handle("bob").unwrap();
    let same_id = id_at(now_ms - 30 * 60 * 1_000, 1);
    let proj_a = replay_events(&[BoardEvent {
        id: same_id,
        replica: r,
        deps: vec![],
        actor: actor("bob"),
        op: BoardOp::ThreadOpen {
            channel: "ops".to_owned(),
            body: "for alice on alpha".to_owned(),
            kind: "fyi".to_owned(),
            awaiting: vec!["alice".to_owned()],
        },
    }]);
    let proj_b = replay_events(&[BoardEvent {
        id: same_id,
        replica: r,
        deps: vec![],
        actor: actor("alice"),
        op: BoardOp::ThreadOpen {
            channel: "ops".to_owned(),
            body: "for bob on beta".to_owned(),
            kind: "fyi".to_owned(),
            awaiting: vec!["bob".to_owned()],
        },
    }]);
    let cur_a = BoardCursor::empty(&alice, now_ms);
    let cur_b = BoardCursor::empty(&bob, now_ms);
    let multi = plan_multi_board_inbox(
        &[
            BoardInboxInput {
                board_alias: "beta",
                projection: &proj_b,
                cursor: &cur_b,
                caller: &bob,
            },
            BoardInboxInput {
                board_alias: "alpha",
                projection: &proj_a,
                cursor: &cur_a,
                caller: &alice,
            },
        ],
        None,
        InboxOptions::default(),
    );
    let aliases: Vec<&str> = multi
        .items
        .iter()
        .map(|it| it.board_alias.as_str())
        .collect();
    assert_eq!(aliases, vec!["alpha", "beta"]);
    assert!(
        multi
            .items
            .iter()
            .all(|it| it.priority == InboxPriority::AwaitingYou)
    );
}

#[test]
fn reclassified_unknown_moved_across_threads_by_fork_delivers_once() {
    let r = rep("aaaaaaaa");
    let now_ms = 38 * DAY_MS;
    let georg = BoardCaller::by_handle("georg").unwrap();
    let t_a = id_at(now_ms - 5 * HOUR_MS, 1);
    let t_b = id_at(now_ms - 4 * HOUR_MS, 2);
    let moved_id = id_at(now_ms - 3 * HOUR_MS, 3);
    let after_a = id_at(now_ms - 2 * HOUR_MS, 4);

    let mut pre = BoardJournal::new();
    pre.add_segment(
        &encode(&open_ev(t_a, r, vec![], actor("alice"), "dev", "thread A")),
        r,
        "seg",
    );
    pre.add_segment(
        &encode(&open_ev(
            t_b,
            r,
            vec![t_a],
            actor("alice"),
            "ops",
            "thread B",
        )),
        r,
        "seg",
    );
    let flaw_raw = format!(
        "{{\"v\":2,\"id\":\"{moved_id}\",\"replica\":\"{r}\",\"deps\":[\"{t_b}\"],\"actor\":{{\"name\":\"bob\"}},\"op\":\"future_op\",\"target\":\"{t_a}\",\"data\":{{}}}}\n"
    );
    pre.add_segment(flaw_raw.as_bytes(), r, "seg");
    pre.add_segment(
        &encode(&reply_ev(
            after_a,
            r,
            vec![moved_id],
            actor("carol"),
            t_a,
            "after flaw in A",
        )),
        r,
        "seg",
    );
    let pre_proj = pre.replay();

    let mut cursor = BoardCursor::empty(&georg, now_ms);
    let p1 = plan_board_inbox(
        "main",
        &pre_proj,
        &cursor,
        &georg,
        None,
        InboxOptions::default(),
    );
    cursor.apply_delivery_delta(&pre_proj, &georg, &p1.deltas["main"], now_ms);
    assert!(cursor.threads[&t_a].deferred_unknown.contains(&moved_id));

    let forked_proj = replay_events(&[
        open_ev(t_a, r, vec![], actor("alice"), "dev", "thread A"),
        open_ev(t_b, r, vec![t_a], actor("alice"), "ops", "thread B"),
        reply_ev(moved_id, r, vec![t_b], actor("bob"), t_b, "now in B"),
        reply_ev(
            after_a,
            r,
            vec![moved_id],
            actor("carol"),
            t_a,
            "after flaw in A",
        ),
    ]);
    let p2 = plan_board_inbox(
        "main",
        &forked_proj,
        &cursor,
        &georg,
        None,
        InboxOptions::default(),
    );
    assert!(ids_of(&p2).contains(&moved_id));
    cursor.apply_delivery_delta(&forked_proj, &georg, &p2.deltas["main"], now_ms);
    assert!(!cursor.threads[&t_a].deferred_unknown.contains(&moved_id));
    assert!(
        !cursor
            .threads
            .get(&t_b)
            .is_some_and(|tc| tc.deferred_unknown.contains(&moved_id))
    );
    assert!(
        plan_board_inbox(
            "main",
            &forked_proj,
            &cursor,
            &georg,
            None,
            InboxOptions::default()
        )
        .items
        .is_empty()
    );
}

fn build_unassigned_overflow_projections(
    now_ms: u64,
) -> (
    Vec<EventId>,
    crate::board::state::BoardProjection,
    crate::board::state::BoardProjection,
) {
    let r = rep("aaaaaaaa");
    let t1 = id_at(now_ms - 6 * HOUR_MS, 1);
    let mut pre = BoardJournal::new();
    pre.add_segment(
        &encode(&open_ev(t1, r, vec![], actor("alice"), "general", "root")),
        r,
        "seg",
    );
    let mut prev = t1;
    let mut flaws = Vec::new();
    for i in 0..3u16 {
        let fid = id_at(now_ms - 5 * HOUR_MS + u64::from(i) * 100, 10 + i);
        let raw = format!(
            "{{\"v\":2,\"id\":\"{fid}\",\"replica\":\"{r}\",\"deps\":[\"{prev}\"],\"actor\":{{\"name\":\"bob\"}},\"op\":\"future_op\",\"target\":null,\"data\":{{}}}}\n"
        );
        pre.add_segment(raw.as_bytes(), r, "seg");
        flaws.push(fid);
        prev = fid;
    }
    let m_tail = id_at(now_ms - 4 * HOUR_MS, 20);
    pre.add_segment(
        &encode(&reply_ev(
            m_tail,
            r,
            vec![prev],
            actor("carol"),
            t1,
            "after overflowed flaws",
        )),
        r,
        "seg",
    );
    let upgraded_proj = replay_events(&[
        open_ev(t1, r, vec![], actor("alice"), "general", "root"),
        reply_ev(flaws[0], r, vec![t1], actor("bob"), t1, "upgraded flaw 0"),
        reply_ev(
            flaws[1],
            r,
            vec![flaws[0]],
            actor("bob"),
            t1,
            "upgraded flaw 1",
        ),
        reply_ev(
            flaws[2],
            r,
            vec![flaws[1]],
            actor("bob"),
            t1,
            "upgraded flaw 2",
        ),
        reply_ev(
            m_tail,
            r,
            vec![flaws[2]],
            actor("carol"),
            t1,
            "after overflowed flaws",
        ),
    ]);
    (flaws, pre.replay(), upgraded_proj)
}

#[test]
fn deferred_cap_overflow_terminates_and_redelivers_on_undo_or_upgrade() {
    let now_ms = 40 * DAY_MS;
    let georg = BoardCaller::by_handle("georg").unwrap();
    let tight_caps = DeliveryCaps {
        max_deferred_per_thread: 1,
        max_unassigned_unknown: 1,
    };
    let (unassigned_flaws, pre_proj, upgraded_proj) = build_unassigned_overflow_projections(now_ms);

    let mut cursor = BoardCursor::empty(&georg, now_ms);
    let mut rounds = 0;
    loop {
        rounds += 1;
        assert!(rounds <= 4, "overflow inbox loop did not terminate");
        let plan = plan_board_inbox(
            "main",
            &pre_proj,
            &cursor,
            &georg,
            None,
            InboxOptions::default(),
        );
        if plan.items.is_empty() {
            assert!(!plan.has_more);
            break;
        }
        cursor.apply_delivery_delta_with_caps(
            &pre_proj,
            &georg,
            &plan.deltas["main"],
            now_ms,
            tight_caps,
        );
    }
    assert!(cursor.unassigned_unknown.is_empty());
    assert!(cursor.unassigned_unknown_overflow_digest.is_some());

    let after_upgrade = plan_board_inbox(
        "main",
        &upgraded_proj,
        &cursor,
        &georg,
        None,
        InboxOptions::default(),
    );
    let delivered = ids_of(&after_upgrade);
    assert!(delivered.contains(&unassigned_flaws[0]));
    assert!(delivered.contains(&unassigned_flaws[2]));
    cursor.apply_delivery_delta_with_caps(
        &upgraded_proj,
        &georg,
        &after_upgrade.deltas["main"],
        now_ms,
        tight_caps,
    );
    assert!(cursor.unassigned_unknown_overflow_digest.is_none());
    assert!(
        plan_board_inbox(
            "main",
            &upgraded_proj,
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
fn retracted_cap_overflow_terminates_and_redelivers_on_undo() {
    let r = rep("aaaaaaaa");
    let now_ms = 40 * DAY_MS;
    let georg = BoardCaller::by_handle("georg").unwrap();
    let tight_caps = DeliveryCaps {
        max_deferred_per_thread: 1,
        max_unassigned_unknown: 1,
    };
    let t1 = id_at(now_ms - 6 * HOUR_MS, 1);
    let m_r1 = id_at(now_ms - 3 * HOUR_MS, 30);
    let ret_r1 = id_at(now_ms - 3 * HOUR_MS + 10, 31);
    let m_r2 = id_at(now_ms - 3 * HOUR_MS + 20, 32);
    let ret_r2 = id_at(now_ms - 3 * HOUR_MS + 30, 33);
    let m_after = id_at(now_ms - 2 * HOUR_MS, 34);
    let undo_r1 = id_at(now_ms - HOUR_MS, 35);
    let mut evs = vec![
        open_ev(t1, r, vec![], actor("alice"), "general", "root"),
        reply_ev(m_r1, r, vec![t1], actor("bob"), t1, "ret 1"),
        retract_ev(
            ret_r1,
            r,
            vec![m_r1],
            actor("bob"),
            m_r1,
            RetractState::Retracted,
        ),
        reply_ev(m_r2, r, vec![ret_r1], actor("bob"), t1, "ret 2"),
        retract_ev(
            ret_r2,
            r,
            vec![m_r2],
            actor("bob"),
            m_r2,
            RetractState::Retracted,
        ),
        reply_ev(
            m_after,
            r,
            vec![ret_r2],
            actor("carol"),
            t1,
            "after two rets",
        ),
    ];
    let ret_proj = replay_events(&evs);
    let mut ret_cursor = BoardCursor::empty(&georg, now_ms);
    let pr1 = plan_board_inbox(
        "main",
        &ret_proj,
        &ret_cursor,
        &georg,
        None,
        InboxOptions::default(),
    );
    ret_cursor.apply_delivery_delta_with_caps(
        &ret_proj,
        &georg,
        &pr1.deltas["main"],
        now_ms,
        tight_caps,
    );
    assert!(ret_cursor.threads[&t1].retracted_overflow_digest.is_some());
    assert!(
        plan_board_inbox(
            "main",
            &ret_proj,
            &ret_cursor,
            &georg,
            None,
            InboxOptions::default()
        )
        .items
        .is_empty()
    );

    evs.push(retract_ev(
        undo_r1,
        r,
        vec![m_after],
        actor("bob"),
        m_r1,
        RetractState::Active,
    ));
    let undone_proj = replay_events(&evs);
    let pr2 = plan_board_inbox(
        "main",
        &undone_proj,
        &ret_cursor,
        &georg,
        None,
        InboxOptions::default(),
    );
    assert!(ids_of(&pr2).contains(&m_r1));
}

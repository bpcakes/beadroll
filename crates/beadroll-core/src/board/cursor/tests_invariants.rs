use super::tests::{
    DAY_MS, HOUR_MS, actor, encode, id_at, open_ev, rep, replay_events, reply_ev, retract_ev,
};
use super::*;
use crate::board::event::{
    AwaitAnswerKind, BoardEvent, BoardOp, ClearAwaiting, MessageAwaitDelta, RetractState,
    ThreadAwaitDelta,
};
use crate::board::journal::BoardJournal;
use crate::id::EventId;

fn ids_of(plan: &InboxPlan) -> Vec<EventId> {
    plan.items.iter().map(|item| item.event_id).collect()
}

fn plan_default(proj: &BoardProjection, cursor: &BoardCursor, caller: &BoardCaller) -> InboxPlan {
    plan_board_inbox("main", proj, cursor, caller, None, InboxOptions::default())
}

#[test]
fn foreign_fork_replace_and_revert_does_not_erase_deferred_retracted_message() {
    let r = rep("aaaaaaaa");
    let now_ms = 50 * DAY_MS;
    let alice = BoardCaller::by_handle("alice").unwrap();
    let t_a = id_at(now_ms - 6 * HOUR_MS, 1);
    let t_b = id_at(now_ms - 6 * HOUR_MS + 10, 2);
    let m = id_at(now_ms - 5 * HOUR_MS, 3);
    let ret = id_at(now_ms - 4 * HOUR_MS, 4);
    let h = id_at(now_ms - 3 * HOUR_MS, 5);
    let undo = id_at(now_ms - 2 * HOUR_MS, 6);

    let orig = replay_events(&[
        open_ev(t_a, r, vec![], actor("alice"), "dev", "A"),
        open_ev(t_b, r, vec![t_a], actor("alice"), "ops", "B"),
        reply_ev(m, r, vec![t_b], actor("bob"), t_a, "secret M"),
        retract_ev(ret, r, vec![m], actor("bob"), m, RetractState::Retracted),
        reply_ev(h, r, vec![ret], actor("carol"), t_a, "visible H"),
    ]);
    let mut cursor = BoardCursor::empty(&alice, now_ms);
    let p1 = plan_board_inbox(
        "main",
        &orig,
        &cursor,
        &alice,
        None,
        InboxOptions::default(),
    );
    assert_eq!(ids_of(&p1), vec![h]);
    cursor.apply_delivery_delta(&orig, &alice, &p1.deltas["main"], now_ms);
    assert!(cursor.threads[&t_a].deferred_retracted.contains(&m));

    // Foreign fork replaces M into thread B and drops R, H.
    let forked = replay_events(&[
        open_ev(t_a, r, vec![], actor("alice"), "dev", "A"),
        open_ev(t_b, r, vec![t_a], actor("alice"), "ops", "B"),
        reply_ev(m, r, vec![t_b], actor("bob"), t_b, "replacement M in B"),
    ]);
    let p2 = plan_board_inbox(
        "main",
        &forked,
        &cursor,
        &alice,
        None,
        InboxOptions::default(),
    );
    assert_eq!(ids_of(&p2), vec![m]);
    cursor.apply_delivery_delta(&forked, &alice, &p2.deltas["main"], now_ms);
    // Thread A's invalid head H must have been normalized away during commit.
    assert!(
        cursor
            .threads
            .get(&t_a)
            .is_none_or(|tc| tc.heads.is_empty())
    );

    // Original history returns + undo(R): original M in A MUST still be delivered.
    let reverted = replay_events(&[
        open_ev(t_a, r, vec![], actor("alice"), "dev", "A"),
        open_ev(t_b, r, vec![t_a], actor("alice"), "ops", "B"),
        reply_ev(m, r, vec![t_b], actor("bob"), t_a, "secret M"),
        retract_ev(ret, r, vec![m], actor("bob"), m, RetractState::Retracted),
        reply_ev(h, r, vec![ret], actor("carol"), t_a, "visible H"),
        retract_ev(undo, r, vec![h], actor("bob"), m, RetractState::Active),
    ]);
    let p3 = plan_board_inbox(
        "main",
        &reverted,
        &cursor,
        &alice,
        None,
        InboxOptions::default(),
    );
    assert!(ids_of(&p3).contains(&m));
}

#[test]
fn concurrent_answer_retraction_between_plan_and_commit_preserves_standalone_await() {
    let r = rep("aaaaaaaa");
    let now_ms = 55 * DAY_MS;
    let alice = BoardCaller::by_handle("alice").unwrap();
    let t = id_at(now_ms - 5 * HOUR_MS, 1);
    let ask = id_at(now_ms - 4 * HOUR_MS, 2);
    let ans = id_at(now_ms - 3 * HOUR_MS, 3);
    let h = id_at(now_ms - 2 * HOUR_MS, 4);
    let ret_ans = id_at(now_ms - HOUR_MS, 5);

    let ask_ev = BoardEvent {
        id: ask,
        replica: r,
        deps: vec![t],
        actor: actor("bob"),
        op: BoardOp::ThreadAwait {
            thread_uid: t,
            delta: ThreadAwaitDelta {
                await_replace: None,
                await_add: vec!["alice".to_owned()],
                await_clear: ClearAwaiting::Keep,
                kind: None,
            },
        },
    };
    let ans_ev = BoardEvent {
        id: ans,
        replica: r,
        deps: vec![ask],
        actor: actor("alice"),
        op: BoardOp::MessageAdd {
            thread_uid: t,
            body: "answer".to_owned(),
            reply_to: None,
            await_delta: MessageAwaitDelta {
                await_answer: Some(AwaitAnswerKind::Explicit),
                await_add: Vec::new(),
                await_clear: ClearAwaiting::Keep,
            },
        },
    };
    let mut evs = vec![
        open_ev(t, r, vec![], actor("alice"), "dev", "root"),
        ask_ev,
        ans_ev,
        reply_ev(h, r, vec![ans], actor("bob"), t, "follow-up"),
    ];
    let at_plan = replay_events(&evs);
    let mut cursor = BoardCursor::empty(&alice, now_ms);
    let plan = plan_default(&at_plan, &cursor, &alice);
    assert_eq!(ids_of(&plan), vec![h]);

    // Between plan and commit, alice retracts her answer, restoring ask's explicit awaiting tag.
    evs.push(retract_ev(
        ret_ans,
        r,
        vec![h],
        actor("alice"),
        ans,
        RetractState::Retracted,
    ));
    let at_commit = replay_events(&evs);
    cursor.apply_delivery_delta(&at_commit, &alice, &plan.deltas["main"], now_ms);
    assert!(cursor.threads[&t].deferred_unknown.contains(&ask));

    // Even if Alice restores her answer (making ask temporarily inactive) and commits an empty
    // delta, ask MUST stay deferred so a second retraction still delivers it.
    let restore_ans = id_at(now_ms - 30 * 60 * 1_000, 6);
    let retract_again = id_at(now_ms - 10 * 60 * 1_000, 7);
    evs.push(retract_ev(
        restore_ans,
        r,
        vec![ret_ans],
        actor("alice"),
        ans,
        RetractState::Active,
    ));
    let restored = replay_events(&evs);
    let idle = plan_default(&restored, &cursor, &alice);
    assert!(idle.items.is_empty());
    cursor.apply_delivery_delta(&restored, &alice, &idle.deltas["main"], now_ms);
    assert!(cursor.threads[&t].deferred_unknown.contains(&ask));

    evs.push(retract_ev(
        retract_again,
        r,
        vec![restore_ans],
        actor("alice"),
        ans,
        RetractState::Retracted,
    ));
    let retracted_again = replay_events(&evs);
    let next = plan_default(&retracted_again, &cursor, &alice);
    assert_eq!(ids_of(&next), vec![ask]);
}

#[test]
fn overflow_invalidation_preserves_baseline_and_double_cap_uses_post_mutation_coverage() {
    let r = rep("aaaaaaaa");
    let now_ms = 60 * DAY_MS;
    let georg = BoardCaller::by_handle("georg").unwrap();
    let caps = DeliveryCaps {
        max_deferred_per_thread: 1,
        max_unassigned_unknown: 1,
    };

    // Part A: Thread overflow invalidation MUST NOT wipe global baseline_heads for unrelated thread A.
    let t_old = id_at(now_ms - 3 * DAY_MS, 1);
    let t_ovf = id_at(now_ms - 3 * DAY_MS + 100, 2);
    let f1 = id_at(now_ms - 2 * HOUR_MS, 3);
    let f2 = id_at(now_ms - 2 * HOUR_MS + 10, 4);
    let tail = id_at(now_ms - HOUR_MS, 5);
    let mut j = BoardJournal::new();
    j.add_segment(
        &encode(&open_ev(t_old, r, vec![], actor("alice"), "ops", "old A")),
        r,
        "seg",
    );
    j.add_segment(
        &encode(&open_ev(
            t_ovf,
            r,
            vec![t_old],
            actor("alice"),
            "dev",
            "old T",
        )),
        r,
        "seg",
    );
    for (fid, dep) in [(f1, t_ovf), (f2, f1)] {
        let raw = format!(
            "{{\"v\":2,\"id\":\"{fid}\",\"replica\":\"{r}\",\"deps\":[\"{dep}\"],\"actor\":{{\"name\":\"bob\"}},\"op\":\"future_op\",\"target\":\"{t_ovf}\",\"data\":{{}}}}\n"
        );
        j.add_segment(raw.as_bytes(), r, "seg");
    }
    j.add_segment(
        &encode(&reply_ev(tail, r, vec![f2], actor("carol"), t_ovf, "tail")),
        r,
        "seg",
    );
    let pre_proj = j.replay();
    let mut cursor = BoardCursor::seed_initial(&pre_proj, &georg, now_ms);
    assert_eq!(cursor.baseline_heads.len(), 1);
    let p1 = plan_board_inbox(
        "main",
        &pre_proj,
        &cursor,
        &georg,
        None,
        InboxOptions::default(),
    );
    assert_eq!(ids_of(&p1), vec![tail]);
    cursor.apply_delivery_delta_with_caps(&pre_proj, &georg, &p1.deltas["main"], now_ms, caps);
    assert!(cursor.threads[&t_ovf].unknown_overflow_digest.is_some());

    // Upgrade f1/f2: only t_ovf invalidates; baseline_heads still covers t_old!
    let upgraded = replay_events(&[
        open_ev(t_old, r, vec![], actor("alice"), "ops", "old A"),
        open_ev(t_ovf, r, vec![t_old], actor("alice"), "dev", "old T"),
        reply_ev(f1, r, vec![t_ovf], actor("bob"), t_ovf, "up 1"),
        reply_ev(f2, r, vec![f1], actor("bob"), t_ovf, "up 2"),
        reply_ev(tail, r, vec![f2], actor("carol"), t_ovf, "tail"),
    ]);
    let p2 = plan_board_inbox(
        "main",
        &upgraded,
        &cursor,
        &georg,
        None,
        InboxOptions::default(),
    );
    assert!(!ids_of(&p2).contains(&t_old));
    assert!(ids_of(&p2).contains(&f1));
    cursor.apply_delivery_delta_with_caps(&upgraded, &georg, &p2.deltas["main"], now_ms, caps);
    assert_eq!(cursor.baseline_heads.len(), 1);
    assert!(
        plan_board_inbox(
            "main",
            &upgraded,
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
fn double_cap_overflow_uses_post_mutation_coverage_without_wiping_other_threads() {
    let r = rep("aaaaaaaa");
    let now_ms = 60 * DAY_MS;
    let georg = BoardCaller::by_handle("georg").unwrap();
    let caps = DeliveryCaps {
        max_deferred_per_thread: 1,
        max_unassigned_unknown: 1,
    };

    // Simultaneous retracted-cap head clear in T1 + unassigned-cap overflow MUST NOT
    // compute stale unassigned digest that wipes unrelated thread T2 on next plan.
    let t1 = id_at(now_ms - 5 * HOUR_MS, 20);
    let t2 = id_at(now_ms - 5 * HOUR_MS + 10, 21);
    let m1 = id_at(now_ms - 4 * HOUR_MS, 22);
    let r1 = id_at(now_ms - 4 * HOUR_MS + 1, 23);
    let m2 = id_at(now_ms - 4 * HOUR_MS + 2, 24);
    let r2 = id_at(now_ms - 4 * HOUR_MS + 3, 25);
    let u1 = id_at(now_ms - 3 * HOUR_MS, 26);
    let u2 = id_at(now_ms - 3 * HOUR_MS + 1, 27);
    let mt = id_at(now_ms - 2 * HOUR_MS, 28);
    let undo1 = id_at(now_ms - HOUR_MS, 29);
    let undo2 = id_at(now_ms - HOUR_MS + 1, 30);

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum UndoState {
        Without,
        With,
    }
    let build_double = |undos: UndoState| {
        let mut dj = BoardJournal::new();
        for ev in [
            open_ev(t1, r, vec![], actor("alice"), "dev", "T1"),
            open_ev(t2, r, vec![], actor("alice"), "ops", "T2"),
            reply_ev(m1, r, vec![t1], actor("bob"), t1, "m1"),
            retract_ev(r1, r, vec![m1], actor("bob"), m1, RetractState::Retracted),
            reply_ev(m2, r, vec![r1], actor("bob"), t1, "m2"),
            retract_ev(r2, r, vec![m2], actor("bob"), m2, RetractState::Retracted),
        ] {
            dj.add_segment(&encode(&ev), r, "seg");
        }
        for (uid, dep) in [(u1, r2), (u2, u1)] {
            let raw = format!(
                "{{\"v\":2,\"id\":\"{uid}\",\"replica\":\"{r}\",\"deps\":[\"{dep}\"],\"actor\":{{\"name\":\"bob\"}},\"op\":\"future_op\",\"target\":null,\"data\":{{}}}}\n"
            );
            dj.add_segment(raw.as_bytes(), r, "seg");
        }
        dj.add_segment(
            &encode(&reply_ev(mt, r, vec![u2], actor("carol"), t1, "mt")),
            r,
            "seg",
        );
        if undos == UndoState::With {
            dj.add_segment(
                &encode(&retract_ev(
                    undo1,
                    r,
                    vec![mt],
                    actor("bob"),
                    m1,
                    RetractState::Active,
                )),
                r,
                "seg",
            );
            dj.add_segment(
                &encode(&retract_ev(
                    undo2,
                    r,
                    vec![undo1],
                    actor("bob"),
                    m2,
                    RetractState::Active,
                )),
                r,
                "seg",
            );
        }
        dj.replay()
    };

    let dp1 = build_double(UndoState::Without);
    let dp2 = build_double(UndoState::With);
    let mut dcur = BoardCursor::empty(&georg, now_ms);
    let dplan = plan_board_inbox("main", &dp1, &dcur, &georg, None, InboxOptions::default());
    dcur.apply_delivery_delta_with_caps(&dp2, &georg, &dplan.deltas["main"], now_ms, caps);
    // Headless T1 must be pruned completely (no residual deferred entries), and T2 stays covered.
    assert!(!dcur.threads.contains_key(&t1));
    let dnext = plan_board_inbox("main", &dp2, &dcur, &georg, None, InboxOptions::default());
    assert!(!ids_of(&dnext).contains(&t2));
}

#[test]
fn unassigned_flaw_repartitioned_when_target_resolves_and_encode_bounded_never_starves() {
    let r = rep("aaaaaaaa");
    let now_ms = 65 * DAY_MS;
    let georg = BoardCaller::by_handle("georg").unwrap();
    let caps = DeliveryCaps {
        max_deferred_per_thread: 8,
        max_unassigned_unknown: 1,
    };
    let t = id_at(now_ms - 5 * HOUR_MS, 1);
    let m = id_at(now_ms - 4 * HOUR_MS, 2);
    let f = id_at(now_ms - 3 * HOUR_MS, 3);
    let h = id_at(now_ms - 2 * HOUR_MS, 4);
    let g = id_at(now_ms - HOUR_MS, 5);
    let h2 = id_at(now_ms - 30 * 60 * 1_000, 6);

    // Step 1: M and F(target=M) are both unknown; H covers them -> F enters unassigned_unknown.
    let mut j1 = BoardJournal::new();
    j1.add_segment(
        &encode(&open_ev(t, r, vec![], actor("alice"), "dev", "root")),
        r,
        "seg",
    );
    j1.add_segment(
        format!("{{\"v\":2,\"id\":\"{m}\",\"replica\":\"{r}\",\"deps\":[\"{t}\"],\"actor\":{{\"name\":\"bob\"}},\"op\":\"future_op\",\"target\":\"{t}\",\"data\":{{}}}}\n").as_bytes(),
        r,
        "seg",
    );
    j1.add_segment(
        format!("{{\"v\":2,\"id\":\"{f}\",\"replica\":\"{r}\",\"deps\":[\"{m}\"],\"actor\":{{\"name\":\"bob\"}},\"op\":\"future_op\",\"target\":\"{m}\",\"data\":{{}}}}\n").as_bytes(),
        r,
        "seg",
    );
    j1.add_segment(
        &encode(&reply_ev(h, r, vec![f], actor("carol"), t, "H")),
        r,
        "seg",
    );
    let proj1 = j1.replay();
    let mut cursor = BoardCursor::empty(&georg, now_ms);
    let p1 = plan_board_inbox(
        "main",
        &proj1,
        &cursor,
        &georg,
        None,
        InboxOptions::default(),
    );
    cursor.apply_delivery_delta_with_caps(&proj1, &georg, &p1.deltas["main"], now_ms, caps);
    assert!(cursor.unassigned_unknown.contains(&f));

    // Step 2: M upgrades to a message in T, F stays Flaw (target now resolves to T), plus G arrives.
    let mut j2 = BoardJournal::new();
    for ev in [
        open_ev(t, r, vec![], actor("alice"), "dev", "root"),
        reply_ev(m, r, vec![t], actor("bob"), t, "upgraded M"),
    ] {
        j2.add_segment(&encode(&ev), r, "seg");
    }
    j2.add_segment(
        format!("{{\"v\":2,\"id\":\"{f}\",\"replica\":\"{r}\",\"deps\":[\"{m}\"],\"actor\":{{\"name\":\"bob\"}},\"op\":\"future_op\",\"target\":\"{m}\",\"data\":{{}}}}\n").as_bytes(),
        r,
        "seg",
    );
    j2.add_segment(
        &encode(&reply_ev(h, r, vec![f], actor("carol"), t, "H")),
        r,
        "seg",
    );
    j2.add_segment(
        format!("{{\"v\":2,\"id\":\"{g}\",\"replica\":\"{r}\",\"deps\":[\"{h}\"],\"actor\":{{\"name\":\"bob\"}},\"op\":\"future_op\",\"target\":null,\"data\":{{}}}}\n").as_bytes(),
        r,
        "seg",
    );
    j2.add_segment(
        &encode(&reply_ev(h2, r, vec![g], actor("carol"), t, "H2")),
        r,
        "seg",
    );
    let proj2 = j2.replay();
    let p2 = plan_board_inbox(
        "main",
        &proj2,
        &cursor,
        &georg,
        None,
        InboxOptions::default(),
    );
    cursor.apply_delivery_delta_with_caps(&proj2, &georg, &p2.deltas["main"], now_ms, caps);
    // F was repartitioned into thread T's deferred_unknown rather than dropped by unassigned compaction!
    assert!(cursor.threads[&t].deferred_unknown.contains(&f));

    // Step 3: encode_bounded returns TooLarge instead of dropping threads and starving delivery.
    assert!(matches!(
        cursor.encode_bounded(16),
        Err(CursorError::TooLarge { max_bytes: 16 })
    ));
}

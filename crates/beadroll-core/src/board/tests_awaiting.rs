use std::collections::BTreeMap;

use super::tests::{ev_id, msg_ev, open_ev, rep};
use super::tests_replay::all_topo_orders;
use super::*;
use crate::id::EventId;

fn assert_all_orders_converge(events: &[BoardEvent]) -> BoardProjection {
    let mut journal = BoardJournal::new();
    let mut deps_map: BTreeMap<EventId, Vec<EventId>> = BTreeMap::new();
    let mut nodes = Vec::new();
    for ev in events {
        nodes.push(ev.id);
        deps_map.insert(ev.id, ev.deps.clone());
        journal.add_segment(&encode_board_event(ev).unwrap(), ev.replica, "seg");
    }
    let baseline = journal.replay();
    let orders = all_topo_orders(&nodes, &deps_map);
    assert!(!orders.is_empty());
    for order in orders {
        let proj = journal.replay_with_order(&order);
        assert_eq!(proj.threads(), baseline.threads());
        assert_eq!(proj.messages(), baseline.messages());
        assert_eq!(proj.history_digest(), baseline.history_digest());
    }
    baseline
}

fn ans_delta(answer: AwaitAnswerKind, add: &[&str]) -> MessageAwaitDelta {
    MessageAwaitDelta {
        await_answer: Some(answer),
        await_add: add.iter().map(|s| (*s).to_owned()).collect(),
        await_clear: ClearAwaiting::Keep,
    }
}

fn ask_ev(
    id: EventId,
    replica: crate::id::ReplicaId,
    deps: Vec<EventId>,
    actor: &str,
    thread_uid: EventId,
    replace: Option<&[&str]>,
    add: &[&str],
) -> BoardEvent {
    BoardEvent {
        id,
        replica,
        deps,
        actor: ActorMeta::named(actor),
        op: BoardOp::ThreadAwait {
            thread_uid,
            delta: ThreadAwaitDelta {
                await_replace: replace.map(|ks| ks.iter().map(|s| (*s).to_owned()).collect()),
                await_add: add.iter().map(|s| (*s).to_owned()).collect(),
                await_clear: ClearAwaiting::Keep,
                kind: None,
            },
        },
    }
}

#[test]
fn concurrent_co_approvers_per_requester_deferral_and_no_ping_pong_across_all_orders() {
    let (r_a, r_b, r_anna, r_georg, r_carol) = (
        rep("11111111"),
        rep("22222222"),
        rep("33333333"),
        rep("44444444"),
        rep("55555555"),
    );
    let (t, ask_carol, anna_reply, carol_reply, georg_reply, ack) = (
        ev_id(1_000, 1),
        ev_id(1_100, 2),
        ev_id(1_200, 3),
        ev_id(1_300, 4),
        ev_id(1_400, 5),
        ev_id(1_500, 6),
    );

    let mut events = vec![
        open_ev(
            t,
            (r_a, "orch-alpha"),
            vec![],
            "alpha/decisions",
            "Ship?",
            "approval",
            &["anna", "georg"],
        ),
        ask_ev(ask_carol, r_b, vec![t], "orch-beta", t, None, &["carol"]),
        msg_ev(
            anna_reply,
            (r_anna, "anna"),
            vec![t],
            t,
            "Anna ok",
            None,
            ans_delta(AwaitAnswerKind::Explicit, &[]),
        ),
        msg_ev(
            carol_reply,
            (r_carol, "carol"),
            vec![ask_carol],
            t,
            "Carol ok",
            None,
            ans_delta(AwaitAnswerKind::Explicit, &[]),
        ),
    ];
    let mid = assert_all_orders_converge(&events);
    assert!(mid.pending_for("anna").is_empty() && mid.pending_for("carol").is_empty());
    assert_eq!(mid.pending_for("georg")[0].earliest_at_ms, 1_000);
    assert_eq!(
        mid.pending_for("georg")[0].actionable.tags[0].by,
        "orch-alpha"
    );
    assert!(mid.pending_for("orch-alpha").is_empty());
    assert_eq!(
        mid.pending_for("orch-beta")[0].actionable.answer_kind,
        Some(AwaitAnswerKind::Auto)
    );

    events.push(msg_ev(
        georg_reply,
        (r_georg, "georg"),
        vec![t],
        t,
        "Georg ok",
        None,
        ans_delta(AwaitAnswerKind::Explicit, &[]),
    ));
    let done = assert_all_orders_converge(&events);
    let orch = done.pending_for("orch-alpha");
    assert_eq!(orch.len(), 1);
    assert_eq!(orch[0].earliest_at_ms, 1_200);
    assert_eq!(orch[0].actionable.answer_kind, Some(AwaitAnswerKind::Auto));
    assert_eq!(orch[0].actionable.tags.len(), 2);

    events.push(msg_ev(
        ack,
        (r_a, "orch-alpha"),
        vec![anna_reply, georg_reply],
        t,
        "Shipping now",
        None,
        ans_delta(AwaitAnswerKind::Auto, &[]),
    ));
    let settled = assert_all_orders_converge(&events);
    assert!(settled.pending_for("orch-alpha").is_empty());
    assert!(settled.pending_for("anna").is_empty() && settled.pending_for("georg").is_empty());
}

#[test]
fn reciprocal_reply_ask_and_concurrent_ask_converge_across_all_orders() {
    let (r1, r2, r3) = (rep("11111111"), rep("22222222"), rep("33333333"));
    let (t, georg_reciprocal, concurrent_ask, q_answer) = (
        ev_id(2_000, 1),
        ev_id(2_100, 2),
        ev_id(2_200, 3),
        ev_id(2_300, 4),
    );
    let mut events = vec![
        open_ev(
            t,
            (r1, "q"),
            vec![],
            "decisions",
            "Option A or B?",
            "decision",
            &["georg"],
        ),
        msg_ev(
            georg_reciprocal,
            (r2, "georg"),
            vec![t],
            t,
            "Need cost breakdown first",
            None,
            ans_delta(AwaitAnswerKind::Explicit, &["q"]),
        ),
        ask_ev(
            concurrent_ask,
            r3,
            vec![t],
            "lead",
            t,
            Some(&["georg"]),
            &["carol"],
        ),
    ];
    let mid = assert_all_orders_converge(&events);
    let thread = mid.thread(t).unwrap();
    assert!(thread.awaiting.explicit["q"].contains_key(&georg_reciprocal));
    assert!(thread.awaiting.auto["q"].contains_key(&georg_reciprocal));
    assert_eq!(
        mid.actionable_for(t, "q").answer_kind,
        Some(AwaitAnswerKind::Both)
    );
    assert_eq!(mid.pending_for("carol").len(), 1);
    assert!(mid.pending_for("georg").is_empty());

    events.push(msg_ev(
        q_answer,
        (r1, "q"),
        vec![georg_reciprocal, concurrent_ask],
        t,
        "Cost is $5",
        None,
        ans_delta(AwaitAnswerKind::Both, &[]),
    ));
    let final_proj = assert_all_orders_converge(&events);
    assert!(final_proj.pending_for("q").is_empty());
    assert_eq!(
        final_proj.actionable_for(t, "georg").answer_kind,
        Some(AwaitAnswerKind::Auto)
    );
    assert_eq!(final_proj.pending_for("carol").len(), 1);
}

#[test]
fn concurrent_answers_and_resolve_converge_across_all_orders() {
    let (r1, r2, r3) = (rep("11111111"), rep("22222222"), rep("33333333"));
    let (t, ans1, ans2, res) = (
        ev_id(3_000, 1),
        ev_id(3_100, 2),
        ev_id(3_200, 3),
        ev_id(3_300, 4),
    );
    let proj = assert_all_orders_converge(&[
        open_ev(
            t,
            (r1, "q"),
            vec![],
            "general",
            "ping",
            "question",
            &["georg"],
        ),
        msg_ev(
            ans1,
            (r2, "georg"),
            vec![t],
            t,
            "ans1",
            None,
            ans_delta(AwaitAnswerKind::Explicit, &[]),
        ),
        msg_ev(
            ans2,
            (r3, "georg"),
            vec![t],
            t,
            "ans2",
            None,
            ans_delta(AwaitAnswerKind::Explicit, &[]),
        ),
        BoardEvent {
            id: res,
            replica: r1,
            deps: vec![t],
            actor: ActorMeta::named("q"),
            op: BoardOp::ThreadStatus {
                thread_uid: t,
                status: ThreadStatus::Resolved,
                reason: None,
            },
        },
    ]);
    assert!(proj.thread(t).unwrap().awaiting.explicit.is_empty());
    assert_eq!(proj.thread(t).unwrap().awaiting.auto["q"].len(), 2);
}

#[test]
fn retracting_earlier_answer_preserves_q_return_via_later_answer_and_supports_undo() {
    let r = rep("aaaaaaaa");
    let (t, x, r_ask, y, retract_x, undo_x) = (
        ev_id(4_000, 1),
        ev_id(4_100, 2),
        ev_id(4_200, 3),
        ev_id(4_300, 4),
        ev_id(4_400, 5),
        ev_id(4_500, 6),
    );

    let mut events = vec![
        open_ev(
            t,
            (r, "q"),
            vec![],
            "general",
            "Q asks",
            "question",
            &["georg"],
        ),
        msg_ev(
            x,
            (r, "georg"),
            vec![t],
            t,
            "X answers Q",
            None,
            ans_delta(AwaitAnswerKind::Explicit, &[]),
        ),
        ask_ev(r_ask, r, vec![x], "r", t, None, &["georg"]),
        msg_ev(
            y,
            (r, "georg"),
            vec![r_ask],
            t,
            "Y answers R",
            None,
            ans_delta(AwaitAnswerKind::Explicit, &[]),
        ),
    ];
    let before = assert_all_orders_converge(&events);
    assert!(before.thread(t).unwrap().awaiting.auto["q"].contains_key(&x));
    assert!(before.thread(t).unwrap().awaiting.auto["r"].contains_key(&y));

    events.push(BoardEvent {
        id: retract_x,
        replica: r,
        deps: vec![y],
        actor: ActorMeta::named("georg"),
        op: BoardOp::MessageRetract {
            message_uid: x,
            state: RetractState::Retracted,
            reason: Some("wrong answer".to_owned()),
        },
    });
    let after_ret = assert_all_orders_converge(&events);
    assert!(after_ret.thread(t).unwrap().awaiting.explicit.is_empty());
    assert!(after_ret.thread(t).unwrap().awaiting.auto["q"].contains_key(&y));
    assert!(after_ret.thread(t).unwrap().awaiting.auto["r"].contains_key(&y));

    events.push(BoardEvent {
        id: undo_x,
        replica: r,
        deps: vec![retract_x],
        actor: ActorMeta::named("georg"),
        op: BoardOp::MessageRetract {
            message_uid: x,
            state: RetractState::Active,
            reason: None,
        },
    });
    let after_undo = assert_all_orders_converge(&events);
    assert!(after_undo.thread(t).unwrap().awaiting.auto["q"].contains_key(&x));
    assert!(!after_undo.thread(t).unwrap().awaiting.auto["q"].contains_key(&y));
    assert!(after_undo.thread(t).unwrap().awaiting.auto["r"].contains_key(&y));
}

#[test]
fn await_replace_survives_retraction_of_prior_answer_and_root_retract_undo_restores_thread() {
    let r = rep("aaaaaaaa");
    let (rt, rx, rrep, rret) = (
        ev_id(5_000, 1),
        ev_id(5_100, 2),
        ev_id(5_200, 3),
        ev_id(5_300, 4),
    );
    let rep_proj = assert_all_orders_converge(&[
        open_ev(
            rt,
            (r, "q"),
            vec![],
            "general",
            "review",
            "approval",
            &["anna", "georg"],
        ),
        msg_ev(
            rx,
            (r, "anna"),
            vec![rt],
            rt,
            "ok",
            None,
            ans_delta(AwaitAnswerKind::Explicit, &[]),
        ),
        ask_ev(rrep, r, vec![rx], "q", rt, Some(&[]), &["carol"]),
        BoardEvent {
            id: rret,
            replica: r,
            deps: vec![rrep],
            actor: ActorMeta::named("anna"),
            op: BoardOp::MessageRetract {
                message_uid: rx,
                state: RetractState::Retracted,
                reason: None,
            },
        },
    ]);
    assert!(rep_proj.pending_for("anna").is_empty());
    assert!(rep_proj.pending_for("georg").is_empty());
    assert!(rep_proj.pending_for("q").is_empty());
    assert_eq!(rep_proj.pending_for("carol").len(), 1);

    let (root_ret, root_undo) = (ev_id(5_400, 5), ev_id(5_500, 6));
    let mut seg = encode_board_event(&open_ev(
        rt,
        (r, "q"),
        vec![],
        "secret",
        "root",
        "blocker",
        &["georg"],
    ))
    .unwrap();
    seg.extend_from_slice(
        &encode_board_event(&BoardEvent {
            id: root_ret,
            replica: r,
            deps: vec![rt],
            actor: ActorMeta::named("q"),
            op: BoardOp::MessageRetract {
                message_uid: rt,
                state: RetractState::Retracted,
                reason: None,
            },
        })
        .unwrap(),
    );
    let mut j = BoardJournal::new();
    j.add_segment(&seg, r, "seg");
    let hidden = j.replay();
    assert!(hidden.root_retracted(rt));
    assert!(hidden.pending_for("georg").is_empty());
    assert!(!hidden.visible_channels().contains("secret"));
    assert!(hidden.known_channels().contains("secret"));

    let undo_line = encode_board_event(&BoardEvent {
        id: root_undo,
        replica: r,
        deps: vec![root_ret],
        actor: ActorMeta::named("q"),
        op: BoardOp::MessageRetract {
            message_uid: rt,
            state: RetractState::Active,
            reason: None,
        },
    })
    .unwrap();
    j.add_segment(&undo_line, r, "seg2");
    let restored = j.replay();
    assert!(!restored.root_retracted(rt));
    assert_eq!(restored.pending_for("georg").len(), 1);
    assert!(restored.visible_channels().contains("secret"));
}

#[test]
fn five_thousand_distinct_requesters_answer_fits_well_under_262_kib() {
    let r = rep("bbbbbbbb");
    let t = ev_id(1_700_000_000_000, 1);
    let mut seg = encode_board_event(&open_ev(
        t,
        (r, "q-0000"),
        vec![],
        "scale",
        "scale test",
        "question",
        &["georg"],
    ))
    .unwrap();

    let mut prev = t;
    for i in 1u64..5_000 {
        let id = ev_id(1_700_000_000_000 + i, u128::from(i + 1));
        let requester = format!("q-{i:04}");
        seg.extend_from_slice(
            &encode_board_event(&ask_ev(id, r, vec![prev], &requester, t, None, &["georg"]))
                .unwrap(),
        );
        prev = id;
    }

    let answer_id = ev_id(1_700_000_010_000, 6_000);
    let answer_bytes = encode_board_event(&msg_ev(
        answer_id,
        (r, "georg"),
        vec![prev],
        t,
        "Done for everyone",
        None,
        ans_delta(AwaitAnswerKind::Explicit, &[]),
    ))
    .unwrap();
    assert!(
        answer_bytes.len() < 512 && answer_bytes.len() <= BOARD_MAX_EVENT_BYTES,
        "answer line should be tiny, got {} bytes",
        answer_bytes.len()
    );
    seg.extend_from_slice(&answer_bytes);

    let mut journal = BoardJournal::new();
    journal.add_segment(&seg, r, "scale");
    let proj = journal.replay();
    let thread = proj.thread(t).unwrap();
    assert!(thread.awaiting.explicit.is_empty());
    assert_eq!(thread.awaiting.auto.len(), 5_000);
    assert!(thread.awaiting.auto["q-0000"].contains_key(&answer_id));
    assert!(thread.awaiting.auto["q-4999"].contains_key(&answer_id));
}

#[test]
fn pending_ranks_by_kind_then_earliest_actionable_ms_then_uid() {
    let r = rep("cccccccc");
    let items = [
        (ev_id(1_000, 1), "fyi"),
        (ev_id(1_000, 2), "custom-tier"),
        (ev_id(5_000, 3), "question"),
        (ev_id(4_000, 4), "decision"),
        (ev_id(3_000, 5), "approval"),
        (ev_id(2_000, 6), "approval"),
        (ev_id(9_000, 7), "blocker"),
    ];
    let mut seg = Vec::new();
    let mut prev: Option<EventId> = None;
    for (id, kind) in items {
        seg.extend_from_slice(
            &encode_board_event(&open_ev(
                id,
                (r, "orch"),
                prev.into_iter().collect(),
                "general",
                kind,
                kind,
                &["georg"],
            ))
            .unwrap(),
        );
        prev = Some(id);
    }

    let mut journal = BoardJournal::new();
    journal.add_segment(&seg, r, "rank");
    let proj = journal.replay();
    let ranked: Vec<EventId> = proj
        .pending_for("georg")
        .into_iter()
        .map(|item| item.thread_uid)
        .collect();
    assert_eq!(
        ranked,
        vec![
            items[6].0, items[5].0, items[4].0, items[3].0, items[2].0, items[0].0, items[1].0,
        ]
    );
}

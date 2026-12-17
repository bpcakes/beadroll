use super::tests::{ev_id, msg_ev, open_ev, rep};
use super::tests_awaiting::{ans_delta, ask_ev};
use super::*;
use crate::id::EventId;

#[test]
fn replay_combining_await_clear_and_await_answer_generates_auto_return_and_clears_others() {
    let r = rep("11111111");
    let (t, reply) = (ev_id(1_700_000_000_000, 1), ev_id(1_700_000_000_100, 2));
    let mut seg = encode_board_event(&open_ev(
        t,
        (r, "q"),
        vec![],
        "general",
        "Need review",
        "approval",
        &["georg", "anna"],
    ))
    .unwrap();
    // Raw event combining await_clear: true with await_answer: ["explicit"] is valid on replay.
    seg.extend_from_slice(
        format!(
            "{{\"v\":2,\"id\":\"{reply}\",\"replica\":\"11111111\",\"deps\":[\"{t}\"],\"actor\":{{\"name\":\"georg\"}},\"op\":\"message_add\",\"target\":\"{t}\",\"data\":{{\"body\":\"Done, clearing rest\",\"await_answer\":[\"explicit\"],\"await_clear\":true}}}}\n"
        )
        .as_bytes(),
    );
    let mut journal = BoardJournal::new();
    journal.add_segment(&seg, r, "seg");
    let proj = journal.replay();
    let thread = proj.thread(t).unwrap();
    assert!(thread.awaiting.explicit.is_empty());
    assert!(thread.awaiting.auto["q"].contains_key(&reply));
    assert_eq!(
        proj.actionable_for(t, "q").answer_kind,
        Some(AwaitAnswerKind::Auto)
    );
    assert!(proj.pending_for("anna").is_empty());
    assert!(proj.pending_for("georg").is_empty());
}

#[test]
fn thread_await_retains_full_actor_meta_and_kind_only_escalations() {
    let r = rep("22222222");
    let (t, esc1, esc2) = (
        ev_id(1_700_000_000_000, 1),
        ev_id(1_700_000_000_100, 2),
        ev_id(1_700_000_000_200, 3),
    );
    let mut bot_a = ActorMeta::named("bot");
    bot_a.agent = Some("claude".to_owned());
    bot_a.thread = Some("sess-a".to_owned());
    let mut bot_b = ActorMeta::named("bot");
    bot_b.agent = Some("claude".to_owned());
    bot_b.thread = Some("sess-b".to_owned());

    let mut seg = encode_board_event(&BoardEvent {
        id: t,
        replica: r,
        deps: vec![],
        actor: bot_b.clone(),
        op: BoardOp::ThreadOpen {
            channel: "general".to_owned(),
            body: "status update".to_owned(),
            kind: "fyi".to_owned(),
            awaiting: vec![],
        },
    })
    .unwrap();
    seg.extend_from_slice(
        &encode_board_event(&BoardEvent {
            id: esc1,
            replica: r,
            deps: vec![t],
            actor: bot_a.clone(),
            op: BoardOp::ThreadAwait {
                thread_uid: t,
                delta: ThreadAwaitDelta {
                    await_replace: None,
                    await_add: vec![],
                    await_clear: ClearAwaiting::Keep,
                    kind: Some("blocker".to_owned()),
                },
            },
        })
        .unwrap(),
    );
    seg.extend_from_slice(
        &encode_board_event(&BoardEvent {
            id: esc2,
            replica: r,
            deps: vec![esc1],
            actor: bot_b.clone(),
            op: BoardOp::ThreadAwait {
                thread_uid: t,
                delta: ThreadAwaitDelta {
                    await_replace: None,
                    await_add: vec!["georg".to_owned()],
                    await_clear: ClearAwaiting::Keep,
                    kind: Some("approval".to_owned()),
                },
            },
        })
        .unwrap(),
    );

    let mut journal = BoardJournal::new();
    journal.add_segment(&seg, r, "seg");
    let proj = journal.replay();
    let thread = proj.thread(t).unwrap();
    assert_eq!(thread.kind(), "approval");
    assert_eq!(thread.await_ops.len(), 2);
    assert_eq!(thread.await_ops[0].event_id, esc1);
    assert_eq!(thread.await_ops[0].actor, bot_a);
    assert_eq!(
        thread.await_ops[0].kind,
        AwaitOpKind::ThreadAwait {
            await_replace: None,
            await_add: vec![],
            await_clear: ClearAwaiting::Keep,
            kind: Some("blocker".to_owned()),
        }
    );
    assert_eq!(thread.await_ops[1].event_id, esc2);
    assert_eq!(thread.await_ops[1].actor, bot_b);
    assert_eq!(BoardProjection::decode(&proj.encode()).unwrap(), proj);
}

#[test]
fn reverse_timestamp_ask_answer_and_replace_cycles_avoid_cubic_blowup() {
    let r = rep("33333333");
    let base_ms = 1_700_000_500_000u64;
    let t = ev_id(base_ms, 1);
    let mut seg = encode_board_event(&open_ev(
        t,
        (r, "q"),
        vec![],
        "scale",
        "root",
        "question",
        &[],
    ))
    .unwrap();

    // 2,000 ask/answer cycles with strictly DECREASING EventIds along a single linear chain.
    let mut prev = t;
    let mut last_ans = t;
    let cycles = 2_000u64;
    for i in 0..cycles {
        let ask_id = ev_id(base_ms - (i * 2 + 1), u128::from(i * 2 + 2));
        let ans_id = ev_id(base_ms - (i * 2 + 2), u128::from(i * 2 + 3));
        seg.extend_from_slice(
            &encode_board_event(&ask_ev(ask_id, r, vec![prev], "q", t, None, &["georg"])).unwrap(),
        );
        seg.extend_from_slice(
            &encode_board_event(&msg_ev(
                ans_id,
                (r, "georg"),
                vec![ask_id],
                t,
                "ans",
                None,
                ans_delta(AwaitAnswerKind::Explicit, &[]),
            ))
            .unwrap(),
        );
        prev = ans_id;
        last_ans = ans_id;
    }

    // Add 300 await_replace ops that keep "carol" followed by one that drops "carol".
    let carol_ask = ev_id(base_ms - 10_000, 10_001);
    seg.extend_from_slice(
        &encode_board_event(&ask_ev(carol_ask, r, vec![prev], "q", t, None, &["carol"])).unwrap(),
    );
    prev = carol_ask;
    for i in 0..300u64 {
        let rep_id = ev_id(base_ms - 11_000 - i, u128::from(20_000 + i));
        seg.extend_from_slice(
            &encode_board_event(&ask_ev(
                rep_id,
                r,
                vec![prev],
                "q",
                t,
                Some(&["carol"]),
                &[],
            ))
            .unwrap(),
        );
        prev = rep_id;
    }
    let drop_carol = ev_id(base_ms - 12_000, 30_000);
    seg.extend_from_slice(
        &encode_board_event(&ask_ev(drop_carol, r, vec![prev], "q", t, Some(&[]), &[])).unwrap(),
    );

    let mut journal = BoardJournal::new();
    journal.add_segment(&seg, r, "cycles");
    let proj = journal.replay();
    let thread = proj.thread(t).unwrap();
    assert!(thread.awaiting.explicit.is_empty());
    // `drop_carol` causally reaches `last_ans`, clearing all auto tags too.
    assert!(thread.awaiting.auto.is_empty());
    assert!(proj.ancestry().reaches(drop_carol, last_ans));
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

#[test]
fn recompute_awaiting_deduplicates_duplicate_keep_handles_and_actionable_handles_stays_exact() {
    let r = rep("dddddddd");
    let (e0, e1, e2) = (ev_id(1_000, 1), ev_id(2_000, 2), ev_id(3_000, 3));
    let mut seg = encode_board_event(&open_ev(
        e0,
        (r, "q"),
        vec![],
        "general",
        "root",
        "approval",
        &["anna"],
    ))
    .unwrap();
    seg.extend_from_slice(
        &encode_board_event(&ask_ev(e1, r, vec![e0], "q", e0, Some(&["anna"]), &[])).unwrap(),
    );
    seg.extend_from_slice(
        &encode_board_event(&ask_ev(e2, r, vec![e1], "q", e0, Some(&["anna"]), &[])).unwrap(),
    );
    let mut journal = BoardJournal::new();
    journal.add_segment(&seg, r, "seg");
    let proj = journal.replay();

    // Direct call to pub fn recompute_awaiting with duplicate "anna" in await_replace.
    let ops = vec![
        AwaitOpRecord {
            event_id: e0,
            actor: ActorMeta::named("q"),
            at_ms: e0.millis(),
            kind: AwaitOpKind::ThreadOpen {
                awaiting: vec!["anna".to_owned()],
            },
        },
        AwaitOpRecord {
            event_id: e1,
            actor: ActorMeta::named("q"),
            at_ms: e1.millis(),
            kind: AwaitOpKind::ThreadAwait {
                await_replace: Some(vec!["anna".to_owned(), "anna".to_owned()]),
                await_add: vec![],
                await_clear: ClearAwaiting::Keep,
                kind: None,
            },
        },
        AwaitOpRecord {
            event_id: e2,
            actor: ActorMeta::named("q"),
            at_ms: e2.millis(),
            kind: AwaitOpKind::ThreadAwait {
                await_replace: Some(vec!["anna".to_owned()]),
                await_add: vec![],
                await_clear: ClearAwaiting::Keep,
                kind: None,
            },
        },
    ];
    let awaiting = recompute_awaiting(&ops, &Default::default(), proj.ancestry());
    assert!(awaiting.explicit.contains_key("anna"));
    assert_eq!(awaiting.actionable_handles(), vec!["anna".to_owned()]);
}

#[test]
fn concurrent_answers_with_independent_clears_and_wide_clears_stay_fast() {
    let r_base = rep("11111111");
    let t = ev_id(1_700_000_000_000, 1);
    let mut seg = encode_board_event(&open_ev(
        t,
        (r_base, "q-000"),
        vec![],
        "scale",
        "root",
        "approval",
        &["georg"],
    ))
    .unwrap();
    let mut prev = t;
    for i in 1u64..400 {
        let id = ev_id(1_700_000_000_000 + i, u128::from(i + 1));
        let req = format!("q-{i:03}");
        seg.extend_from_slice(
            &encode_board_event(&ask_ev(id, r_base, vec![prev], &req, t, None, &["georg"]))
                .unwrap(),
        );
        prev = id;
    }

    let mut journal = BoardJournal::new();
    journal.add_segment(&seg, r_base, "base");

    // 400 concurrent explicit answers each followed by its own clear on a distinct replica.
    for i in 0u64..400 {
        let rep_i = rep(&format!("{:08x}", 0x2000_0000u64 + i));
        let ans_id = ev_id(1_700_000_010_000 + i, u128::from(10_000 + i));
        let clr_id = ev_id(1_700_000_020_000 + i, u128::from(20_000 + i));
        let mut s = encode_board_event(&msg_ev(
            ans_id,
            (rep_i, "georg"),
            vec![prev],
            t,
            "ans",
            None,
            ans_delta(AwaitAnswerKind::Explicit, &[]),
        ))
        .unwrap();
        s.extend_from_slice(
            &encode_board_event(&BoardEvent {
                id: clr_id,
                replica: rep_i,
                deps: vec![ans_id],
                actor: ActorMeta::named("georg"),
                op: BoardOp::ThreadAwait {
                    thread_uid: t,
                    delta: ThreadAwaitDelta {
                        await_replace: None,
                        await_add: vec![],
                        await_clear: ClearAwaiting::Clear,
                        kind: None,
                    },
                },
            })
            .unwrap(),
        );
        journal.add_segment(&s, rep_i, "ans");
    }

    let proj = journal.replay();
    let thread = proj.thread(t).unwrap();
    assert!(thread.awaiting.is_empty());
}

#[test]
fn kept_replaces_and_empty_awaiting_maps_stay_exact() {
    let r_rep = rep("40000000");
    let t_keep = ev_id(1_700_000_200_000, 200_000);
    let mut keep_seg =
        encode_board_event(&open_ev(t_keep, (r_rep, "q"), vec![], "s", "r", "fyi", &[])).unwrap();
    let mut kprev = t_keep;
    let kept_handles: Vec<String> = (0..128).map(|i| format!("k{i}")).collect();
    for (i, h) in kept_handles.iter().enumerate() {
        let id = ev_id(1_700_000_201_000 + i as u64, 201_000 + i as u128);
        keep_seg.extend_from_slice(
            &encode_board_event(&ask_ev(id, r_rep, vec![kprev], "q", t_keep, None, &[h])).unwrap(),
        );
        kprev = id;
    }
    let mut journal = BoardJournal::new();
    journal.add_segment(&keep_seg, r_rep, "keep");
    for i in 0u64..128 {
        let r = rep(&format!("{:08x}", 0x4100_0000u64 + i));
        let id = ev_id(1_700_000_210_000 + i, u128::from(210_000 + i));
        journal.add_segment(
            &encode_board_event(&BoardEvent {
                id,
                replica: r,
                deps: vec![kprev],
                actor: ActorMeta::named("q"),
                op: BoardOp::ThreadAwait {
                    thread_uid: t_keep,
                    delta: ThreadAwaitDelta {
                        await_replace: Some(kept_handles.clone()),
                        await_add: vec![],
                        await_clear: ClearAwaiting::Keep,
                        kind: None,
                    },
                },
            })
            .unwrap(),
            r,
            "rep",
        );
    }

    let proj = journal.replay();
    assert_eq!(proj.thread(t_keep).unwrap().awaiting.explicit.len(), 128);
    assert_eq!(BoardProjection::decode(&proj.encode()).unwrap(), proj);

    let mut manual = super::ThreadAwaiting::default();
    manual
        .explicit
        .insert("ghost".to_owned(), crate::state::IdMap::default());
    assert!(manual.actionable_handles().is_empty());
}

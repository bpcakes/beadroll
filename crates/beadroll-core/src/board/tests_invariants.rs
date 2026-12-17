use super::tests::{ev_id, msg_ev, open_ev, rep};
use super::tests_awaiting::{ans_delta, ask_ev};
use super::tests_scale::{checkpoint_ev, merge_in_chunks};
use super::{
    ActorMeta, AwaitAnswerKind, BoardEvent, BoardJournal, BoardOp, BoardProjection, ClearAwaiting,
    RetractState, ThreadAwaitDelta, ThreadStatus, encode_board_event,
};
use crate::id::EventId;
use crate::state::IdMap;
use crate::time::MAX_MILLIS;

fn append_forked_clears(
    journal: &mut BoardJournal,
    t: EventId,
    r_main: crate::id::ReplicaId,
) -> (Vec<u8>, EventId) {
    let mut seg =
        encode_board_event(&open_ev(t, (r_main, "q"), vec![], "s", "r", "fyi", &[])).unwrap();
    let mut prev = t;
    for i in 0u64..128 {
        let ask = ev_id(1_700_000_001_000 + i, u128::from(1_000 + i));
        let clr = ev_id(1_700_000_002_000 + i, u128::from(2_000 + i));
        seg.extend_from_slice(
            &encode_board_event(&ask_ev(ask, r_main, vec![prev], "q", t, None, &["a"])).unwrap(),
        );
        let r_clr = rep(&format!("{:08x}", 0x2000_0000 + i));
        journal.add_segment(
            &encode_board_event(&BoardEvent {
                id: clr,
                replica: r_clr,
                deps: vec![ask],
                actor: ActorMeta::named("q"),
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
            r_clr,
            "clr",
        );
        prev = ask;
    }
    (seg, prev)
}

#[test]
fn distinct_remover_sets_and_cleared_requesters_stay_fast() {
    let mut journal = BoardJournal::new();
    let r_main = rep("11111111");
    let t = ev_id(1_700_000_000_000, 1);
    let (mut seg, mut prev) = append_forked_clears(&mut journal, t, r_main);

    for i in 0u64..128 {
        let id = ev_id(1_700_000_003_000 + i, u128::from(3_000 + i));
        let req = format!("req{i}");
        seg.extend_from_slice(
            &encode_board_event(&ask_ev(id, r_main, vec![prev], &req, t, None, &["a"])).unwrap(),
        );
        prev = id;
    }
    journal.add_segment(&seg, r_main, "main");

    let mut answers = Vec::new();
    for i in 0u64..256 {
        let r = rep(&format!("{:08x}", 0x3000_0000 + i));
        let id = ev_id(1_700_000_010_000 + i, u128::from(10_000 + i));
        journal.add_segment(
            &encode_board_event(&msg_ev(
                id,
                (r, "a"),
                vec![prev],
                t,
                "ans",
                None,
                ans_delta(AwaitAnswerKind::Explicit, &[]),
            ))
            .unwrap(),
            r,
            "ans",
        );
        answers.push(id);
    }
    let merged = merge_in_chunks(
        &mut journal,
        answers,
        rep("40000000"),
        1_700_000_020_000,
        20_000,
    );
    let mut clr_seg = Vec::new();
    let mut cprev = merged;
    let r_auto = rep("40000001");
    for i in 0u64..128 {
        let id = ev_id(1_700_000_030_000 + i, u128::from(30_000 + i));
        let req = format!("req{i}");
        clr_seg.extend_from_slice(
            &encode_board_event(&msg_ev(
                id,
                (r_auto, &req),
                vec![cprev],
                t,
                "ack",
                None,
                ans_delta(AwaitAnswerKind::Auto, &[]),
            ))
            .unwrap(),
        );
        cprev = id;
    }
    journal.add_segment(&clr_seg, r_auto, "auto");

    let proj = journal.replay();
    let thread = proj.thread(t).unwrap();
    assert!(thread.awaiting.explicit.is_empty());
    assert_eq!(thread.awaiting.auto["q"].len(), 256);
    assert_eq!(thread.awaiting.auto.len(), 1);
}

#[test]
fn nine_wide_bases_and_layered_to_flattened_siblings_stay_fast() {
    let mut journal = BoardJournal::new();
    let mut roots_b = Vec::new();
    for i in 0u64..130 {
        let r = rep(&format!("{:08x}", 0x1000_0000 + i));
        let id = ev_id(1_700_000_000_000 + i, u128::from(i + 1));
        journal.add_segment(
            &encode_board_event(&checkpoint_ev(id, r, vec![])).unwrap(),
            r,
            "b",
        );
        roots_b.push(id);
    }
    let merge_b = merge_in_chunks(
        &mut journal,
        roots_b,
        rep("20000001"),
        1_700_000_010_000,
        10_000,
    );

    let mut roots_d = Vec::new();
    for i in 0u64..16 {
        let r = rep(&format!("{:08x}", 0x3000_0000 + i));
        let id = ev_id(1_700_000_020_000 + i, u128::from(20_000 + i));
        journal.add_segment(
            &encode_board_event(&checkpoint_ev(id, r, vec![])).unwrap(),
            r,
            "d",
        );
        roots_d.push(id);
    }
    let merge_d = merge_in_chunks(
        &mut journal,
        roots_d,
        rep("20000002"),
        1_700_000_030_000,
        30_000,
    );

    // Siblings on [merge_b, merge_d] transition from layered (17 -> 16 stripped) to flattened.
    for i in 0u64..64 {
        let r = rep(&format!("{:08x}", 0x4000_0000 + i));
        let id = ev_id(1_700_000_040_000 + i, u128::from(40_000 + i));
        journal.add_segment(
            &encode_board_event(&checkpoint_ev(id, r, vec![merge_b, merge_d])).unwrap(),
            r,
            "sib",
        );
    }

    // 9 distinct wide bases feeding 90 concurrent status heads (tests StrictPastClock dedup).
    let r_t = rep("50000000");
    let t = ev_id(1_700_000_050_000, 50_000);
    journal.add_segment(
        &encode_board_event(&open_ev(t, (r_t, "q"), vec![merge_b], "s", "r", "fyi", &[])).unwrap(),
        r_t,
        "t",
    );
    let mut bases = Vec::new();
    for b in 0u64..9 {
        let mut extras = vec![t];
        for k in 0u64..18 {
            let r = rep(&format!("{:08x}", 0x5100_0000 + b * 100 + k));
            let id = ev_id(
                1_700_000_051_000 + b * 100 + k,
                u128::from(51_000 + b * 100 + k),
            );
            journal.add_segment(
                &encode_board_event(&checkpoint_ev(id, r, vec![])).unwrap(),
                r,
                "e",
            );
            extras.push(id);
        }
        bases.push(merge_in_chunks(
            &mut journal,
            extras,
            rep(&format!("{:08x}", 0x5200_0000 + b)),
            1_700_000_055_000 + b * 100,
            u128::from(55_000 + b * 100),
        ));
    }
    for i in 0u64..90 {
        let r = rep(&format!("{:08x}", 0x5300_0000 + i));
        let id = ev_id(1_700_000_060_000 + i, u128::from(60_000 + i));
        journal.add_segment(
            &encode_board_event(&BoardEvent {
                id,
                replica: r,
                deps: vec![bases[(i % 9) as usize]],
                actor: ActorMeta::named("q"),
                op: BoardOp::ThreadStatus {
                    thread_uid: t,
                    status: ThreadStatus::Open,
                    reason: None,
                },
            })
            .unwrap(),
            r,
            "st",
        );
    }

    let proj = journal.replay();
    assert_eq!(proj.thread(t).unwrap().status_heads.len(), 90);
    assert_eq!(BoardProjection::decode(&proj.encode()).unwrap(), proj);
}

#[test]
fn snapshot_rejects_merged_fork_missing_frontier_retract_and_pending_max_millis() {
    let rf = rep("60000000");
    let (fa, fb, fc, ret) = (
        ev_id(1_700_000_070_000, 70_000),
        ev_id(1_700_000_070_001, 70_001),
        ev_id(1_700_000_070_002, 70_002),
        ev_id(1_700_000_070_003, 70_003),
    );
    let mut fseg =
        encode_board_event(&open_ev(fa, (rf, "q"), vec![], "s", "r", "fyi", &[])).unwrap();
    fseg.extend_from_slice(&encode_board_event(&checkpoint_ev(fb, rf, vec![])).unwrap());
    fseg.extend_from_slice(&encode_board_event(&checkpoint_ev(fc, rf, vec![fa, fb])).unwrap());
    fseg.extend_from_slice(
        &encode_board_event(&BoardEvent {
            id: ret,
            replica: rf,
            deps: vec![fc],
            actor: ActorMeta::named("q"),
            op: BoardOp::MessageRetract {
                message_uid: fa,
                state: RetractState::Retracted,
                reason: None,
            },
        })
        .unwrap(),
    );
    let mut fj = BoardJournal::new();
    fj.add_segment(&fseg, rf, "fork");
    let fproj = fj.replay();
    assert_eq!(BoardProjection::decode(&fproj.encode()).unwrap(), fproj);

    let mut cleared_break = fproj.clone();
    cleared_break.chain_breaks.clear();
    assert!(BoardProjection::decode(&cleared_break.encode()).is_err());

    let mut dropped_retract = fproj.clone();
    dropped_retract.messages.get_mut(&fa).unwrap().retract_heads = IdMap::default();
    assert!(BoardProjection::decode(&dropped_retract.encode()).is_err());

    let mut bad_pending = fproj;
    let over_max = ev_id(MAX_MILLIS + 1, 99_999);
    bad_pending.pending.push(over_max);
    bad_pending.history_digest = bad_pending
        .ancestry
        .compute_history_digest(&bad_pending.pending);
    assert!(BoardProjection::decode(&bad_pending.encode()).is_err());
}

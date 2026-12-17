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

fn add_root_checkpoints(
    journal: &mut BoardJournal,
    count: u64,
    rep_base: u64,
    ts_base: u64,
    seq_base: u128,
) -> Vec<EventId> {
    let mut ids = Vec::with_capacity(count as usize);
    for i in 0..count {
        let r = rep(&format!("{:08x}", rep_base + i));
        let id = ev_id(ts_base + i, seq_base + u128::from(i));
        journal.add_segment(
            &encode_board_event(&checkpoint_ev(id, r, vec![])).unwrap(),
            r,
            "r",
        );
        ids.push(id);
    }
    ids
}

#[test]
fn nine_wide_bases_and_layered_to_flattened_siblings_stay_fast() {
    let mut journal = BoardJournal::new();
    let roots_b = add_root_checkpoints(&mut journal, 130, 0x1000_0000, 1_700_000_000_000, 1);
    let merge_b = ev_id(1_700_000_010_000, 10_000);
    journal.add_segment(
        &encode_board_event(&checkpoint_ev(merge_b, rep("20000001"), roots_b)).unwrap(),
        rep("20000001"),
        "mb",
    );

    let roots_d = add_root_checkpoints(&mut journal, 16, 0x3000_0000, 1_700_000_020_000, 20_000);
    let merge_d = ev_id(1_700_000_030_000, 30_000);
    journal.add_segment(
        &encode_board_event(&checkpoint_ev(merge_d, rep("20000002"), roots_d)).unwrap(),
        rep("20000002"),
        "md",
    );

    // Siblings on [merge_b, merge_d] transition from layered (17 -> 16 stripped) to flattened.
    let mut sib_ids = Vec::new();
    for i in 0u64..64 {
        let r = rep(&format!("{:08x}", 0x4000_0000 + i));
        let id = ev_id(1_700_000_040_000 + i, u128::from(40_000 + i));
        journal.add_segment(
            &encode_board_event(&checkpoint_ev(id, r, vec![merge_b, merge_d])).unwrap(),
            r,
            "sib",
        );
        sib_ids.push(id);
    }

    // 1,000 narrow [a, b] siblings verify in linear time without quadratic representative scans.
    let (na, nb) = (
        ev_id(1_700_000_045_000, 45_000),
        ev_id(1_700_000_045_001, 45_001),
    );
    journal.add_segment(
        &encode_board_event(&checkpoint_ev(na, rep("45000001"), vec![])).unwrap(),
        rep("45000001"),
        "na",
    );
    journal.add_segment(
        &encode_board_event(&checkpoint_ev(nb, rep("45000002"), vec![])).unwrap(),
        rep("45000002"),
        "nb",
    );
    for i in 0u64..1_000 {
        let r = rep(&format!("{:08x}", 0x4600_0000 + i));
        let id = ev_id(1_700_000_046_000 + i, u128::from(46_000 + i));
        journal.add_segment(
            &encode_board_event(&checkpoint_ev(id, r, vec![na, nb])).unwrap(),
            r,
            "nsib",
        );
    }

    let proj = journal.replay();
    let mb_node = proj.ancestry().get(merge_b).unwrap();
    let layered_count = sib_ids
        .iter()
        .filter(|&&id| {
            let ev = proj.ancestry().get(id).unwrap();
            ev.clock_set == mb_node.clock_set
                && ev.clock_start == mb_node.clock_start
                && ev.patch_len > 0
        })
        .count();
    let flattened_count = sib_ids
        .iter()
        .filter(|&&id| {
            let ev = proj.ancestry().get(id).unwrap();
            (ev.clock_set != mb_node.clock_set || ev.clock_start != mb_node.clock_start)
                && ev.patch_len == 0
        })
        .count();
    assert!(layered_count > 0 && flattened_count > 0);
    assert_eq!(BoardProjection::decode(&proj.encode()).unwrap(), proj);

    // Trimming a later layered sibling's patch hits rejection inside verify_cached_join_clock.
    let second_layered = sib_ids
        .iter()
        .copied()
        .filter(|id| {
            let ev = proj.ancestry().get(*id).unwrap();
            ev.clock_set == mb_node.clock_set
                && ev.clock_start == mb_node.clock_start
                && ev.patch_len > 0
        })
        .nth(1)
        .unwrap();
    let mut bad_sib = proj;
    bad_sib
        .ancestry
        .events
        .get_mut(&second_layered)
        .unwrap()
        .patch_len -= 1;
    assert_eq!(
        BoardProjection::decode(&bad_sib.encode()).unwrap_err().0,
        "board clock patch mismatch"
    );
}

fn add_multi_requester_auto_clears(journal: &mut BoardJournal, t: EventId, bases: &[EventId]) {
    for i in 0u64..32 {
        let req = format!("rq{i}");
        let r = rep(&format!("{:08x}", 0x5400_0000 + i));
        let ask = ev_id(1_700_000_061_000 + i, u128::from(61_000 + i));
        let ans = ev_id(1_700_000_062_000 + i, u128::from(62_000 + i));
        let mut s = encode_board_event(&ask_ev(ask, r, vec![t], &req, t, None, &["a"])).unwrap();
        s.extend_from_slice(
            &encode_board_event(&msg_ev(
                ans,
                (r, "a"),
                vec![ask],
                t,
                "ans",
                None,
                ans_delta(AwaitAnswerKind::Explicit, &[]),
            ))
            .unwrap(),
        );
        for (b, &base_id) in bases.iter().enumerate() {
            let ack_r = rep(&format!("{:08x}", 0x5500_0000 + i * 16 + b as u64));
            let ack = ev_id(
                1_700_000_063_000 + i * 16 + b as u64,
                u128::from(63_000 + i * 16 + b as u64),
            );
            journal.add_segment(
                &encode_board_event(&msg_ev(
                    ack,
                    (ack_r, &req),
                    vec![ans, base_id],
                    t,
                    "ack",
                    None,
                    ans_delta(AwaitAnswerKind::Auto, &[]),
                ))
                .unwrap(),
                ack_r,
                "ack",
            );
        }
        journal.add_segment(&s, r, "req");
    }
}

fn add_alternating_handle_answers(journal: &mut BoardJournal, t: EventId, bases: &[EventId]) {
    let (mut alt_seg, r_alt, mut alt_prev) = (Vec::new(), rep("56000000"), t);
    let handles: Vec<String> = (0..32).map(|h| format!("ah{h}")).collect();
    let refs: Vec<&str> = handles.iter().map(String::as_str).collect();
    for step in 0u64..40 {
        let id = ev_id(1_700_000_070_000 + step, u128::from(70_000 + step));
        alt_seg.extend_from_slice(
            &encode_board_event(&ask_ev(id, r_alt, vec![alt_prev], "alt", t, None, &refs)).unwrap(),
        );
        alt_prev = id;
    }
    journal.add_segment(&alt_seg, r_alt, "alt");
    for (b, &base_id) in bases.iter().enumerate() {
        let (rb, mut bseg, mut bprev) = (
            rep(&format!("{:08x}", 0x5700_0000 + b as u64)),
            Vec::new(),
            base_id,
        );
        for (h_idx, h) in handles.iter().enumerate() {
            let id = ev_id(
                1_700_000_080_000 + b as u64 * 100 + h_idx as u64,
                u128::from(80_000 + b as u64 * 100 + h_idx as u64),
            );
            let deps = if h_idx == 0 {
                vec![bprev, alt_prev]
            } else {
                vec![bprev]
            };
            bseg.extend_from_slice(
                &encode_board_event(&msg_ev(
                    id,
                    (rb, h),
                    deps,
                    t,
                    "done",
                    None,
                    ans_delta(AwaitAnswerKind::Explicit, &[]),
                ))
                .unwrap(),
            );
            bprev = id;
        }
        let clr = ev_id(1_700_000_089_000 + b as u64, u128::from(89_000 + b as u64));
        bseg.extend_from_slice(
            &encode_board_event(&msg_ev(
                clr,
                (rb, "alt"),
                vec![bprev],
                t,
                "ack",
                None,
                ans_delta(AwaitAnswerKind::Auto, &[]),
            ))
            .unwrap(),
        );
        journal.add_segment(&bseg, rb, "alt_ans");
    }
}

#[test]
fn nine_wide_bases_in_registers_and_multi_requester_auto_clears_stay_bounded() {
    let mut journal = BoardJournal::new();
    let base_roots = add_root_checkpoints(&mut journal, 32, 0x1000_0000, 1_700_000_000_000, 1);
    let r_t = rep("50000000");
    let t = ev_id(1_700_000_050_000, 50_000);
    journal.add_segment(
        &encode_board_event(&open_ev(t, (r_t, "q"), base_roots, "s", "r", "fyi", &[])).unwrap(),
        r_t,
        "t",
    );

    let mut bases = Vec::new();
    for b in 0u64..9 {
        let mut extras = add_root_checkpoints(
            &mut journal,
            18,
            0x5100_0000 + b * 100,
            1_700_000_051_000 + b * 100,
            u128::from(51_000 + b * 100),
        );
        extras.push(t);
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

    add_multi_requester_auto_clears(&mut journal, t, &bases);
    add_alternating_handle_answers(&mut journal, t, &bases);

    let proj = journal.replay();
    assert_eq!(proj.thread(t).unwrap().status_heads.len(), 90);
    assert!(proj.thread(t).unwrap().awaiting.is_empty());
    assert_eq!(BoardProjection::decode(&proj.encode()).unwrap(), proj);
}

#[test]
fn snapshot_rejects_merged_fork_missing_frontier_retract_and_pending_max_millis() {
    let rf = rep("60000000");
    let (fa, fb, fc, ret, ck_after) = (
        ev_id(1_700_000_070_000, 70_000),
        ev_id(1_700_000_070_001, 70_001),
        ev_id(1_700_000_070_002, 70_002),
        ev_id(1_700_000_070_003, 70_003),
        ev_id(1_700_000_070_004, 70_004),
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
    // Inert checkpoint after retract ensures applied-frontier check walks past inert nodes.
    fseg.extend_from_slice(&encode_board_event(&checkpoint_ev(ck_after, rf, vec![ret])).unwrap());
    let mut fj = BoardJournal::new();
    fj.add_segment(&fseg, rf, "fork");
    let fproj = fj.replay();
    assert_eq!(BoardProjection::decode(&fproj.encode()).unwrap(), fproj);

    let mut cleared_break = fproj.clone();
    cleared_break.chain_breaks.clear();
    assert_eq!(
        BoardProjection::decode(&cleared_break.encode())
            .unwrap_err()
            .0,
        "board replica chain broken"
    );

    let mut dropped_retract = fproj.clone();
    dropped_retract.messages.get_mut(&fa).unwrap().retract_heads = IdMap::default();
    assert_eq!(
        BoardProjection::decode(&dropped_retract.encode())
            .unwrap_err()
            .0,
        "board unrepresented applied frontier event"
    );

    let mut bad_pending = fproj;
    let over_max = ev_id(MAX_MILLIS + 1, 99_999);
    bad_pending.pending.push(over_max);
    bad_pending.history_digest = bad_pending
        .ancestry
        .compute_history_digest(&bad_pending.pending);
    assert_eq!(
        BoardProjection::decode(&bad_pending.encode())
            .unwrap_err()
            .0,
        "board pending"
    );

    // Single-replica StandIn on an unbroken replica must be rejected.
    let rs = rep("70000000");
    let sid = ev_id(1_700_000_080_000, 80_000);
    let mut sseg =
        encode_board_event(&open_ev(sid, (rs, "q"), vec![], "s", "v1", "fyi", &[])).unwrap();
    sseg.extend_from_slice(
        &encode_board_event(&open_ev(sid, (rs, "q"), vec![], "s", "v2", "fyi", &[])).unwrap(),
    );
    let mut sj = BoardJournal::new();
    sj.add_segment(&sseg, rs, "standin");
    let mut sproj = sj.replay();
    assert_eq!(BoardProjection::decode(&sproj.encode()).unwrap(), sproj);
    sproj.chain_breaks.clear();
    assert_eq!(
        BoardProjection::decode(&sproj.encode()).unwrap_err().0,
        "board stand-in requires chain break"
    );
}

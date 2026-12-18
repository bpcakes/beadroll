use super::super::event::{
    ActorMeta, BoardEvent, BoardOp, DEFAULT_THREAD_KIND, MessageAwaitDelta, RetractState,
    encode_board_event,
};
use super::super::journal::BoardJournal;
use super::*;
use crate::id::{EventId, ReplicaId};

fn minted_id(millis: u64, seq: u64) -> EventId {
    let raw = ((u128::from(millis) & ((1 << 48) - 1)) << 80)
        | (0x7u128 << 76)
        | ((u128::from(seq >> 62) & 0xfff) << 64)
        | (0b10u128 << 62)
        | (u128::from(seq) & ((1 << 62) - 1));
    EventId::from_u128(raw)
}

fn rep(val: u32) -> ReplicaId {
    ReplicaId::from_u32(val)
}

fn enc(id: EventId, replica: ReplicaId, deps: Vec<EventId>, op: BoardOp) -> Vec<u8> {
    encode_board_event(&BoardEvent {
        id,
        replica,
        deps,
        actor: ActorMeta::named("alice"),
        op,
    })
    .unwrap()
}

fn thread_open(channel: &str, body: &str) -> BoardOp {
    BoardOp::ThreadOpen {
        channel: channel.to_owned(),
        body: body.to_owned(),
        kind: DEFAULT_THREAD_KIND.to_owned(),
        awaiting: Vec::new(),
    }
}

fn reply_op(thread_uid: EventId, body: &str, reply_to: Option<EventId>) -> BoardOp {
    BoardOp::MessageAdd {
        thread_uid,
        body: body.to_owned(),
        reply_to,
        await_delta: MessageAwaitDelta::default(),
    }
}

fn retract_op(message_uid: EventId) -> BoardOp {
    BoardOp::MessageRetract {
        message_uid,
        state: RetractState::Retracted,
        reason: Some("inert".to_owned()),
    }
}

#[test]
fn fork_archive_cannot_conceal_blocked_stand_in_cycle() {
    let foreign_f = rep(0xaaaa_0001);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);

    let thread_t = minted_id(1_700_000_000_001, 1);
    let stand_in_s = minted_id(1_700_000_000_002, 2);
    let dep_d = minted_id(1_700_000_000_003, 3);
    let missing_m = minted_id(1_700_000_000_004, 4);
    let retract_r = minted_id(1_700_000_000_005, 5);

    let t_bytes = enc(thread_t, foreign_f, vec![], thread_open("alpha", "root"));
    let s_v1 = enc(
        stand_in_s,
        foreign_f,
        vec![thread_t, dep_d],
        thread_open("alpha", "s1"),
    );
    let s_v2 = enc(
        stand_in_s,
        foreign_f,
        vec![thread_t, dep_d],
        thread_open("alpha", "s2"),
    );
    let d_local = enc(
        dep_d,
        foreign_f,
        vec![stand_in_s, missing_m],
        thread_open("alpha", "d local"),
    );
    let d_fork = enc(dep_d, foreign_f, vec![], thread_open("alpha", "d fork"));
    let r_bytes = enc(retract_r, old_r, vec![stand_in_s], retract_op(thread_t));

    let mut local_foreign = Vec::new();
    for part in [&t_bytes, &s_v1, &s_v2, &d_local] {
        local_foreign.extend_from_slice(part);
    }
    let mut surv_j = BoardJournal::new();
    surv_j.add_segment(&local_foreign, foreign_f, "f");
    let surviving = surv_j.replay();

    let mut history = BoardHistoricalGraph::new();
    history.record_local_segment(foreign_f, &local_foreign);
    history.record_fork_segment(foreign_f, &d_fork);
    let diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: r_bytes,
        }],
        &[],
    );
    let mut seq = 100u64;
    let plan = plan_board_rekey(&surviving, old_r, new_r, &diff, &mut history, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert!(plan.reemitted.is_empty());
    assert_eq!(plan.quarantined.len(), 1);
    assert_eq!(plan.quarantined[0].event_id, Some(retract_r));
}

#[test]
fn unique_only_cycles_and_post_merge_broken_stand_ins_block_resurrection() {
    let foreign_f = rep(0xaaaa_0001);
    let foreign_g = rep(0xaaaa_0002);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);
    let mut seq = 200u64;

    // 1. Unique-only cycle U1 <-> U2 with U1 -> [T, U2], R(retract T) -> [U1].
    let t1 = minted_id(1_700_000_010_001, 1);
    let u1 = minted_id(1_700_000_010_002, 2);
    let u2 = minted_id(1_700_000_010_003, 3);
    let r1 = minted_id(1_700_000_010_004, 4);
    let mut f_seg = enc(t1, foreign_f, vec![], thread_open("a", "t"));
    f_seg.extend_from_slice(&enc(u1, foreign_f, vec![t1, u2], thread_open("a", "u1")));
    f_seg.extend_from_slice(&enc(u2, foreign_f, vec![u1], thread_open("a", "u2")));
    let r1_bytes = enc(r1, old_r, vec![u1], retract_op(t1));

    let mut surv_j = BoardJournal::new();
    surv_j.add_segment(&f_seg, foreign_f, "f");
    let surv = surv_j.replay();
    let mut hist = BoardHistoricalGraph::new();
    hist.record_local_segment(foreign_f, &f_seg);
    let diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: r1_bytes,
        }],
        &[],
    );
    let plan = plan_board_rekey(&surv, old_r, new_r, &diff, &mut hist, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert!(plan.reemitted.is_empty());
    assert_eq!(plan.quarantined.len(), 1);

    // 2. Post-merge foreign G supplies cycle-closing D([S]), so surviving places S with deps=[].
    let t2 = minted_id(1_700_000_020_001, 1);
    let s2 = minted_id(1_700_000_020_002, 2);
    let d2 = minted_id(1_700_000_020_003, 3);
    let r2 = minted_id(1_700_000_020_004, 4);
    let mut pre_f = enc(t2, foreign_f, vec![], thread_open("a", "t2"));
    pre_f.extend_from_slice(&enc(s2, foreign_f, vec![t2, d2], thread_open("a", "s1")));
    pre_f.extend_from_slice(&enc(s2, foreign_f, vec![t2, d2], thread_open("a", "s2")));
    let post_g = enc(d2, foreign_g, vec![s2], thread_open("a", "d2"));
    let r2_bytes = enc(r2, old_r, vec![s2], retract_op(t2));

    let mut post_surv_j = BoardJournal::new();
    post_surv_j.add_segment(&pre_f, foreign_f, "f");
    post_surv_j.add_segment(&post_g, foreign_g, "g");
    let post_surv = post_surv_j.replay();
    assert!(post_surv.ancestry().get(s2).unwrap().deps.is_empty());

    // Pre-merge history lacks G's `d2`.
    let mut pre_hist = BoardHistoricalGraph::new();
    pre_hist.record_local_segment(foreign_f, &pre_f);
    let diff2 = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: r2_bytes,
        }],
        &[],
    );
    let plan2 = plan_board_rekey(&post_surv, old_r, new_r, &diff2, &mut pre_hist, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert!(plan2.reemitted.is_empty());
    assert_eq!(plan2.quarantined.len(), 1);
}

#[test]
fn unbreakable_cyclic_stand_in_quarantines_own_candidate_and_archived_stand_in_verifies() {
    let foreign_f = rep(0xaaaa_0001);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);
    let mut seq = 300u64;

    // 1. Unbreakable SCC {U1, U2, S, B}: own candidate B must stay quarantined.
    let u1 = minted_id(1_700_000_030_001, 1);
    let u2 = minted_id(1_700_000_030_002, 2);
    let s = minted_id(1_700_000_030_003, 3);
    let b = minted_id(1_700_000_030_004, 4);
    let mut f_seg = enc(u1, foreign_f, vec![u2, s], thread_open("a", "u1"));
    f_seg.extend_from_slice(&enc(u2, foreign_f, vec![u1], thread_open("a", "u2")));
    f_seg.extend_from_slice(&enc(s, foreign_f, vec![u1, b], thread_open("a", "s1")));
    f_seg.extend_from_slice(&enc(s, foreign_f, vec![u1, b], thread_open("a", "s2")));
    let b_bytes = enc(b, old_r, vec![s], thread_open("beta", "cyclic own"));

    let mut surv_j = BoardJournal::new();
    surv_j.add_segment(&f_seg, foreign_f, "f");
    let surv = surv_j.replay();
    let mut hist = BoardHistoricalGraph::new();
    hist.record_local_segment(foreign_f, &f_seg);
    let diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: b_bytes,
        }],
        &[],
    );
    let plan = plan_board_rekey(&surv, old_r, new_r, &diff, &mut hist, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert!(plan.reemitted.is_empty());
    assert_eq!(plan.quarantined.len(), 1);
    assert_eq!(plan.quarantined[0].event_id, Some(b));

    // 2. Duplicate archived stand-in variants S1, S2 do not invalidate descendant thread T.
    let st = minted_id(1_700_000_040_001, 1);
    let t = minted_id(1_700_000_040_002, 2);
    let rep_id = minted_id(1_700_000_040_003, 3);
    let st_v1 = enc(st, foreign_f, vec![], thread_open("a", "v1"));
    let st_v2 = enc(st, foreign_f, vec![], thread_open("a", "v2"));
    let t_bytes = enc(t, foreign_f, vec![st], thread_open("a", "thread"));
    let mut seg_ok = st_v1.clone();
    seg_ok.extend_from_slice(&st_v2);
    seg_ok.extend_from_slice(&t_bytes);
    let reply_bytes = enc(rep_id, old_r, vec![t], reply_op(t, "hello", None));

    let mut ok_j = BoardJournal::new();
    ok_j.add_segment(&seg_ok, foreign_f, "f");
    let ok_surv = ok_j.replay();
    let mut ok_hist = BoardHistoricalGraph::new();
    ok_hist.record_local_segment(foreign_f, &seg_ok);
    ok_hist.record_fork_segment(foreign_f, &st_v1);
    ok_hist.record_fork_segment(foreign_f, &st_v2);
    let ok_diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: reply_bytes,
        }],
        &[],
    );
    let ok_plan = plan_board_rekey(&ok_surv, old_r, new_r, &ok_diff, &mut ok_hist, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert_eq!(ok_plan.reemitted.len(), 1);
    assert_eq!(ok_plan.reemitted[0].old_id, rep_id);
    assert!(ok_plan.quarantined.is_empty());
}

#[test]
fn broken_chain_multi_checkpoint_and_unencodable_preflight_recover_best_branch() {
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);
    let surviving = BoardJournal::new().replay();
    let mut seq = 400u64;

    // 1. Multi-checkpoint nested diamond: A vs B->C -> M -> P(on A) vs Y->Z -> N -> R1..R3(on A, P).
    let a = minted_id(1_700_000_050_001, 1);
    let b = minted_id(1_700_000_050_002, 2);
    let c = minted_id(1_700_000_050_003, 3);
    let m = minted_id(1_700_000_050_004, 4);
    let p = minted_id(1_700_000_050_005, 5);
    let y = minted_id(1_700_000_050_006, 6);
    let z = minted_id(1_700_000_050_007, 7);
    let n = minted_id(1_700_000_050_008, 8);
    let r1 = minted_id(1_700_000_050_009, 9);
    let r2 = minted_id(1_700_000_050_010, 10);
    let r3 = minted_id(1_700_000_050_011, 11);
    let mut diamond = Vec::new();
    for line in [
        enc(a, old_r, vec![], thread_open("a", "a")),
        enc(b, old_r, vec![], thread_open("b", "b")),
        enc(c, old_r, vec![b], thread_open("b", "c")),
        enc(m, old_r, vec![a, c], BoardOp::Checkpoint),
        enc(p, old_r, vec![m], reply_op(a, "p on a", None)),
        enc(y, old_r, vec![m], thread_open("y", "y")),
        enc(z, old_r, vec![y], thread_open("y", "z")),
        enc(n, old_r, vec![p, z], BoardOp::Checkpoint),
        enc(r1, old_r, vec![n], reply_op(a, "r1", Some(p))),
        enc(r2, old_r, vec![r1], reply_op(a, "r2", Some(p))),
        enc(r3, old_r, vec![r2], reply_op(a, "r3", Some(p))),
    ] {
        diamond.extend_from_slice(&line);
    }
    let d_diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: diamond,
        }],
        &[],
    );
    let mut d_hist = BoardHistoricalGraph::new();
    let d_plan = plan_board_rekey(&surviving, old_r, new_r, &d_diff, &mut d_hist, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    let recovered: Vec<EventId> = d_plan.reemitted.iter().map(|r| r.old_id).collect();
    assert_eq!(recovered, vec![a, p, r1, r2, r3]);

    // 2. Two chained 33-awaiting-handle events (valid on replay, invalid on encode) must NOT
    //    outscore a valid concurrent standalone thread.
    let bad1 = minted_id(1_700_000_060_001, 1);
    let bad2 = minted_id(1_700_000_060_002, 2);
    let good = minted_id(1_700_000_060_003, 3);
    let handles: Vec<String> = (0..33).map(|i| format!("user{i}")).collect();
    let handles_json = handles
        .iter()
        .map(|h| format!("\"{h}\""))
        .collect::<Vec<_>>()
        .join(",");
    let bad1_line = format!(
        "{{\"v\":2,\"id\":\"{bad1}\",\"replica\":\"{old_r}\",\"deps\":[],\"actor\":{{\"name\":\"alice\"}},\"op\":\"thread_open\",\"target\":\"{bad1}\",\"data\":{{\"channel\":\"a\",\"body\":\"b1\",\"kind\":\"fyi\",\"awaiting\":[{handles_json}]}}}}\n"
    );
    let bad2_line = format!(
        "{{\"v\":2,\"id\":\"{bad2}\",\"replica\":\"{old_r}\",\"deps\":[\"{bad1}\"],\"actor\":{{\"name\":\"alice\"}},\"op\":\"thread_open\",\"target\":\"{bad2}\",\"data\":{{\"channel\":\"a\",\"body\":\"b2\",\"kind\":\"fyi\",\"awaiting\":[{handles_json}]}}}}\n"
    );
    let mut mix = bad1_line.into_bytes();
    mix.extend_from_slice(bad2_line.as_bytes());
    mix.extend_from_slice(&enc(good, old_r, vec![], thread_open("ok", "valid")));

    let m_diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: mix,
        }],
        &[],
    );
    let mut m_hist = BoardHistoricalGraph::new();
    let m_plan = plan_board_rekey(&surviving, old_r, new_r, &m_diff, &mut m_hist, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert_eq!(m_plan.reemitted.len(), 1);
    assert_eq!(m_plan.reemitted[0].old_id, good);
    assert_eq!(m_plan.quarantined.len(), 2);
}

#[test]
fn broken_chain_with_per_event_distinct_surviving_deps_scales_without_quadratic_memory() {
    let foreign_f = rep(0xaaaa_0001);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);
    let count = 2_000u64;

    // 2,000 concurrent foreign roots (each on its own virtual chain) + broken own reply chain
    // targeting f_1 with each reply depending on [prev_reply, f_i] + 1 concurrent own branch.
    let mut foreign_bytes = Vec::new();
    let mut f_ids = Vec::with_capacity(count as usize);
    for idx in 1..=count {
        let fid = minted_id(1_700_010_000_000 + idx, idx);
        f_ids.push(fid);
        foreign_bytes.extend_from_slice(&enc(fid, foreign_f, vec![], thread_open("f", "root")));
    }
    let mut surv_j = BoardJournal::new();
    surv_j.add_segment(&foreign_bytes, foreign_f, "f");
    let surviving = surv_j.replay();

    let side_id = minted_id(1_700_011_000_000, 1);
    let mut own_bytes = enc(side_id, old_r, vec![], thread_open("side", "concurrent"));
    let mut prev: Option<EventId> = None;
    for (idx, &fid) in f_ids.iter().enumerate() {
        let cid = minted_id(1_700_011_000_001 + idx as u64, idx as u64 + 1);
        let mut deps = vec![fid];
        if let Some(p) = prev {
            deps.push(p);
        }
        own_bytes.extend_from_slice(&enc(cid, old_r, deps, reply_op(f_ids[0], "r", None)));
        prev = Some(cid);
    }

    let mut history = BoardHistoricalGraph::new();
    history.record_local_segment(foreign_f, &foreign_bytes);
    let diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: own_bytes,
        }],
        &[],
    );
    let mut seq = 90_000u64;
    let plan = plan_board_rekey(&surviving, old_r, new_r, &diff, &mut history, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert_eq!(plan.reemitted.len(), count as usize);
    assert_eq!(plan.quarantined.len(), 1);
    assert_eq!(plan.quarantined[0].event_id, Some(side_id));
}

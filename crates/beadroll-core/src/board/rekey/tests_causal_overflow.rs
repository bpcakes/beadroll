use super::super::event::{
    ActorMeta, BoardEvent, BoardOp, DEFAULT_THREAD_KIND, MessageAwaitDelta, encode_board_event,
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

fn reply_op(thread_uid: EventId, body: &str) -> BoardOp {
    BoardOp::MessageAdd {
        thread_uid,
        body: body.to_owned(),
        reply_to: None,
        await_delta: MessageAwaitDelta::default(),
    }
}

#[test]
fn viability_stays_exact_beyond_256_distinct_surviving_targets() {
    let foreign_f = rep(0xaaaa_0001);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);

    // 257 verified surviving threads T_0..T_256 in strictly ascending ID order.
    let mut f_bytes = Vec::new();
    let mut threads = Vec::with_capacity(257);
    for idx in 0..257u64 {
        let tid = minted_id(1_700_000_000_000 + idx, idx + 1);
        threads.push(tid);
        f_bytes.extend_from_slice(&enc(tid, foreign_f, vec![], thread_open("f", "root")));
    }
    let mut surv_j = BoardJournal::new();
    surv_j.add_segment(&f_bytes, foreign_f, "f");
    let surviving = surv_j.replay();

    // Branch A: 2 indirect replies to each of T_0..T_255 (512 replies) + 1 indirect reply to
    // T_256 = 513 valid replies total. With Branch B also referencing T_256 once, ALL 257 targets
    // tie at reference count 2, so deterministic ID order assigns:
    //   T_0    -> Batch 1, bit 0
    //   T_255  -> Batch 1, bit 255
    //   T_256  -> Batch 2, bit 0
    let mut own_bytes = Vec::new();
    let cp_a = minted_id(1_700_000_500_000, 1);
    own_bytes.extend_from_slice(&enc(cp_a, old_r, threads.clone(), BoardOp::Checkpoint));
    let mut prev_a = cp_a;
    let mut branch_a = Vec::with_capacity(513);
    let mut a_seq = 1u64;
    for &tid in threads.iter().take(256) {
        for _ in 0..2 {
            let cid = minted_id(1_700_001_000_000 + a_seq, a_seq);
            a_seq += 1;
            own_bytes.extend_from_slice(&enc(cid, old_r, vec![prev_a], reply_op(tid, "valid")));
            branch_a.push(cid);
            prev_a = cid;
        }
    }
    let cid_256 = minted_id(1_700_001_000_000 + a_seq, a_seq);
    own_bytes.extend_from_slice(&enc(
        cid_256,
        old_r,
        vec![prev_a],
        reply_op(threads[256], "batch2"),
    ));
    branch_a.push(cid_256);

    // Branch B (larger IDs): 512 valid thread_opens + 1 invalid reply targeting T_256 (Batch 2
    // bit 0) while reaching ONLY T_0 (Batch 1 bit 0) through an inert checkpoint.
    let cp_b = minted_id(1_700_001_900_000, 2);
    own_bytes.extend_from_slice(&enc(cp_b, old_r, vec![threads[0]], BoardOp::Checkpoint));
    let mut prev_b = cp_b;
    for idx in 0..512u64 {
        let bid = minted_id(1_700_002_000_000 + idx, idx + 1);
        own_bytes.extend_from_slice(&enc(bid, old_r, vec![prev_b], thread_open("b", "ok")));
        prev_b = bid;
    }
    let bad_b = minted_id(1_700_002_100_000, 999);
    own_bytes.extend_from_slice(&enc(
        bad_b,
        old_r,
        vec![prev_b],
        reply_op(threads[256], "stale bit leak"),
    ));

    let mut history = BoardHistoricalGraph::new();
    history.record_local_segment(foreign_f, &f_bytes);
    let diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: own_bytes,
        }],
        &[],
    );
    let mut seq = 10_000u64;
    let plan = plan_board_rekey(&surviving, old_r, new_r, &diff, &mut history, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    let recovered: Vec<EventId> = plan.reemitted.iter().map(|r| r.old_id).collect();
    assert_eq!(recovered, branch_a);
    assert_eq!(plan.quarantined.len(), 513);
}

#[test]
fn impossible_unreachable_queries_do_not_exhaust_indirect_target_budget() {
    let foreign_f = rep(0xaaaa_0001);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);

    // 16,385 verified surviving threads: T_0..T_16383 plus T_valid with the largest EventId.
    let total_noise = 16_384u64;
    let mut f_bytes = Vec::new();
    let mut noise_ids = Vec::with_capacity(total_noise as usize);
    for idx in 0..total_noise {
        let tid = minted_id(1_700_010_000_000 + idx, idx + 1);
        noise_ids.push(tid);
        f_bytes.extend_from_slice(&enc(tid, foreign_f, vec![], thread_open("n", "r")));
    }
    let t_valid = minted_id(1_700_010_999_999, 99_999);
    f_bytes.extend_from_slice(&enc(t_valid, foreign_f, vec![], thread_open("ok", "v")));
    let mut surv_j = BoardJournal::new();
    surv_j.add_segment(&f_bytes, foreign_f, "f");
    let surviving = surv_j.replay();

    // 16,384 dependency-free invalid replies targeting noise threads (cannot reach any target),
    // competing against valid 2-event branch A[T_valid] -> R[A] (indirectly targeting T_valid)
    // and a higher-ID 1-event standalone thread G[].
    let mut own_bytes = Vec::new();
    for (idx, &nid) in noise_ids.iter().enumerate() {
        let bid = minted_id(1_700_011_000_000 + idx as u64, idx as u64 + 1);
        own_bytes.extend_from_slice(&enc(bid, old_r, vec![], reply_op(nid, "impossible")));
    }
    let a = minted_id(1_700_012_000_001, 1);
    let r = minted_id(1_700_012_000_002, 2);
    let g = minted_id(1_700_012_999_999, 999);
    own_bytes.extend_from_slice(&enc(a, old_r, vec![t_valid], thread_open("ok", "a")));
    own_bytes.extend_from_slice(&enc(r, old_r, vec![a], reply_op(t_valid, "r")));
    own_bytes.extend_from_slice(&enc(g, old_r, vec![], thread_open("g", "higher id")));

    let mut history = BoardHistoricalGraph::new();
    history.record_local_segment(foreign_f, &f_bytes);
    let diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: own_bytes,
        }],
        &[],
    );
    let mut seq = 20_000u64;
    let plan = plan_board_rekey(&surviving, old_r, new_r, &diff, &mut history, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    let recovered: Vec<EventId> = plan.reemitted.iter().map(|ev| ev.old_id).collect();
    assert_eq!(recovered, vec![a, r]);
}

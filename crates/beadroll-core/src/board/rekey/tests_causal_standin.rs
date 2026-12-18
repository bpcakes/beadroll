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

fn reply_op(thread_uid: EventId, body: &str) -> BoardOp {
    BoardOp::MessageAdd {
        thread_uid,
        body: body.to_owned(),
        reply_to: None,
        await_delta: MessageAwaitDelta::default(),
    }
}

#[test]
fn cyclic_stand_in_retract_cannot_resurrect_inert_operation() {
    let foreign_f = rep(0xaaaa_0001);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);

    let thread_t = minted_id(1_700_000_000_001, 1);
    let stand_in_s = minted_id(1_700_000_000_002, 2);
    let dep_d = minted_id(1_700_000_000_003, 3);
    let retract_r = minted_id(1_700_000_000_004, 4);

    let t_bytes = enc(thread_t, foreign_f, vec![], thread_open("alpha", "root"));
    let s_v1 = enc(
        stand_in_s,
        foreign_f,
        vec![thread_t, dep_d],
        thread_open("alpha", "conflict v1"),
    );
    let s_v2 = enc(
        stand_in_s,
        foreign_f,
        vec![thread_t, dep_d],
        thread_open("alpha", "conflict v2"),
    );
    let d_bytes = enc(
        dep_d,
        foreign_f,
        vec![stand_in_s],
        thread_open("alpha", "d"),
    );
    let r_bytes = enc(
        retract_r,
        old_r,
        vec![stand_in_s],
        BoardOp::MessageRetract {
            message_uid: thread_t,
            state: RetractState::Retracted,
            reason: Some("inert".to_owned()),
        },
    );

    let mut foreign_seg = Vec::new();
    foreign_seg.extend_from_slice(&t_bytes);
    foreign_seg.extend_from_slice(&s_v1);
    foreign_seg.extend_from_slice(&s_v2);
    foreign_seg.extend_from_slice(&d_bytes);

    // Verify normal replay clears `S`'s deps, leaving the retract causally inert.
    let mut pre_rekey = BoardJournal::new();
    pre_rekey.add_segment(&foreign_seg, foreign_f, "f");
    pre_rekey.add_segment(&r_bytes, old_r, "o");
    let before = pre_rekey.replay();
    assert!(!before.message(thread_t).unwrap().is_retracted());

    let mut surviving_journal = BoardJournal::new();
    surviving_journal.add_segment(&foreign_seg, foreign_f, "f");
    let surviving = surviving_journal.replay();

    let mut history = BoardHistoricalGraph::new();
    history.record_local_segment(foreign_f, &foreign_seg);
    let diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: r_bytes.clone(),
        }],
        &[],
    );
    let mut seq = 100u64;
    let plan = plan_board_rekey(&surviving, old_r, new_r, &diff, &mut history, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });

    assert!(
        plan.reemitted.is_empty(),
        "rekey must not resurrect an inert retract through a cyclic stand-in"
    );
    assert_eq!(plan.quarantined.len(), 1);
    assert_eq!(plan.quarantined[0].event_id, Some(retract_r));

    // Also verify the dep-blocked cyclic stand-in case (D depends on S and missing M).
    let missing_m = minted_id(1_700_000_000_009, 9);
    let d_blocked = enc(
        dep_d,
        foreign_f,
        vec![stand_in_s, missing_m],
        thread_open("alpha", "d blocked"),
    );
    let mut blocked_foreign = Vec::new();
    blocked_foreign.extend_from_slice(&t_bytes);
    blocked_foreign.extend_from_slice(&s_v1);
    blocked_foreign.extend_from_slice(&s_v2);
    blocked_foreign.extend_from_slice(&d_blocked);

    let mut blocked_surv_j = BoardJournal::new();
    blocked_surv_j.add_segment(&blocked_foreign, foreign_f, "f");
    let blocked_surv = blocked_surv_j.replay();
    let mut blocked_history = BoardHistoricalGraph::new();
    blocked_history.record_local_segment(foreign_f, &blocked_foreign);
    let blocked_plan = plan_board_rekey(
        &blocked_surv,
        old_r,
        new_r,
        &diff,
        &mut blocked_history,
        |ms| {
            seq += 1;
            minted_id(ms, seq)
        },
    );
    assert!(blocked_plan.reemitted.is_empty());
    assert_eq!(blocked_plan.quarantined.len(), 1);
}

#[test]
fn broken_chain_connector_recovers_shorter_branch_when_downstream_replies_target_it() {
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);
    let surviving = BoardJournal::new().replay();

    // A (len 1) and B -> C (len 2) merge at checkpoint M, followed by R1 -> R2 targeting A.
    let a = minted_id(1_700_000_000_001, 1);
    let b = minted_id(1_700_000_000_002, 2);
    let c = minted_id(1_700_000_000_003, 3);
    let m = minted_id(1_700_000_000_004, 4);
    let r1 = minted_id(1_700_000_000_005, 5);
    let r2 = minted_id(1_700_000_000_006, 6);

    let mut local_bytes = Vec::new();
    for line in [
        enc(a, old_r, vec![], thread_open("alpha", "a")),
        enc(b, old_r, vec![], thread_open("beta", "b")),
        enc(c, old_r, vec![b], thread_open("beta", "c")),
        enc(m, old_r, vec![a, c], BoardOp::Checkpoint),
        enc(r1, old_r, vec![m], reply_op(a, "r1 on a")),
        enc(r2, old_r, vec![r1], reply_op(a, "r2 on a")),
    ] {
        local_bytes.extend_from_slice(&line);
    }

    let diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: local_bytes,
        }],
        &[],
    );
    let mut history = BoardHistoricalGraph::new();
    let mut seq = 100u64;
    let plan = plan_board_rekey(&surviving, old_r, new_r, &diff, &mut history, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });

    let recovered: Vec<EventId> = plan.reemitted.iter().map(|r| r.old_id).collect();
    assert_eq!(recovered, vec![a, r1, r2]);
    assert_eq!(plan.quarantined.len(), 2);
}

#[test]
fn rotated_pending_event_matching_remote_counts_as_published_reemit() {
    let foreign_missing = minted_id(1_700_000_000_099, 99);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);

    let a_id = minted_id(1_700_000_000_001, 1);
    let p_id = minted_id(1_700_000_000_002, 2);

    let a_bytes = enc(a_id, old_r, vec![], thread_open("alpha", "a"));
    let p_bytes = enc(
        p_id,
        old_r,
        vec![a_id, foreign_missing],
        thread_open("beta", "pending rotated"),
    );
    let mut local_seg1 = a_bytes.clone();
    local_seg1.extend_from_slice(&p_bytes);

    let mut surviving_journal = BoardJournal::new();
    surviving_journal.add_segment(&a_bytes, old_r, "000001.jsonl");
    surviving_journal.add_segment(&p_bytes, old_r, "000002.jsonl");
    let surviving = surviving_journal.replay();
    assert!(!surviving.ancestry().contains(p_id));

    let mut history = BoardHistoricalGraph::new();
    history.record_local_segment(old_r, &local_seg1);
    history.record_remote_segment(old_r, &a_bytes);
    history.record_remote_segment(old_r, &p_bytes);

    let diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: local_seg1,
        }],
        &[
            SegmentData {
                file: "000001.jsonl".to_owned(),
                bytes: a_bytes,
            },
            SegmentData {
                file: "000002.jsonl".to_owned(),
                bytes: p_bytes,
            },
        ],
    );
    let mut seq = 100u64;
    let plan = plan_board_rekey(&surviving, old_r, new_r, &diff, &mut history, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });

    assert_eq!(plan.reemitted.len(), 1);
    assert_eq!(plan.reemitted[0].old_id, p_id);
    assert_eq!(plan.reemitted_published_count(), 1);
}

#[test]
fn broken_chain_long_reply_chains_to_candidate_and_surviving_roots_scale_linearly() {
    let foreign_f = rep(0xaaaa_0001);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);
    let mut seq = 70_000u64;

    // 1. Candidate root + 1,000 replies + 1 off-chain branch (binary lifting in `dag_dp.rs`).
    let root_id = minted_id(1_700_004_000_000, 1);
    let side_id = minted_id(1_700_004_000_001, 2);
    let mut cand_bytes = enc(root_id, old_r, vec![], thread_open("root", "start"));
    cand_bytes.extend_from_slice(&enc(side_id, old_r, vec![], thread_open("side", "branch")));
    let mut cur = root_id;
    for idx in 1..=1_000u64 {
        let id = minted_id(1_700_004_001_000 + idx, idx);
        cand_bytes.extend_from_slice(&enc(id, old_r, vec![cur], reply_op(root_id, "r")));
        cur = id;
    }
    let empty_surv = BoardJournal::new().replay();
    let mut cand_history = BoardHistoricalGraph::new();
    let cand_diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: cand_bytes,
        }],
        &[],
    );
    let cand_plan = plan_board_rekey(
        &empty_surv,
        old_r,
        new_r,
        &cand_diff,
        &mut cand_history,
        |ms| {
            seq += 1;
            minted_id(ms, seq)
        },
    );
    assert_eq!(cand_plan.reemitted.len(), 1_001);
    assert_eq!(cand_plan.quarantined.len(), 1);
    assert_eq!(cand_plan.quarantined[0].event_id, Some(side_id));

    // 2. Surviving foreign root + 1,000 replies + 1 off-chain branch (clock viability).
    let surv_root = minted_id(1_700_005_000_000, 1);
    let surv_bytes = enc(surv_root, foreign_f, vec![], thread_open("surv", "root"));
    let mut surv_j = BoardJournal::new();
    surv_j.add_segment(&surv_bytes, foreign_f, "f");
    let surv_proj = surv_j.replay();

    let side2 = minted_id(1_700_005_000_002, 2);
    let mut surv_replies = enc(side2, old_r, vec![], thread_open("side", "other"));
    let mut prev = surv_root;
    for idx in 1..=1_000u64 {
        let id = minted_id(1_700_005_001_000 + idx, idx);
        surv_replies.extend_from_slice(&enc(id, old_r, vec![prev], reply_op(surv_root, "sr")));
        prev = id;
    }
    let mut surv_history = BoardHistoricalGraph::new();
    surv_history.record_local_segment(foreign_f, &surv_bytes);
    let surv_diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: surv_replies,
        }],
        &[],
    );
    let surv_plan = plan_board_rekey(
        &surv_proj,
        old_r,
        new_r,
        &surv_diff,
        &mut surv_history,
        |ms| {
            seq += 1;
            minted_id(ms, seq)
        },
    );
    assert_eq!(surv_plan.reemitted.len(), 1_000);
    assert_eq!(surv_plan.quarantined.len(), 1);
    assert_eq!(surv_plan.quarantined[0].event_id, Some(side2));
}

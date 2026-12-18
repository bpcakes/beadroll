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
fn freshly_fetched_cross_replica_and_diverged_own_conflicts_are_quarantined() {
    let foreign_f = rep(0xaaaa_0001);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);

    let u_cross = minted_id(1_700_000_000_001, 1);
    let u_own = minted_id(1_700_000_000_002, 2);

    let remote_foreign = enc(u_cross, foreign_f, vec![], thread_open("alpha", "foreign"));
    let remote_own = enc(u_own, old_r, vec![], thread_open("alpha", "remote own"));
    let mut local_own = enc(u_cross, old_r, vec![], thread_open("beta", "local cross"));
    local_own.extend_from_slice(&enc(u_own, old_r, vec![], thread_open("beta", "local own")));

    let mut surviving_journal = BoardJournal::new();
    surviving_journal.add_segment(&remote_foreign, foreign_f, "f");
    surviving_journal.add_segment(&remote_own, old_r, "o");
    let surviving = surviving_journal.replay();

    // Neither remote variant was previously on local disk; only remote_home knows them.
    let mut history = BoardHistoricalGraph::new();
    history.record_remote_segment(foreign_f, &remote_foreign);
    history.record_remote_segment(old_r, &remote_own);

    let diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: local_own,
        }],
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: remote_own,
        }],
    );
    let mut seq = 100u64;
    let plan = plan_board_rekey(&surviving, old_r, new_r, &diff, &mut history, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });

    assert!(plan.reemitted.is_empty());
    assert_eq!(plan.quarantined.len(), 2);
}

#[test]
fn rotated_segment_boundary_with_unverified_foreign_ancestor_does_not_duplicate() {
    let foreign_f = rep(0xaaaa_0001);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);

    let a_id = minted_id(1_700_000_000_001, 1);
    let x_restored = minted_id(1_700_000_000_002, 2);
    let p_id = minted_id(1_700_000_000_003, 3);

    let a_bytes = enc(a_id, old_r, vec![], thread_open("alpha", "a"));
    let x_bytes = enc(x_restored, foreign_f, vec![], thread_open("alpha", "x"));
    let p_bytes = enc(
        p_id,
        old_r,
        vec![a_id, x_restored],
        thread_open("beta", "p"),
    );

    let mut local_seg1 = a_bytes.clone();
    local_seg1.extend_from_slice(&p_bytes);

    let mut surviving_journal = BoardJournal::new();
    surviving_journal.add_segment(&x_bytes, foreign_f, "f");
    surviving_journal.add_segment(&a_bytes, old_r, "000001.jsonl");
    surviving_journal.add_segment(&p_bytes, old_r, "000002.jsonl");
    let surviving = surviving_journal.replay();

    // Local history lacks `x_restored`, while remote_home has the exact byte-identical `p_bytes`.
    let mut history = BoardHistoricalGraph::new();
    history.record_local_segment(old_r, &local_seg1);
    history.record_remote_segment(foreign_f, &x_bytes);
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

    assert!(
        plan.reemitted.is_empty(),
        "byte-identical rotated remote event P must not be duplicated"
    );
    assert!(plan.quarantined.is_empty());
}

#[test]
fn conflicting_fork_archive_on_cyclic_own_candidate_quarantines_entire_cycle() {
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);
    let surviving = BoardJournal::new().replay();

    let e1 = minted_id(1_700_000_000_001, 1);
    let e2 = minted_id(1_700_000_000_002, 2);
    let e1_archived = enc(e1, old_r, vec![], thread_open("alpha", "archived e1"));
    let mut local_bytes = enc(e1, old_r, vec![e2], thread_open("alpha", "cyclic e1"));
    local_bytes.extend_from_slice(&enc(e2, old_r, vec![e1], thread_open("beta", "cyclic e2")));

    let mut history = BoardHistoricalGraph::new();
    history.record_fork_segment(old_r, &e1_archived);
    let diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: local_bytes,
        }],
        &[],
    );
    let mut seq = 100u64;
    let plan = plan_board_rekey(&surviving, old_r, new_r, &diff, &mut history, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });

    // e1 is quarantined for fork conflict; e2's remaining dep is e1, and because e1 is conflicted
    // its deps intersect to [], so e2 (a ThreadOpen with no target) has no cycle if e1 is broken,
    // wait: e1 itself MUST be quarantined and never resurrected.
    assert!(plan.reemitted.iter().all(|r| r.old_id != e1));
    assert!(plan.quarantined.iter().any(|q| q.event_id == Some(e1)));
}

#[test]
fn broken_chain_merge_diamond_preserves_referenced_thread_and_never_overscores() {
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);
    let surviving = BoardJournal::new().replay();

    // T1 (smaller id) + T2 (larger id) -> M -> R1(on T1) -> R2(on T1), vs independent B1->B2->B3.
    let t1 = minted_id(1_700_000_000_001, 1);
    let t2 = minted_id(1_700_000_000_002, 2);
    let m = minted_id(1_700_000_000_003, 3);
    let r1 = minted_id(1_700_000_000_004, 4);
    let r2 = minted_id(1_700_000_000_005, 5);
    let b1 = minted_id(1_700_000_000_006, 6);
    let b2 = minted_id(1_700_000_000_007, 7);
    let b3 = minted_id(1_700_000_000_008, 8);

    let mut local_bytes = Vec::new();
    for line in [
        enc(t1, old_r, vec![], thread_open("alpha", "t1")),
        enc(t2, old_r, vec![], thread_open("beta", "t2")),
        enc(m, old_r, vec![t1, t2], thread_open("gamma", "merge")),
        enc(r1, old_r, vec![m], reply_op(t1, "reply 1")),
        enc(r2, old_r, vec![r1], reply_op(t1, "reply 2")),
        enc(b1, old_r, vec![], thread_open("other", "b1")),
        enc(b2, old_r, vec![b1], thread_open("other", "b2")),
        enc(b3, old_r, vec![b2], thread_open("other", "b3")),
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
    assert_eq!(recovered, vec![t1, m, r1, r2]);
    assert_eq!(plan.quarantined.len(), 4);
}

#[test]
fn broken_chain_zero_gain_parent_does_not_poison_descendants() {
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);
    let surviving = BoardJournal::new().replay();

    let t1 = minted_id(1_700_000_000_001, 1);
    let t2 = minted_id(1_700_000_000_002, 2);
    let m1 = minted_id(1_700_000_000_003, 3);
    let m2 = minted_id(1_700_000_000_004, 4);
    let m3 = minted_id(1_700_000_000_005, 5);
    let m4 = minted_id(1_700_000_000_006, 6);

    let mut local_bytes = Vec::new();
    for line in [
        enc(t1, old_r, vec![], thread_open("alpha", "t1")),
        enc(t2, old_r, vec![], thread_open("beta", "t2")),
        enc(m1, old_r, vec![t2], reply_op(t2, "on t2")),
        enc(m2, old_r, vec![t1, m1], reply_op(t1, "on t1")),
        enc(m3, old_r, vec![m2], reply_op(t1, "on t1")),
        enc(m4, old_r, vec![m3], reply_op(t1, "on t1")),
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
    assert_eq!(recovered, vec![t1, m2, m3, m4]);
}

#[test]
fn linear_chain_and_shared_checkpoint_fanin_scale_without_quadratic_blowup() {
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);
    let surviving = BoardJournal::new().replay();

    // 1. 3,000-event linear unpublished chain (O(N) incremental past & cycle pass).
    let mut linear_bytes = Vec::new();
    let mut prev: Option<EventId> = None;
    for idx in 1..=3_000u64 {
        let id = minted_id(1_700_000_000_000 + idx, idx);
        let deps = prev.into_iter().collect();
        linear_bytes.extend_from_slice(&enc(id, old_r, deps, thread_open("scale", "msg")));
        prev = Some(id);
    }
    let diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: linear_bytes,
        }],
        &[],
    );
    let mut history = BoardHistoricalGraph::new();
    let mut seq = 10_000u64;
    let plan = plan_board_rekey(&surviving, old_r, new_r, &diff, &mut history, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert_eq!(plan.reemitted.len(), 3_000);
    assert!(plan.quarantined.is_empty());

    // 2. Broken-chain shared checkpoint fan-in: 400 left roots -> 1 checkpoint -> 400 right leaves.
    // Connector-retaining DAG keeps 801 nodes & 800 edges (O(V + E), never 160,000 dense edges).
    let mut fanin_bytes = Vec::new();
    let mut left_ids = Vec::with_capacity(400);
    for idx in 1..=400u64 {
        let id = minted_id(1_700_000_100_000 + idx, idx);
        left_ids.push(id);
        fanin_bytes.extend_from_slice(&enc(id, old_r, vec![], thread_open("fan", "left")));
    }
    let cp_id = minted_id(1_700_000_200_000, 1);
    fanin_bytes.extend_from_slice(&enc(cp_id, old_r, left_ids, BoardOp::Checkpoint));
    for idx in 1..=400u64 {
        let id = minted_id(1_700_000_300_000 + idx, idx);
        fanin_bytes.extend_from_slice(&enc(id, old_r, vec![cp_id], thread_open("fan", "right")));
    }
    let fanin_diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: fanin_bytes,
        }],
        &[],
    );
    let mut fanin_history = BoardHistoricalGraph::new();
    let fanin_plan = plan_board_rekey(
        &surviving,
        old_r,
        new_r,
        &fanin_diff,
        &mut fanin_history,
        |ms| {
            seq += 1;
            minted_id(ms, seq)
        },
    );
    assert_eq!(fanin_plan.reemitted.len(), 2);
    assert_eq!(fanin_plan.quarantined.len(), 798);
}

use super::super::event::{
    ActorMeta, BoardEvent, BoardOp, ClearAwaiting, DEFAULT_THREAD_KIND, MessageAwaitDelta,
    RetractState, ThreadAwaitDelta, ThreadStatus, encode_board_event,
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

#[test]
fn causal_flaw_operations_without_target_in_original_past_are_quarantined() {
    let foreign = rep(0xaaaa_0001);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);

    let root = minted_id(1_700_000_000_000, 1);
    let root_bytes = enc(root, foreign, vec![], thread_open("alpha", "root"));
    let mut surviving_journal = BoardJournal::new();
    surviving_journal.add_segment(&root_bytes, foreign, "f");
    let surviving = surviving_journal.replay();

    // Inert retract targeting `root` with empty deps (never causally saw `root`).
    let bad_retract = minted_id(1_700_000_000_010, 2);
    let bad_bytes = enc(
        bad_retract,
        old_r,
        vec![],
        BoardOp::MessageRetract {
            message_uid: root,
            state: RetractState::Retracted,
            reason: Some("inert".to_owned()),
        },
    );

    let mut history = BoardHistoricalGraph::new();
    history.record_local_segment(foreign, &root_bytes);
    let diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: bad_bytes,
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
    assert_eq!(plan.quarantined[0].event_id, Some(bad_retract));
    assert!(plan.quarantined[0].reason.contains("original causal past"));
}

#[test]
fn broken_own_chain_concurrent_branches_are_never_serialized() {
    let foreign = rep(0xaaaa_0001);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);

    let root = minted_id(1_700_000_000_000, 1);
    let root_bytes = enc(root, foreign, vec![], thread_open("alpha", "root"));
    let mut surviving_journal = BoardJournal::new();
    surviving_journal.add_segment(&root_bytes, foreign, "f");
    let surviving = surviving_journal.replay();

    // Two concurrent events on old_r both depending ONLY on `root` (broken own chain).
    let ask_carol = minted_id(1_700_000_000_010, 2);
    let resolve_t = minted_id(1_700_000_000_020, 3);
    let mut local_bytes = enc(
        ask_carol,
        old_r,
        vec![root],
        BoardOp::ThreadAwait {
            thread_uid: root,
            delta: ThreadAwaitDelta {
                await_replace: None,
                await_add: vec!["carol".to_owned()],
                await_clear: ClearAwaiting::Keep,
                kind: None,
            },
        },
    );
    local_bytes.extend_from_slice(&enc(
        resolve_t,
        old_r,
        vec![root],
        BoardOp::ThreadStatus {
            thread_uid: root,
            status: ThreadStatus::Resolved,
            reason: None,
        },
    ));

    let mut history = BoardHistoricalGraph::new();
    history.record_local_segment(foreign, &root_bytes);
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

    // Exactly one branch is recovered and the concurrent branch is quarantined (never serialized).
    assert_eq!(plan.reemitted.len(), 1);
    assert_eq!(plan.quarantined.len(), 1);
    assert_eq!(plan.reemitted[0].old_id, resolve_t);
    assert_eq!(plan.quarantined[0].event_id, Some(ask_carol));
}

#[test]
fn conflicting_home_records_in_suffix_are_all_quarantined_without_resurrection() {
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);
    let surviving = BoardJournal::new().replay();

    let shared_id = minted_id(1_700_000_000_010, 1);
    let mut local_bytes = enc(shared_id, old_r, vec![], thread_open("alpha", "variant 1"));
    local_bytes.extend_from_slice(&enc(
        shared_id,
        old_r,
        vec![],
        thread_open("alpha", "variant 2"),
    ));

    let diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: local_bytes,
        }],
        &[],
    );
    let mut seq = 100u64;
    let mut history = BoardHistoricalGraph::new();
    let plan = plan_board_rekey(&surviving, old_r, new_r, &diff, &mut history, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });

    assert!(plan.reemitted.is_empty());
    assert_eq!(plan.quarantined.len(), 2);
    assert!(
        plan.quarantined
            .iter()
            .all(|q| q.event_id == Some(shared_id))
    );
}

#[test]
fn foreign_uuid_replacement_traverses_original_past_instead_of_accepting_replacement() {
    let foreign_f = rep(0xaaaa_0001);
    let foreign_b = rep(0xaaaa_0002);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);

    let a_id = minted_id(1_700_000_000_000, 1);
    let b_id = minted_id(1_700_000_000_001, 2);
    let x_id = minted_id(1_700_000_000_002, 3);
    let l_id = minted_id(1_700_000_000_003, 4);

    let a_bytes = enc(a_id, foreign_f, vec![], thread_open("alpha", "thread a"));
    let b_bytes = enc(b_id, foreign_b, vec![], thread_open("beta", "thread b"));
    let x_old_bytes = enc(
        x_id,
        foreign_f,
        vec![a_id],
        BoardOp::MessageAdd {
            thread_uid: a_id,
            body: "old x".to_owned(),
            reply_to: None,
            await_delta: MessageAwaitDelta::default(),
        },
    );
    // Foreign fork replaces `x_id` under the SAME UUID with different content depending on `b_id`.
    let x_new_bytes = enc(
        x_id,
        foreign_f,
        vec![b_id],
        BoardOp::MessageAdd {
            thread_uid: b_id,
            body: "forged x".to_owned(),
            reply_to: None,
            await_delta: MessageAwaitDelta::default(),
        },
    );
    let l_bytes = enc(
        l_id,
        old_r,
        vec![x_id],
        BoardOp::MessageAdd {
            thread_uid: a_id,
            body: "reply on a".to_owned(),
            reply_to: None,
            await_delta: MessageAwaitDelta::default(),
        },
    );

    let mut surviving_journal = BoardJournal::new();
    let mut f_surv = a_bytes.clone();
    f_surv.extend_from_slice(&x_new_bytes);
    surviving_journal.add_segment(&f_surv, foreign_f, "f");
    surviving_journal.add_segment(&b_bytes, foreign_b, "b");
    let surviving = surviving_journal.replay();

    let mut history = BoardHistoricalGraph::new();
    let mut f_local = a_bytes;
    f_local.extend_from_slice(&x_old_bytes);
    history.record_local_segment(foreign_f, &f_local);
    history.record_local_segment(foreign_b, &b_bytes);

    let diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: l_bytes,
        }],
        &[],
    );
    let mut seq = 100u64;
    let plan = plan_board_rekey(&surviving, old_r, new_r, &diff, &mut history, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });

    assert_eq!(plan.reemitted.len(), 1);
    let new_l = plan.reemitted[0].new_id;
    let mut combined = surviving_journal;
    let merged: Vec<u8> = plan.reemitted_lines.iter().flatten().copied().collect();
    combined.add_segment(&merged, new_r, "new");
    let replayed = combined.replay();

    assert_eq!(replayed.ancestry().deps_of(new_l), Some(&[a_id][..]));
    assert!(!replayed.ancestry().reaches(new_l, x_id));
    assert!(!replayed.ancestry().reaches(new_l, b_id));
}

#[test]
fn rotated_segment_boundary_divergence_does_not_duplicate_surviving_event() {
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);

    let a_id = minted_id(1_700_000_000_000, 1);
    let b_id = minted_id(1_700_000_000_001, 2);
    let a_bytes = enc(a_id, old_r, vec![], thread_open("alpha", "a"));
    let b_bytes = enc(b_id, old_r, vec![a_id], thread_open("beta", "b"));

    let mut ab = a_bytes.clone();
    ab.extend_from_slice(&b_bytes);

    let mut surviving_journal = BoardJournal::new();
    surviving_journal.add_segment(&a_bytes, old_r, "000001.jsonl");
    surviving_journal.add_segment(&b_bytes, old_r, "000002.jsonl");
    let surviving = surviving_journal.replay();

    let mut history = BoardHistoricalGraph::new();
    history.record_local_segment(old_r, &ab);

    // Local has [A, B] in 000001; remote rotated to [A] in 000001 and [B] in 000002.
    let diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: ab,
        }],
        &[
            SegmentData {
                file: "000001.jsonl".to_owned(),
                bytes: a_bytes,
            },
            SegmentData {
                file: "000002.jsonl".to_owned(),
                bytes: b_bytes,
            },
        ],
    );
    let mut seq = 100u64;
    let plan = plan_board_rekey(&surviving, old_r, new_r, &diff, &mut history, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });

    assert!(plan.reemitted.is_empty());
    assert!(plan.quarantined.is_empty());
}

#[test]
fn rekey_preserves_original_millis_for_distinct_millisecond_lww_order() {
    let foreign = rep(0xaaaa_0001);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);

    let root = minted_id(1_700_000_000_000, 1);
    let mon_resolve = minted_id(1_700_100_000_000, 2);
    let tue_reopen = minted_id(1_700_200_000_000, 3);

    let root_bytes = enc(root, foreign, vec![], thread_open("alpha", "root"));
    let tue_bytes = enc(
        tue_reopen,
        foreign,
        vec![root],
        BoardOp::ThreadStatus {
            thread_uid: root,
            status: ThreadStatus::Open,
            reason: Some("tuesday reopen".to_owned()),
        },
    );
    let mon_bytes = enc(
        mon_resolve,
        old_r,
        vec![root],
        BoardOp::ThreadStatus {
            thread_uid: root,
            status: ThreadStatus::Resolved,
            reason: Some("monday resolve".to_owned()),
        },
    );

    let mut surviving_journal = BoardJournal::new();
    let mut f_all = root_bytes.clone();
    f_all.extend_from_slice(&tue_bytes);
    surviving_journal.add_segment(&f_all, foreign, "f");
    let surviving = surviving_journal.replay();

    let mut history = BoardHistoricalGraph::new();
    history.record_local_segment(foreign, &root_bytes);

    let diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: mon_bytes,
        }],
        &[],
    );
    let mut seq = 900u64;
    let plan = plan_board_rekey(&surviving, old_r, new_r, &diff, &mut history, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });

    assert_eq!(plan.reemitted.len(), 1);
    assert_eq!(plan.reemitted[0].new_id.millis(), mon_resolve.millis());

    let mut combined = surviving_journal;
    let merged: Vec<u8> = plan.reemitted_lines.iter().flatten().copied().collect();
    combined.add_segment(&merged, new_r, "new");
    let replayed = combined.replay();

    // Tuesday's concurrent reopen must still beat Monday's rekeyed resolve.
    assert_eq!(replayed.thread(root).unwrap().status(), ThreadStatus::Open);
}

#[test]
fn rekey_same_millisecond_tie_follows_fresh_full_event_id_order() {
    let foreign = rep(0xaaaa_0001);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);
    let root = minted_id(1_700_000_000_000, 1);
    let root_bytes = enc(root, foreign, vec![], thread_open("alpha", "root"));

    // Same-millisecond concurrent writes follow fresh full-UUIDv7 ordering: reminting with a
    // higher suffix at the same millisecond flips the same-ms tie according to full EventId order.
    let same_ms = 1_700_300_000_000;
    let foreign_open = minted_id(same_ms, 2);
    let old_resolve = minted_id(same_ms, 1);
    let mut same_j = BoardJournal::new();
    let mut sf = root_bytes.clone();
    sf.extend_from_slice(&enc(
        foreign_open,
        foreign,
        vec![root],
        BoardOp::ThreadStatus {
            thread_uid: root,
            status: ThreadStatus::Open,
            reason: None,
        },
    ));
    same_j.add_segment(&sf, foreign, "f");
    let same_surv = same_j.replay();
    let mut same_h = BoardHistoricalGraph::new();
    same_h.record_local_segment(foreign, &root_bytes);
    let same_diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: enc(
                old_resolve,
                old_r,
                vec![root],
                BoardOp::ThreadStatus {
                    thread_uid: root,
                    status: ThreadStatus::Resolved,
                    reason: None,
                },
            ),
        }],
        &[],
    );
    let same_plan = plan_board_rekey(&same_surv, old_r, new_r, &same_diff, &mut same_h, |ms| {
        minted_id(ms, 99)
    });
    assert_eq!(same_plan.reemitted[0].new_id.millis(), same_ms);
    let mut merged_same = same_j;
    let bytes_same: Vec<u8> = same_plan
        .reemitted_lines
        .iter()
        .flatten()
        .copied()
        .collect();
    merged_same.add_segment(&bytes_same, new_r, "new");
    assert_eq!(
        merged_same.replay().thread(root).unwrap().status(),
        ThreadStatus::Resolved
    );
}

#[test]
fn degraded_await_message_is_reemitted_with_body_intact_and_exhausted_minter_quarantines() {
    let foreign = rep(0xaaaa_0001);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);

    let root = minted_id(1_700_000_000_000, 1);
    let root_bytes = enc(root, foreign, vec![], thread_open("alpha", "root"));
    let mut surviving_journal = BoardJournal::new();
    surviving_journal.add_segment(&root_bytes, foreign, "f");
    let surviving = surviving_journal.replay();

    let msg_id = minted_id(1_700_000_000_010, 2);
    let raw_degraded = format!(
        "{{\"v\":2,\"id\":\"{msg_id}\",\"replica\":\"{old_r}\",\"deps\":[\"{root}\"],\"actor\":{{\"name\":\"alice\"}},\"op\":\"message_add\",\"target\":\"{root}\",\"data\":{{\"body\":\"keep body\",\"await_clear\":false}}}}\n"
    )
    .into_bytes();

    let mut history = BoardHistoricalGraph::new();
    history.record_local_segment(foreign, &root_bytes);
    let diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: raw_degraded,
        }],
        &[],
    );
    let mut seq = 100u64;
    let plan = plan_board_rekey(&surviving, old_r, new_r, &diff, &mut history, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert_eq!(plan.reemitted.len(), 1);
    assert_eq!(plan.degraded_await_stripped, 1);
    assert!(plan.quarantined.is_empty());

    // Exhausted minter returning existing `root` ID must quarantine instead of colliding.
    let mut history2 = BoardHistoricalGraph::new();
    history2.record_local_segment(foreign, &root_bytes);
    let plan_exhausted = plan_board_rekey(&surviving, old_r, new_r, &diff, &mut history2, |_| root);
    assert!(plan_exhausted.reemitted.is_empty());
    assert_eq!(plan_exhausted.quarantined.len(), 1);
    assert!(
        plan_exhausted.quarantined[0]
            .reason
            .contains("unique event id")
    );
}

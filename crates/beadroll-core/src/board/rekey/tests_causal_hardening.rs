use super::super::event::{
    ActorMeta, BoardEvent, BoardOp, DEFAULT_THREAD_KIND, MessageAwaitDelta, RetractState,
    ThreadStatus, encode_board_event,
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
fn post_pull_foreign_uuid_replacement_never_trusts_forged_event_or_invents_edges() {
    let foreign_f = rep(0xaaaa_0001);
    let foreign_b = rep(0xaaaa_0002);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);

    let a_id = minted_id(1_700_000_000_000, 1);
    let b_id = minted_id(1_700_000_000_001, 2);
    let x_id = minted_id(1_700_000_000_002, 3);
    let reply_both = minted_id(1_700_000_000_003, 4);
    let retract_x = minted_id(1_700_000_000_004, 5);

    let a_bytes = enc(a_id, foreign_f, vec![], thread_open("alpha", "thread a"));
    let b_bytes = enc(b_id, foreign_b, vec![], thread_open("beta", "thread b"));
    let x_old_bytes = enc(x_id, foreign_f, vec![a_id], reply_op(a_id, "old x"));
    let x_forged_bytes = enc(x_id, foreign_f, vec![b_id], reply_op(b_id, "forged x"));

    // Post-pull layout: canonical `local_home` has `a + x_forged`, archived `fork_home` has `a + x_old`.
    let mut surviving_journal = BoardJournal::new();
    let mut f_live = a_bytes.clone();
    f_live.extend_from_slice(&x_forged_bytes);
    surviving_journal.add_segment(&f_live, foreign_f, "f-live");
    surviving_journal.add_segment(&b_bytes, foreign_b, "b-live");
    let surviving = surviving_journal.replay();

    let mut f_archive = a_bytes;
    f_archive.extend_from_slice(&x_old_bytes);
    let mut history = BoardHistoricalGraph::new();
    history.record_local_segment(foreign_f, &f_live);
    history.record_local_segment(foreign_b, &b_bytes);
    history.record_fork_segment(foreign_f, &f_archive);

    // Reply on `a` depending on both `a` and `x` must drop conflicted `x` and depend only on `a`;
    // a follow-up retract targeting `x` must be quarantined rather than hitting `x_forged`.
    let mut local_bytes = enc(
        reply_both,
        old_r,
        vec![a_id, x_id],
        reply_op(a_id, "keep a"),
    );
    local_bytes.extend_from_slice(&enc(
        retract_x,
        old_r,
        vec![reply_both],
        BoardOp::MessageRetract {
            message_uid: x_id,
            state: RetractState::Retracted,
            reason: None,
        },
    ));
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

    assert_eq!(plan.reemitted.len(), 1);
    assert_eq!(plan.reemitted[0].old_id, reply_both);
    assert_eq!(plan.quarantined.len(), 1);
    assert_eq!(plan.quarantined[0].event_id, Some(retract_x));

    let mut combined = surviving_journal;
    let merged: Vec<u8> = plan.reemitted_lines.iter().flatten().copied().collect();
    combined.add_segment(&merged, new_r, "new");
    let replayed = combined.replay();
    let new_reply = plan.reemitted[0].new_id;
    assert_eq!(replayed.ancestry().deps_of(new_reply), Some(&[a_id][..]));
    assert!(!replayed.ancestry().reaches(new_reply, x_id));
    assert!(!replayed.ancestry().reaches(new_reply, b_id));
}

#[test]
fn conflicting_archived_variants_intersect_deps_and_never_leak_unrelated_edges() {
    let foreign_f = rep(0xaaaa_0001);
    let foreign_a = rep(0xaaaa_0002);
    let foreign_b = rep(0xaaaa_0003);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);

    let root = minted_id(1_700_000_000_000, 1);
    let ask_b = minted_id(1_700_000_000_001, 2);
    let x_id = minted_id(1_700_000_000_002, 3);
    let local_resolve = minted_id(1_700_000_000_003, 4);

    let root_bytes = enc(root, foreign_a, vec![], thread_open("alpha", "root"));
    let ask_b_bytes = enc(ask_b, foreign_b, vec![root], reply_op(root, "concurrent"));
    let x_v1 = enc(x_id, foreign_f, vec![root], reply_op(root, "variant 1"));
    let x_v2 = enc(
        x_id,
        foreign_f,
        vec![root, ask_b],
        reply_op(root, "variant 2"),
    );
    let resolve_bytes = enc(
        local_resolve,
        old_r,
        vec![x_id],
        BoardOp::ThreadStatus {
            thread_uid: root,
            status: ThreadStatus::Resolved,
            reason: None,
        },
    );

    let mut surviving_journal = BoardJournal::new();
    surviving_journal.add_segment(&root_bytes, foreign_a, "a");
    surviving_journal.add_segment(&ask_b_bytes, foreign_b, "b");
    let surviving = surviving_journal.replay();

    let mut history = BoardHistoricalGraph::new();
    history.record_local_segment(foreign_a, &root_bytes);
    history.record_local_segment(foreign_b, &ask_b_bytes);
    history.record_fork_segment(foreign_f, &x_v1);
    history.record_fork_segment(foreign_f, &x_v2);

    let diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: resolve_bytes,
        }],
        &[],
    );
    let mut seq = 100u64;
    let plan = plan_board_rekey(&surviving, old_r, new_r, &diff, &mut history, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });

    assert_eq!(plan.reemitted.len(), 1);
    let new_resolve = plan.reemitted[0].new_id;
    let mut combined = surviving_journal;
    let merged: Vec<u8> = plan.reemitted_lines.iter().flatten().copied().collect();
    combined.add_segment(&merged, new_r, "new");
    let replayed = combined.replay();

    // Common dep `root` survives; `ask_b` present in only one archived variant MUST NOT leak.
    assert_eq!(replayed.ancestry().deps_of(new_resolve), Some(&[root][..]));
    assert!(!replayed.ancestry().reaches(new_resolve, ask_b));
}

#[test]
fn non_transitive_fork_parent_replacement_fails_verification() {
    let foreign_f = rep(0xaaaa_0001);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);

    let dep_id = minted_id(1_700_000_000_000, 1);
    let child_id = minted_id(1_700_000_000_001, 2);
    let local_retract = minted_id(1_700_000_000_002, 3);

    let dep_old = enc(dep_id, foreign_f, vec![], thread_open("alpha", "old dep"));
    let dep_forged = enc(dep_id, foreign_f, vec![], thread_open("beta", "forged dep"));
    let child_bytes = enc(
        child_id,
        foreign_f,
        vec![dep_id],
        reply_op(dep_id, "same child payload"),
    );

    let mut surviving_journal = BoardJournal::new();
    let mut surv_seg = dep_forged.clone();
    surv_seg.extend_from_slice(&child_bytes);
    surviving_journal.add_segment(&surv_seg, foreign_f, "f");
    let surviving = surviving_journal.replay();

    // History saw `dep_old` + `dep_forged` (conflicted) and archived `child_bytes` only in fork.
    let mut history = BoardHistoricalGraph::new();
    history.record_local_segment(foreign_f, &dep_forged);
    history.record_fork_segment(foreign_f, &dep_old);
    history.record_fork_segment(foreign_f, &child_bytes);

    let retract_bytes = enc(
        local_retract,
        old_r,
        vec![child_id],
        BoardOp::MessageRetract {
            message_uid: child_id,
            state: RetractState::Retracted,
            reason: None,
        },
    );
    let diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: retract_bytes,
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
    assert_eq!(plan.quarantined[0].event_id, Some(local_retract));
}

#[test]
fn cross_replica_home_conflict_is_quarantined_and_never_resurrected() {
    let foreign_f = rep(0xaaaa_0001);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);

    let shared_id = minted_id(1_700_000_000_000, 1);
    let foreign_variant = enc(
        shared_id,
        foreign_f,
        vec![],
        thread_open("alpha", "foreign"),
    );
    let own_variant = enc(shared_id, old_r, vec![], thread_open("beta", "own"));

    let mut surviving_journal = BoardJournal::new();
    surviving_journal.add_segment(&foreign_variant, foreign_f, "f");
    let surviving = surviving_journal.replay();

    let mut history = BoardHistoricalGraph::new();
    history.record_local_segment(foreign_f, &foreign_variant);

    let diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: own_variant,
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
    assert_eq!(plan.quarantined[0].event_id, Some(shared_id));
}

#[test]
fn already_placed_published_prefix_event_is_never_duplicated_even_without_local_foreign_digest() {
    let foreign_f = rep(0xaaaa_0001);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);

    let x_id = minted_id(1_700_000_000_000, 1);
    let p_id = minted_id(1_700_000_000_001, 2);
    let x_remote = enc(x_id, foreign_f, vec![], thread_open("alpha", "restored x"));
    let p_bytes = enc(p_id, old_r, vec![x_id], thread_open("beta", "published p"));

    let mut surviving_journal = BoardJournal::new();
    surviving_journal.add_segment(&x_remote, foreign_f, "f");
    surviving_journal.add_segment(&p_bytes, old_r, "o");
    let surviving = surviving_journal.replay();
    assert!(surviving.ancestry().contains(p_id));

    // Local history lacks `x_remote` (simulating remote restoring missing foreign ancestor X).
    let mut history = BoardHistoricalGraph::new();
    history.record_local_segment(old_r, &p_bytes);

    let diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: p_bytes.clone(),
        }],
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: p_bytes,
        }],
    );
    let mut seq = 100u64;
    let plan = plan_board_rekey(&surviving, old_r, new_r, &diff, &mut history, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });

    assert!(
        plan.reemitted.is_empty(),
        "already-placed published event P must not be duplicated"
    );
    assert!(plan.quarantined.is_empty());
}

#[test]
fn causal_dependency_cycles_are_quarantined_cleanly() {
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);
    let surviving = BoardJournal::new().replay();

    let e1 = minted_id(1_700_000_000_001, 1);
    let e2 = minted_id(1_700_000_000_002, 2);
    let mut local_bytes = enc(e1, old_r, vec![e2], thread_open("alpha", "cycle 1"));
    local_bytes.extend_from_slice(&enc(e2, old_r, vec![e1], thread_open("beta", "cycle 2")));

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

    assert!(plan.reemitted.is_empty());
    assert_eq!(plan.quarantined.len(), 2);
}

#[test]
fn broken_chain_scores_viable_standalone_branch_over_longer_vanished_target_branch() {
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);
    let surviving = BoardJournal::new().replay();

    let vanished = minted_id(1_700_000_000_000, 1);
    let valid_thread = minted_id(1_700_000_000_010, 2);
    let dead_reply_1 = minted_id(1_700_000_000_020, 3);
    let dead_reply_2 = minted_id(1_700_000_000_030, 4);

    // Branch A: 1 viable ThreadOpen. Branch B: 2 chained replies to vanished thread.
    let mut local_bytes = enc(
        valid_thread,
        old_r,
        vec![],
        thread_open("alpha", "survives"),
    );
    local_bytes.extend_from_slice(&enc(
        dead_reply_1,
        old_r,
        vec![vanished],
        reply_op(vanished, "dead 1"),
    ));
    local_bytes.extend_from_slice(&enc(
        dead_reply_2,
        old_r,
        vec![dead_reply_1],
        reply_op(vanished, "dead 2"),
    ));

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

    assert_eq!(plan.reemitted.len(), 1);
    assert_eq!(plan.reemitted[0].old_id, valid_thread);
    assert_eq!(plan.quarantined.len(), 2);
}

#[test]
fn broken_chain_reply_with_dual_parents_selects_parent_holding_target_thread() {
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);
    let surviving = BoardJournal::new().replay();

    let t1 = minted_id(1_700_000_000_001, 1);
    let t2 = minted_id(1_700_000_000_002, 2);
    let m_on_t1 = minted_id(1_700_000_000_003, 3);

    // Concurrent t1 (smaller id) and t2 (larger id); m_on_t1 depends on both [t1, t2] and replies
    // to t1. The DAG selector must prefer [t1, m_on_t1] (2 viable) over [t2, m_on_t1] (1 viable).
    let mut local_bytes = enc(t1, old_r, vec![], thread_open("alpha", "t1"));
    local_bytes.extend_from_slice(&enc(t2, old_r, vec![], thread_open("beta", "t2")));
    local_bytes.extend_from_slice(&enc(
        m_on_t1,
        old_r,
        vec![t1, t2],
        reply_op(t1, "reply on t1"),
    ));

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

    assert_eq!(plan.reemitted.len(), 2);
    assert_eq!(plan.reemitted[0].old_id, t1);
    assert_eq!(plan.reemitted[1].old_id, m_on_t1);
    assert_eq!(plan.quarantined.len(), 1);
    assert_eq!(plan.quarantined[0].event_id, Some(t2));
}

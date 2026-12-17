use super::super::event::{
    ActorMeta, BoardEvent, BoardOp, DEFAULT_THREAD_KIND, MessageAwaitDelta, RetractState,
    ThreadStatus, encode_board_event,
};
use super::super::grammar::BOARD_MAX_DEPS;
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

fn reply(thread_uid: EventId, body: &str, reply_to: Option<EventId>) -> BoardOp {
    BoardOp::MessageAdd {
        thread_uid,
        body: body.to_owned(),
        reply_to,
        await_delta: MessageAwaitDelta::default(),
    }
}

#[test]
fn diff_classifies_matches_extends_and_diverged_segments() {
    let a = b"{\"a\":1}\n".to_vec();
    let b = b"{\"b\":2}\n".to_vec();
    let c = b"{\"c\":3}\n".to_vec();
    let mut ab = a.clone();
    ab.extend_from_slice(&b);
    let mut ac = a.clone();
    ac.extend_from_slice(&c);

    let behind = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: a.clone(),
        }],
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: ab.clone(),
        }],
    );
    assert_eq!(
        behind.relation,
        ReplicaSegmentRelation::MatchesOrBehindRemote
    );
    assert!(behind.suffix_lines.is_empty());
    assert_eq!(behind.published_lines.len(), 1);

    let extends = diff_replica_segments(
        &[
            SegmentData {
                file: "000001.jsonl".to_owned(),
                bytes: ab.clone(),
            },
            SegmentData {
                file: "000002.jsonl".to_owned(),
                bytes: c.clone(),
            },
        ],
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: a.clone(),
        }],
    );
    assert_eq!(extends.relation, ReplicaSegmentRelation::LocalExtendsRemote);
    assert_eq!(extends.published_lines.len(), 1);
    assert_eq!(extends.suffix_lines.len(), 2);
    assert_eq!(
        extends.truncate_old,
        vec![OldSegmentTruncate {
            file: "000001.jsonl".to_owned(),
            keep_len: a.len() as u64,
            orig_len: ab.len() as u64,
        }]
    );
    assert_eq!(extends.remove_old, vec!["000002.jsonl".to_owned()]);

    let diverged = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: ab,
        }],
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: ac,
        }],
    );
    assert_eq!(diverged.relation, ReplicaSegmentRelation::Diverged);
    assert_eq!(diverged.published_lines.len(), 1);
    assert_eq!(diverged.suffix_lines.len(), 1);
    assert_eq!(diverged.suffix_lines[0].raw, b"{\"b\":2}");
    assert_eq!(
        diverged.truncate_old,
        vec![OldSegmentTruncate {
            file: "000001.jsonl".to_owned(),
            keep_len: a.len() as u64,
            orig_len: (a.len() + b.len()) as u64,
        }]
    );
    assert!(diverged.remove_old.is_empty());
}

#[test]
fn foreign_fork_recovers_maximal_surviving_past_without_widening_onto_concurrent_frontier() {
    let foreign_f = rep(0xaaaa_0001);
    let foreign_g = rep(0xaaaa_0002);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);

    let f1 = minted_id(1_700_000_000_000, 1);
    let f2_vanished = minted_id(1_700_000_000_001, 2);
    let f2_alt = minted_id(1_700_000_000_002, 3);
    let g1_unrelated = minted_id(1_700_000_000_003, 4);
    let l1_reply = minted_id(1_700_000_000_004, 5);

    let f1_bytes = enc(f1, foreign_f, vec![], thread_open("alpha", "root"));
    let f2_vanished_bytes = enc(
        f2_vanished,
        foreign_f,
        vec![f1],
        reply(f1, "vanished", None),
    );
    let f2_alt_bytes = enc(f2_alt, foreign_f, vec![f1], reply(f1, "alt", None));
    let g1_bytes = enc(
        g1_unrelated,
        foreign_g,
        vec![],
        thread_open("beta", "unrelated"),
    );
    // Local reply depended transitively on f1 through f2_vanished, never on f2_alt or g1.
    let l1_bytes = enc(
        l1_reply,
        old_r,
        vec![f2_vanished],
        reply(f1, "local reply", None),
    );

    let mut surviving_journal = BoardJournal::new();
    let mut f_surviving = f1_bytes;
    f_surviving.extend_from_slice(&f2_alt_bytes);
    surviving_journal.add_segment(&f_surviving, foreign_f, "f");
    surviving_journal.add_segment(&g1_bytes, foreign_g, "g");
    let surviving = surviving_journal.replay();

    let mut historical = BoardHistoricalGraph::new();
    historical.record_local_segment(foreign_f, &f_surviving);
    historical.record_local_segment(foreign_g, &g1_bytes);
    historical.record_fork_segment(foreign_f, &f2_vanished_bytes);

    let diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: l1_bytes,
        }],
        &[],
    );
    let mut next_seq = 100u64;
    let plan = plan_board_rekey(
        &surviving,
        old_r,
        new_r,
        &diff,
        &mut historical,
        |orig_ms| {
            next_seq += 1;
            minted_id(orig_ms, next_seq)
        },
    );

    assert_eq!(plan.reemitted.len(), 1);
    assert!(plan.quarantined.is_empty());
    let new_l1 = plan.reemitted[0].new_id;
    assert_eq!(new_l1.millis(), l1_reply.millis());

    let mut combined = surviving_journal.clone();
    let merged_new: Vec<u8> = plan.reemitted_lines.iter().flatten().copied().collect();
    combined.add_segment(&merged_new, new_r, "new");
    let replayed = combined.replay();

    assert!(replayed.ancestry().contains(new_l1));
    assert_eq!(replayed.ancestry().deps_of(new_l1), Some(&[f1][..]));
    assert!(!replayed.ancestry().reaches(new_l1, f2_alt));
    assert!(!replayed.ancestry().reaches(new_l1, g1_unrelated));
    assert_eq!(replayed.message(new_l1).unwrap().body, "local reply");
}

fn build_vanished_target_segment(
    old_r: ReplicaId,
    surviving_root: EventId,
    vanished_thread: EventId,
    vanished_msg: EventId,
) -> (Vec<u8>, EventId, EventId) {
    let local_open = minted_id(1_700_000_000_010, 10);
    let local_reply_to_own = minted_id(1_700_000_000_011, 11);
    let local_retract_own = minted_id(1_700_000_000_012, 12);
    let local_reply_vanished_thread = minted_id(1_700_000_000_013, 13);
    let local_reply_vanished_msg = minted_id(1_700_000_000_014, 14);
    let local_status_surviving = minted_id(1_700_000_000_015, 15);
    let mut local_bytes = Vec::new();
    for line in [
        enc(
            local_open,
            old_r,
            vec![surviving_root],
            thread_open("beta", "local thread"),
        ),
        enc(
            local_reply_to_own,
            old_r,
            vec![local_open],
            reply(local_open, "reply to local", Some(local_open)),
        ),
        enc(
            local_retract_own,
            old_r,
            vec![local_reply_to_own],
            BoardOp::MessageRetract {
                message_uid: local_reply_to_own,
                state: RetractState::Retracted,
                reason: Some("typo".to_owned()),
            },
        ),
        enc(
            local_reply_vanished_thread,
            old_r,
            vec![local_retract_own, vanished_thread],
            reply(vanished_thread, "lost thread", None),
        ),
        enc(
            local_reply_vanished_msg,
            old_r,
            vec![local_reply_vanished_thread, vanished_msg],
            reply(surviving_root, "lost parent msg", Some(vanished_msg)),
        ),
        enc(
            local_status_surviving,
            old_r,
            vec![local_reply_vanished_msg],
            BoardOp::ThreadStatus {
                thread_uid: surviving_root,
                status: ThreadStatus::Resolved,
                reason: Some("done".to_owned()),
            },
        ),
    ] {
        local_bytes.extend_from_slice(&line);
    }
    (
        local_bytes,
        local_reply_vanished_thread,
        local_reply_vanished_msg,
    )
}

#[test]
fn vanished_thread_open_and_reply_to_targets_are_quarantined_while_remapped_chain_survives() {
    let foreign_f = rep(0xaaaa_0001);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);

    let surviving_root = minted_id(1_700_000_000_000, 1);
    let vanished_thread = minted_id(1_700_000_000_001, 2);
    let vanished_msg = minted_id(1_700_000_000_002, 3);

    let mut surviving_journal = BoardJournal::new();
    let root_bytes = enc(
        surviving_root,
        foreign_f,
        vec![],
        thread_open("alpha", "root"),
    );
    surviving_journal.add_segment(&root_bytes, foreign_f, "f");
    let surviving = surviving_journal.replay();

    let (local_bytes, local_reply_vanished_thread, local_reply_vanished_msg) =
        build_vanished_target_segment(old_r, surviving_root, vanished_thread, vanished_msg);

    let diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: local_bytes,
        }],
        &[],
    );
    let mut historical = BoardHistoricalGraph::new();
    historical.record_local_segment(foreign_f, &root_bytes);
    let mut seq = 500u64;
    let plan = plan_board_rekey(
        &surviving,
        old_r,
        new_r,
        &diff,
        &mut historical,
        |orig_ms| {
            seq += 1;
            minted_id(orig_ms, seq)
        },
    );

    assert_eq!(plan.reemitted.len(), 4);
    assert_eq!(plan.quarantined.len(), 2);
    assert_eq!(
        plan.quarantined[0].event_id,
        Some(local_reply_vanished_thread)
    );
    assert_eq!(plan.quarantined[1].event_id, Some(local_reply_vanished_msg));

    let mut combined = surviving_journal;
    let merged_new: Vec<u8> = plan.reemitted_lines.iter().flatten().copied().collect();
    combined.add_segment(&merged_new, new_r, "new");
    let replayed = combined.replay();

    assert!(replayed.pending().is_empty());
    assert!(!replayed.has_chain_break(new_r));
    let new_open = plan.reemitted[0].new_id;
    let new_reply = plan.reemitted[1].new_id;
    assert_eq!(replayed.thread(new_open).unwrap().channel, "beta");
    assert_eq!(
        replayed.message(new_reply).unwrap().reply_to,
        Some(new_open)
    );
    assert!(replayed.message(new_reply).unwrap().is_retracted());
    assert_eq!(
        replayed.thread(surviving_root).unwrap().status(),
        ThreadStatus::Resolved
    );
}

#[test]
fn rekey_inserts_checkpoints_when_surviving_deps_exceed_limit() {
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);

    let mut surviving_journal = BoardJournal::new();
    let mut base_ids = Vec::new();
    // Create 1,025 concurrent roots across distinct replicas so surviving past exceeds 1,024.
    for idx in 0..=(BOARD_MAX_DEPS as u32) {
        let r = rep(0x1000_0000 + idx);
        let id = minted_id(1_700_000_000_000, u64::from(idx) + 1);
        base_ids.push(id);
        let bytes = enc(id, r, vec![], thread_open("scale", "root"));
        surviving_journal.add_segment(&bytes, r, "s");
    }
    let surviving = surviving_journal.replay();

    // Two synthetic vanished bridge events whose union reaches all 1,025 roots.
    let bridge_rep = rep(0xaaaa_9999);
    let bridge_a = minted_id(1_700_000_050_000, 1);
    let bridge_b = minted_id(1_700_000_050_000, 2);
    let mut historical = BoardHistoricalGraph::new();
    for (idx, &id) in base_ids.iter().enumerate() {
        let r = rep(0x1000_0000 + idx as u32);
        let bytes = enc(id, r, vec![], thread_open("scale", "root"));
        historical.record_local_segment(r, &bytes);
    }
    let bridge_a_bytes = enc(
        bridge_a,
        bridge_rep,
        base_ids[..600].to_vec(),
        BoardOp::Checkpoint,
    );
    let bridge_b_bytes = enc(
        bridge_b,
        bridge_rep,
        base_ids[600..].to_vec(),
        BoardOp::Checkpoint,
    );
    historical.record_fork_segment(bridge_rep, &bridge_a_bytes);
    historical.record_fork_segment(bridge_rep, &bridge_b_bytes);

    let local_open = minted_id(1_700_000_060_000, 1);
    let local_bytes = enc(
        local_open,
        old_r,
        vec![bridge_a, bridge_b],
        thread_open("scale", "after bridges"),
    );
    let diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: local_bytes,
        }],
        &[],
    );
    let mut seq = 1u64;
    let plan = plan_board_rekey(
        &surviving,
        old_r,
        new_r,
        &diff,
        &mut historical,
        |orig_ms| {
            seq += 1;
            minted_id(orig_ms, seq)
        },
    );

    assert_eq!(plan.checkpoints.len(), 1);
    assert_eq!(plan.reemitted.len(), 1);
    assert_eq!(plan.reemitted_lines.len(), 2);

    let mut combined = surviving_journal;
    let merged_new: Vec<u8> = plan.reemitted_lines.iter().flatten().copied().collect();
    combined.add_segment(&merged_new, new_r, "new");
    let replayed = combined.replay();

    let new_open = plan.reemitted[0].new_id;
    assert!(replayed.ancestry().contains(new_open));
    assert!(!replayed.has_chain_break(new_r));
    for base in &base_ids {
        assert!(replayed.ancestry().reaches(new_open, *base));
    }
}

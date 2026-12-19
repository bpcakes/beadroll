use super::super::event::{
    ActorMeta, BoardEvent, BoardOp, DEFAULT_THREAD_KIND, EncodeError, MessageAwaitDelta,
    RetractState, ThreadStatus, encode_board_event,
};
use super::super::grammar::BOARD_MAX_DEPS;
use super::super::journal::BoardJournal;
use super::*;
use crate::id::{EventId, ReplicaId};
use crate::json;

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

    let count_origin = |diff: &ReplicaSegmentDiff, origin: CandidateOrigin| {
        diff.lines.iter().filter(|l| l.origin == origin).count()
    };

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
    assert_eq!(count_origin(&behind, CandidateOrigin::UnpublishedSuffix), 0);
    assert_eq!(count_origin(&behind, CandidateOrigin::PublishedPrefix), 1);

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
    assert_eq!(count_origin(&extends, CandidateOrigin::PublishedPrefix), 1);
    assert_eq!(
        count_origin(&extends, CandidateOrigin::UnpublishedSuffix),
        2
    );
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
    assert_eq!(count_origin(&diverged, CandidateOrigin::PublishedPrefix), 1);
    let div_suffix: Vec<&CandidateLine> = diverged
        .lines
        .iter()
        .filter(|l| l.origin == CandidateOrigin::UnpublishedSuffix)
        .collect();
    assert_eq!(div_suffix.len(), 1);
    assert_eq!(div_suffix[0].raw, b"{\"b\":2}");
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
fn recovers_maximal_surviving_deps_without_widening_and_quarantines_vanished_bridge() {
    let foreign_f = rep(0xaaaa_0001);
    let foreign_g = rep(0xaaaa_0002);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);

    let root = minted_id(1_700_000_000_000, 1);
    let vanished = minted_id(1_700_000_000_001, 2);
    let alt = minted_id(1_700_000_000_002, 3);
    let unrelated = minted_id(1_700_000_000_003, 4);
    let local_ok = minted_id(1_700_000_000_004, 5);
    let local_bridged_only = minted_id(1_700_000_000_005, 6);

    let mut f_surviving = enc(root, foreign_f, vec![], thread_open("alpha", "root"));
    f_surviving.extend_from_slice(&enc(alt, foreign_f, vec![root], reply(root, "alt", None)));
    let g_bytes = enc(unrelated, foreign_g, vec![], thread_open("beta", "other"));

    let mut surviving_journal = BoardJournal::new();
    surviving_journal.add_segment(&f_surviving, foreign_f, "f");
    surviving_journal.add_segment(&g_bytes, foreign_g, "g");
    let surviving = surviving_journal.replay();

    // Event with direct surviving dep [root] plus vanished [vanished] preserves ONLY [root].
    let ok_bytes = enc(
        local_ok,
        old_r,
        vec![root, vanished],
        reply(root, "local reply", None),
    );
    let diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: ok_bytes,
        }],
        &[],
    );
    let mut seq = 100u64;
    let plan = plan_board_rekey(&surviving, old_r, new_r, &diff, |orig_ms| {
        seq += 1;
        minted_id(orig_ms, seq)
    });
    assert_eq!(plan.reemitted.len(), 1);
    assert!(plan.quarantined.is_empty());
    let new_ok = plan.reemitted[0].new_id;
    assert_eq!(new_ok.millis(), local_ok.millis());

    let mut combined = surviving_journal;
    let merged: Vec<u8> = plan.reemitted_lines.iter().flatten().copied().collect();
    combined.add_segment(&merged, new_r, "new");
    let replayed = combined.replay();
    assert_eq!(replayed.ancestry().deps_of(new_ok), Some(&[root][..]));
    assert!(!replayed.ancestry().reaches(new_ok, alt));
    assert!(!replayed.ancestry().reaches(new_ok, unrelated));

    // Event whose sole dependency vanished is conservatively quarantined (no fork-archive guessing).
    let bridged_bytes = enc(
        local_bridged_only,
        old_r,
        vec![vanished],
        reply(root, "vanished bridge", None),
    );
    let diff_bridged = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: bridged_bytes,
        }],
        &[],
    );
    let plan_bridged = plan_board_rekey(&surviving, old_r, new_r, &diff_bridged, |orig_ms| {
        seq += 1;
        minted_id(orig_ms, seq)
    });
    assert!(plan_bridged.reemitted.is_empty());
    assert_eq!(plan_bridged.quarantined.len(), 1);
    assert_eq!(
        plan_bridged.quarantined[0].event_id,
        Some(local_bridged_only)
    );
}

#[test]
fn vanished_thread_open_and_reply_to_targets_are_quarantined_while_remapped_chain_survives() {
    let foreign_f = rep(0xaaaa_0001);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);

    let surviving_root = minted_id(1_700_000_000_000, 1);
    let vanished_thread = minted_id(1_700_000_000_001, 2);
    let vanished_msg = minted_id(1_700_000_000_002, 3);
    let local_open = minted_id(1_700_000_000_010, 10);
    let local_reply = minted_id(1_700_000_000_011, 11);
    let local_retract = minted_id(1_700_000_000_012, 12);
    let local_bad_thread = minted_id(1_700_000_000_013, 13);
    let local_bad_reply = minted_id(1_700_000_000_014, 14);
    let local_status = minted_id(1_700_000_000_015, 15);

    let root_bytes = enc(surviving_root, foreign_f, vec![], thread_open("alpha", "r"));
    let mut surv_j = BoardJournal::new();
    surv_j.add_segment(&root_bytes, foreign_f, "f");
    let surviving = surv_j.replay();

    let mut local_bytes = Vec::new();
    for line in [
        enc(
            local_open,
            old_r,
            vec![surviving_root],
            thread_open("beta", "local thread"),
        ),
        enc(
            local_reply,
            old_r,
            vec![local_open],
            reply(local_open, "reply to local", Some(local_open)),
        ),
        enc(
            local_retract,
            old_r,
            vec![local_reply],
            BoardOp::MessageRetract {
                message_uid: local_reply,
                state: RetractState::Retracted,
                reason: Some("typo".to_owned()),
            },
        ),
        enc(
            local_bad_thread,
            old_r,
            vec![local_retract, vanished_thread],
            reply(vanished_thread, "doomed", None),
        ),
        enc(
            local_bad_reply,
            old_r,
            vec![local_bad_thread, vanished_msg],
            reply(surviving_root, "doomed reply_to", Some(vanished_msg)),
        ),
        enc(
            local_status,
            old_r,
            vec![local_bad_reply],
            BoardOp::ThreadStatus {
                thread_uid: surviving_root,
                status: ThreadStatus::Resolved,
                reason: Some("done".to_owned()),
            },
        ),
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
    let mut seq = 1u64;
    let plan = plan_board_rekey(&surviving, old_r, new_r, &diff, |orig_ms| {
        seq += 1;
        minted_id(orig_ms, seq)
    });
    assert_eq!(plan.reemitted.len(), 4);
    assert_eq!(plan.quarantined.len(), 2);

    let mut combined = surv_j;
    let merged: Vec<u8> = plan.reemitted_lines.iter().flatten().copied().collect();
    combined.add_segment(&merged, new_r, "new");
    let replayed = combined.replay();
    assert!(replayed.pending().is_empty());
    let new_open = plan.reemitted[0].new_id;
    let new_reply = plan.reemitted[1].new_id;
    assert_eq!(replayed.message(new_reply).unwrap().thread_uid, new_open);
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
fn rekey_inserts_bounded_checkpoints_for_wide_surviving_deps_and_oversized_actor() {
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);
    let total_bases = BOARD_MAX_DEPS + 1;
    let mut surviving_journal = BoardJournal::new();
    let mut base_ids = Vec::with_capacity(total_bases);
    for idx in 0..total_bases {
        let r = rep(0x1000_0000 + idx as u32);
        let id = minted_id(1_700_000_000_000 + idx as u64, (idx as u64) + 1);
        base_ids.push(id);
        let bytes = enc(id, r, vec![], thread_open("scale", "root"));
        surviving_journal.add_segment(&bytes, r, "s");
    }
    let surviving = surviving_journal.replay();

    // Two own checkpoints fan in all 1,025 surviving bases; the final event carries a huge
    // `actor.project` that forces bounded `ActorMeta::named` on compaction checkpoints.
    let cp_a = minted_id(1_700_000_050_000, 1);
    let cp_b = minted_id(1_700_000_050_000, 2);
    let local_open = minted_id(1_700_000_060_000, 1);
    let big_actor = ActorMeta {
        name: "alice".to_owned(),
        agent: None,
        thread: None,
        project: Some("p".repeat(261_780)),
    };
    assert!(matches!(
        encode_board_event(&BoardEvent {
            id: minted_id(1_700_000_060_001, 2),
            replica: new_r,
            deps: base_ids[..6].to_vec(),
            actor: big_actor.clone(),
            op: BoardOp::Checkpoint,
        }),
        Err(EncodeError::LineTooLarge { .. })
    ));

    let mut local_bytes = enc(cp_a, old_r, base_ids[..600].to_vec(), BoardOp::Checkpoint);
    local_bytes.extend_from_slice(&enc(
        cp_b,
        old_r,
        base_ids[600..].to_vec(),
        BoardOp::Checkpoint,
    ));
    local_bytes.extend_from_slice(
        &encode_board_event(&BoardEvent {
            id: local_open,
            replica: old_r,
            deps: vec![cp_a, cp_b],
            actor: big_actor,
            op: thread_open("scale", "after checkpoints"),
        })
        .unwrap(),
    );

    let diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: local_bytes,
        }],
        &[],
    );
    let mut attempts = 0;
    let failed = plan_board_rekey(&surviving, old_r, new_r, &diff, |ms| {
        attempts += 1;
        minted_id(ms, 2)
    });
    assert_eq!(attempts, 1 + 64);
    assert_eq!(failed.quarantined.len(), 1);
    assert!(failed.checkpoints.is_empty());
    assert!(failed.reemitted_lines.is_empty());

    let mut seq = 1u64;
    let plan = plan_board_rekey(&surviving, old_r, new_r, &diff, |orig_ms| {
        seq += 1;
        minted_id(orig_ms, seq)
    });
    assert!(plan.quarantined.is_empty());
    assert_eq!(plan.reemitted.len(), 1);
    assert!(!plan.checkpoints.is_empty());
    for cp_line in &plan.reemitted_lines[..plan.checkpoints.len()] {
        let parsed = json::parse(cp_line).unwrap();
        let actor_obj = parsed
            .value
            .as_object()
            .unwrap()
            .get("actor")
            .unwrap()
            .as_object()
            .unwrap();
        assert_eq!(actor_obj.len(), 1);
        assert_eq!(
            actor_obj.get("name").and_then(json::Value::as_str),
            Some("alice")
        );
    }

    let mut combined = surviving_journal;
    let merged: Vec<u8> = plan.reemitted_lines.iter().flatten().copied().collect();
    combined.add_segment(&merged, new_r, "new");
    let replayed = combined.replay();
    assert!(replayed.pending().is_empty());
    let recovered = plan.reemitted[0].new_id;
    assert!(replayed.ancestry().reaches(recovered, base_ids[0]));
    assert!(
        replayed
            .ancestry()
            .reaches(recovered, base_ids[total_bases - 1])
    );
}

#[test]
fn broken_own_chain_cycles_and_conflicts_are_conservatively_quarantined() {
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);
    let empty_surv = BoardJournal::new().replay();
    let mut seq = 10u64;

    // 1. Concurrent broken own branch: second root does not descend from first -> quarantined.
    let first = minted_id(1_700_001_000_001, 1);
    let concurrent = minted_id(1_700_001_000_002, 2);
    let mut broken_bytes = enc(first, old_r, vec![], thread_open("a", "first"));
    broken_bytes.extend_from_slice(&enc(
        concurrent,
        old_r,
        vec![],
        thread_open("b", "concurrent"),
    ));
    let diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: broken_bytes,
        }],
        &[],
    );
    let plan = plan_board_rekey(&empty_surv, old_r, new_r, &diff, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert_eq!(plan.reemitted.len(), 1);
    assert_eq!(plan.reemitted[0].old_id, first);
    assert_eq!(plan.quarantined.len(), 1);
    assert_eq!(plan.quarantined[0].event_id, Some(concurrent));

    // 2. Own dependency cycle and conflicting duplicate IDs are both quarantined cleanly.
    let cyc_a = minted_id(1_700_001_000_010, 10);
    let cyc_b = minted_id(1_700_001_000_011, 11);
    let dup_id = minted_id(1_700_001_000_012, 12);
    let mut bad_bytes = enc(cyc_a, old_r, vec![cyc_b], thread_open("a", "ca"));
    bad_bytes.extend_from_slice(&enc(cyc_b, old_r, vec![cyc_a], thread_open("a", "cb")));
    bad_bytes.extend_from_slice(&enc(dup_id, old_r, vec![], thread_open("a", "dup one")));
    bad_bytes.extend_from_slice(&enc(dup_id, old_r, vec![], thread_open("a", "dup two")));
    let diff_bad = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: bad_bytes,
        }],
        &[],
    );
    let plan_bad = plan_board_rekey(&empty_surv, old_r, new_r, &diff_bad, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert!(plan_bad.reemitted.is_empty());
    assert_eq!(plan_bad.quarantined.len(), 4);
}

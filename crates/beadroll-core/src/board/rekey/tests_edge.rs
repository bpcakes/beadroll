use super::super::event::{
    ActorMeta, BoardEvent, BoardOp, DEFAULT_THREAD_KIND, MessageAwaitDelta, encode_board_event,
};
use super::super::journal::BoardJournal;
use super::*;

fn minted_id(ms: u64, seq: u64) -> EventId {
    let mut bytes = [0u8; 16];
    bytes[..6].copy_from_slice(&ms.to_be_bytes()[2..]);
    bytes[6] = 0x70;
    bytes[7] = ((seq >> 8) & 0xff) as u8;
    bytes[8] = 0x80;
    bytes[9..16].copy_from_slice(&seq.to_be_bytes()[1..]);
    EventId::from_u128(u128::from_be_bytes(bytes))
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

fn reply(thread_uid: EventId, body: &str) -> BoardOp {
    BoardOp::MessageAdd {
        thread_uid,
        body: body.to_owned(),
        reply_to: None,
        await_delta: MessageAwaitDelta::default(),
    }
}

#[test]
fn a_partial_last_line_is_never_a_shared_segment_prefix() {
    let segment = |bytes: &[u8]| SegmentData {
        file: "000001.jsonl".to_owned(),
        bytes: bytes.to_vec(),
    };
    let complete = segment(b"{}\n{\"id\":42}\n");
    let partial = segment(b"{}\n{\"id\":");
    for (local, remote) in [(&complete, &partial), (&partial, &complete)] {
        let diff = diff_replica_segments(std::slice::from_ref(local), std::slice::from_ref(remote));
        assert_eq!(diff.relation, ReplicaSegmentRelation::Diverged);
        assert_eq!(diff.truncate_old[0].keep_len, 3);
        assert_eq!(diff.lines.len(), 2);
        assert_eq!(diff.lines[0].origin, CandidateOrigin::PublishedPrefix);
        assert_eq!(diff.lines[1].origin, CandidateOrigin::UnpublishedSuffix);
        assert_eq!(diff.lines[1].raw, local.bytes[3..].trim_ascii_end());
    }

    let diff = diff_replica_segments(&[segment(b"{\"id\":42}\n")], &[segment(b"{\"id\":")]);
    assert!(diff.truncate_old.is_empty());
    assert_eq!(diff.remove_old, ["000001.jsonl"]);
    assert_eq!(diff.lines[0].raw, b"{\"id\":42}");
    let equal = [partial];
    assert_eq!(
        diff_replica_segments(&equal, &equal).relation,
        ReplicaSegmentRelation::MatchesOrBehindRemote
    );
}

#[test]
fn rotated_segments_preserve_local_order_and_skip_false_quarantine() {
    let old_r = ReplicaId::parse("11111111").unwrap();
    let new_r = ReplicaId::parse("22222222").unwrap();
    let missing_f = minted_id(1_700_002_000_000, 1);
    let a = minted_id(1_700_002_000_001, 2);
    let b = minted_id(1_700_002_000_002, 3);
    let c = minted_id(1_700_002_000_003, 4);
    let d = minted_id(1_700_002_000_004, 5);
    let la = enc(a, old_r, vec![], thread_open("rot", "a"));
    let lb = enc(b, old_r, vec![a, missing_f], reply(a, "b"));
    let lc = enc(c, old_r, vec![b], reply(a, "c"));
    let ld = enc(d, old_r, vec![c], reply(a, "d"));

    let mut lab = la.clone();
    lab.extend_from_slice(&lb);
    let mut lbc = lb.clone();
    lbc.extend_from_slice(&lc);
    let rot_local = vec![
        SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: lab,
        },
        SegmentData {
            file: "000002.jsonl".to_owned(),
            bytes: lc,
        },
        SegmentData {
            file: "000003.jsonl".to_owned(),
            bytes: ld.clone(),
        },
    ];
    let rot_remote = vec![
        SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: la,
        },
        SegmentData {
            file: "000002.jsonl".to_owned(),
            bytes: lbc,
        },
        SegmentData {
            file: "000003.jsonl".to_owned(),
            bytes: ld,
        },
    ];
    let mut rot_j = BoardJournal::new();
    for seg in &rot_remote {
        rot_j.add_segment(&seg.bytes, old_r, &seg.file);
    }
    let rot_surv = rot_j.replay();
    let rot_diff = diff_replica_segments(&rot_local, &rot_remote);
    let mut seq = 100u64;
    let rot_plan = plan_board_rekey(&rot_surv, old_r, new_r, &rot_diff, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    let reemitted_old: Vec<EventId> = rot_plan.reemitted.iter().map(|r| r.old_id).collect();
    assert_eq!(reemitted_old, vec![b, c, d]);
    assert!(rot_plan.quarantined.is_empty());

    // Also verify byte-identical rotated events already placed in surviving are NOT quarantined.
    let e = minted_id(1_700_002_000_010, 10);
    let le = enc(e, old_r, vec![a], reply(a, "placed rotated"));
    let mut local_ae = enc(a, old_r, vec![], thread_open("rot", "a"));
    local_ae.extend_from_slice(&le);
    let remote_split = vec![
        SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: enc(a, old_r, vec![], thread_open("rot", "a")),
        },
        SegmentData {
            file: "000002.jsonl".to_owned(),
            bytes: le,
        },
    ];
    let mut split_j = BoardJournal::new();
    for seg in &remote_split {
        split_j.add_segment(&seg.bytes, old_r, &seg.file);
    }
    let split_diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: local_ae,
        }],
        &remote_split,
    );
    let split_plan = plan_board_rekey(&split_j.replay(), old_r, new_r, &split_diff, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert!(split_plan.reemitted.is_empty());
    assert!(split_plan.quarantined.is_empty());
}

#[test]
fn long_consecutive_quarantine_run_stays_linear_and_recovers_trailing_event() {
    let old_r = ReplicaId::parse("11111111").unwrap();
    let new_r = ReplicaId::parse("22222222").unwrap();
    let root = minted_id(1_700_003_000_000, 1);
    let vanished_t = minted_id(1_700_003_000_001, 2);
    let mut surv_j = BoardJournal::new();
    surv_j.add_segment(
        &enc(root, old_r, vec![], thread_open("alpha", "root")),
        old_r,
        "000001.jsonl",
    );
    let surv = surv_j.replay();

    let mut long_bytes = Vec::new();
    let mut prev = root;
    for i in 0..2_000u64 {
        let id = minted_id(1_700_003_000_010 + i, i + 10);
        long_bytes.extend_from_slice(&enc(id, old_r, vec![prev], reply(vanished_t, "q")));
        prev = id;
    }
    let tail_ok = minted_id(1_700_003_010_000, 9999);
    long_bytes.extend_from_slice(&enc(tail_ok, old_r, vec![prev], reply(root, "ok")));
    let long_diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: long_bytes,
        }],
        &[],
    );
    let mut seq = 10_000u64;
    let long_plan = plan_board_rekey(&surv, old_r, new_r, &long_diff, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert_eq!(long_plan.quarantined.len(), 2_000);
    assert_eq!(long_plan.reemitted.len(), 1);
    assert_eq!(long_plan.reemitted[0].old_id, tail_ok);
}

#[test]
fn recovered_dependencies_keep_only_concurrent_surviving_tips() {
    let source = ReplicaId::parse("11111111").unwrap();
    let other = ReplicaId::parse("22222222").unwrap();
    let old = ReplicaId::parse("33333333").unwrap();
    let new = ReplicaId::parse("44444444").unwrap();
    let [base, left, right, local] = [1, 2, 3, 4].map(|n| minted_id(100, n));
    let mut journal = BoardJournal::new();
    for (id, replica, deps) in [
        (base, source, vec![]),
        (left, source, vec![base]),
        (right, other, vec![base]),
    ] {
        journal.add_segment(
            &enc(id, replica, deps, BoardOp::Checkpoint),
            replica,
            "survivor",
        );
    }
    let segment = SegmentData {
        file: "000001.jsonl".to_owned(),
        bytes: enc(
            local,
            old,
            vec![base, left, right],
            thread_open("dev", "recovered"),
        ),
    };
    let diff = diff_replica_segments(&[segment], &[]);
    let plan = plan_board_rekey(&journal.replay(), old, new, &diff, |ms| minted_id(ms, 5));
    let expected = enc(
        minted_id(100, 5),
        new,
        vec![left, right],
        thread_open("dev", "recovered"),
    );
    assert_eq!(plan.reemitted_lines, [expected]);
}

fn rekey_divergent_lines(local: Vec<u8>, remote: Vec<u8>) -> BoardRekeyPlan {
    let old = ReplicaId::from_u32(1);
    let new = ReplicaId::from_u32(2);
    let mut journal = BoardJournal::new();
    journal.add_segment(&remote, old, "000002.jsonl");
    let diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: local,
        }],
        &[SegmentData {
            file: "000002.jsonl".to_owned(),
            bytes: remote,
        }],
    );
    let mut seq = 100;
    plan_board_rekey(&journal.replay(), old, new, &diff, |ms| {
        seq += 1;
        minted_id(ms, seq)
    })
}

#[test]
fn conflicting_thread_open_cannot_receive_local_replies() {
    let old = ReplicaId::from_u32(1);
    let [root, child] = [1, 2].map(|n| minted_id(100, n));
    let remote = enc(root, old, vec![], thread_open("dev", "remote"));
    let local = enc(root, old, vec![], thread_open("dev", "local"));
    let response = enc(child, old, vec![root], reply(root, "local reply"));
    for prefix in [Vec::new(), remote.clone()] {
        let plan = rekey_divergent_lines(
            [prefix, local.clone(), response.clone()].concat(),
            remote.clone(),
        );
        assert!(plan.reemitted_lines.is_empty());
        assert_eq!(plan.quarantined.len(), 2);
        assert_eq!(plan.quarantined[0].raw, local[..local.len() - 1]);
        assert_eq!(plan.quarantined[1].event_id, Some(child));
    }
}

#[test]
fn conflicting_message_and_its_descendants_cannot_bridge_recovered_events() {
    use crate::board::RetractState;

    let old = ReplicaId::from_u32(1);
    let [root, msg, bridge, child, retract, quoted, clean] =
        [1, 2, 3, 4, 5, 6, 7].map(|n| minted_id(100, n));
    let shared = enc(root, old, vec![], thread_open("dev", "same"));
    let checkpoint = enc(bridge, old, vec![msg], BoardOp::Checkpoint);
    let remote = [
        shared.clone(),
        enc(msg, old, vec![root], reply(root, "remote")),
        checkpoint.clone(),
    ]
    .concat();
    let local = [
        shared,
        enc(msg, old, vec![root], reply(root, "local")),
        checkpoint,
        enc(child, old, vec![msg], reply(root, "only via conflict")),
        enc(
            retract,
            old,
            vec![bridge],
            BoardOp::MessageRetract {
                message_uid: msg,
                state: RetractState::Retracted,
                reason: None,
            },
        ),
        enc(
            quoted,
            old,
            vec![root, bridge],
            BoardOp::MessageAdd {
                thread_uid: root,
                body: "quoting local".to_owned(),
                reply_to: Some(msg),
                await_delta: MessageAwaitDelta::default(),
            },
        ),
        enc(clean, old, vec![root, bridge], reply(root, "safe")),
    ]
    .concat();
    let plan = rekey_divergent_lines(local, remote);
    assert_eq!(
        plan.quarantined
            .iter()
            .filter_map(|q| q.event_id)
            .collect::<Vec<_>>(),
        [msg, child, retract, quoted]
    );
    assert_eq!(plan.reemitted.len(), 1);
    assert_eq!(plan.reemitted[0].old_id, clean);
    assert_eq!(
        plan.reemitted_lines,
        [enc(
            plan.reemitted[0].new_id,
            plan.new_replica,
            vec![root],
            reply(root, "safe")
        )]
    );
}

#[test]
fn conflicting_remote_message_is_not_a_bridge_even_when_one_variant_matches() {
    let old = ReplicaId::from_u32(1);
    let [root, msg, child] = [1, 2, 3].map(|n| minted_id(100, n));
    let shared = [
        enc(root, old, vec![], thread_open("dev", "same")),
        enc(msg, old, vec![root], reply(root, "first")),
    ]
    .concat();
    let local = [
        shared.clone(),
        enc(child, old, vec![msg], reply(root, "local")),
    ]
    .concat();
    let remote = [shared, enc(msg, old, vec![root], reply(root, "second"))].concat();
    let plan = rekey_divergent_lines(local, remote);
    assert!(plan.reemitted_lines.is_empty());
    assert_eq!(plan.quarantined.len(), 1);
    assert_eq!(plan.quarantined[0].event_id, Some(child));
}

fn malformed_event(bytes: Vec<u8>) -> Vec<u8> {
    String::from_utf8(bytes)
        .unwrap()
        .replace(r#""deps":[]"#, r#""deps":false"#)
        .into_bytes()
}

#[test]
fn malformed_local_records_cannot_supply_or_obscure_a_surviving_identity() {
    let old = ReplicaId::from_u32(1);
    let [root, child] = [1, 2].map(|n| minted_id(100, n));
    let remote = enc(root, old, vec![], thread_open("dev", "remote"));
    let local = String::from_utf8(enc(root, old, vec![], thread_open("dev", "local"))).unwrap();
    let response = enc(child, old, vec![root], reply(root, "reply"));
    for (malformed, diagnostic_id) in [
        (malformed_event(local.clone().into_bytes()), Some(root)),
        (local.replace(r#""v":2"#, r#""v":null"#).into_bytes(), None),
        (local.replace(r#""v":2,"#, "").into_bytes(), None),
        (
            enc(
                root,
                ReplicaId::from_u32(3),
                vec![],
                thread_open("dev", "misplaced"),
            ),
            Some(root),
        ),
    ] {
        let mut journal = BoardJournal::new();
        journal.add_segment(&malformed, old, "local");
        assert_eq!(journal.replay().diagnostics()[0].event, diagnostic_id);

        let mixed = rekey_divergent_lines(
            [malformed.clone(), remote.clone(), response.clone()].concat(),
            remote.clone(),
        );
        assert_eq!(mixed.quarantined.len(), 1);
        assert_eq!(mixed.quarantined[0].event_id, diagnostic_id);
        assert_eq!(mixed.reemitted.len(), 1);
        assert_eq!(mixed.reemitted[0].old_id, child);

        let invalid = rekey_divergent_lines([malformed, response.clone()].concat(), remote.clone());
        assert!(invalid.reemitted_lines.is_empty());
        assert_eq!(invalid.quarantined.len(), 2);
        assert_eq!(invalid.quarantined[0].event_id, diagnostic_id);
        assert_eq!(invalid.quarantined[1].event_id, Some(child));
    }
}

#[test]
fn malformed_local_id_cannot_bridge_via_a_conflict_across_remote_replicas() {
    let old = ReplicaId::from_u32(1);
    let new = ReplicaId::from_u32(2);
    let other = ReplicaId::from_u32(3);
    let [root, msg, child] = [1, 2, 3].map(|n| minted_id(100, n));
    let remote = SegmentData {
        file: "000001.jsonl".to_owned(),
        bytes: [
            enc(root, old, vec![], thread_open("dev", "shared")),
            enc(msg, old, vec![root], reply(root, "first")),
        ]
        .concat(),
    };
    let mut journal = BoardJournal::new();
    journal.add_segment(&remote.bytes, old, &remote.file);
    journal.add_segment(
        &enc(msg, other, vec![root], reply(root, "second")),
        other,
        "foreign",
    );
    let surviving = journal.replay();
    assert!(surviving.ancestry().reaches(msg, root));
    let local = SegmentData {
        file: remote.file.clone(),
        bytes: [
            malformed_event(enc(msg, old, vec![], thread_open("dev", "local"))),
            enc(child, old, vec![msg], reply(root, "local reply")),
        ]
        .concat(),
    };
    let diff = diff_replica_segments(&[local], &[remote]);
    let plan = plan_board_rekey(&surviving, old, new, &diff, |ms| minted_id(ms, 4));
    assert!(plan.reemitted_lines.is_empty());
    assert_eq!(plan.quarantined.len(), 2);
    assert_eq!(plan.quarantined[1].event_id, Some(child));
}

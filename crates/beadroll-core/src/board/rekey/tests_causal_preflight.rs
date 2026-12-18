use super::super::event::{
    ActorMeta, BoardEvent, BoardOp, DEFAULT_THREAD_KIND, EncodeError, MessageAwaitDelta,
    encode_board_event,
};
use super::super::journal::BoardJournal;
use super::super::parse::{ParsedLine, ParsedPayload, parse_board_line};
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
fn preflight_avoids_probe_id_collision() {
    let foreign_f = rep(0xaaaa_0001);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);
    let mut seq = 30_000u64;

    let target_id = EventId::from_u128(0x0195_0000_0000_7000_8000_0000_0000_0001);
    let reply_id = minted_id(1_700_040_000_001, 1);
    let t_bytes = enc(target_id, foreign_f, vec![], thread_open("a", "probe id"));
    let r_bytes = enc(reply_id, old_r, vec![target_id], reply_op(target_id, "ok"));

    let mut j = BoardJournal::new();
    j.add_segment(&t_bytes, foreign_f, "f");
    let surv = j.replay();
    let mut hist = BoardHistoricalGraph::new();
    hist.record_local_segment(foreign_f, &t_bytes);
    let diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: r_bytes,
        }],
        &[],
    );
    let plan = plan_board_rekey(&surv, old_r, new_r, &diff, &mut hist, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert_eq!(plan.reemitted.len(), 1);
    assert_eq!(plan.reemitted[0].old_id, reply_id);
    assert!(plan.quarantined.is_empty());
}

#[test]
fn preflight_enforces_zero_dep_size_boundary_for_standalone_and_competing_chains() {
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);
    let mut seq = 35_000u64;

    let zero_dep_body = "\u{0001}".repeat(43_648);
    let zero_dep_json_body = "\\u0001".repeat(43_648);
    let g1 = minted_id(1_700_050_000_001, 1);
    let g2 = minted_id(1_700_050_000_002, 2);
    let z1 = minted_id(1_700_050_000_003, 3);
    let z2 = minted_id(1_700_050_000_004, 4);

    assert!(
        encode_board_event(&BoardEvent {
            id: z1,
            replica: new_r,
            deps: vec![],
            actor: ActorMeta::named("alice"),
            op: thread_open("a", &zero_dep_body),
        })
        .is_ok()
    );
    assert!(matches!(
        encode_board_event(&BoardEvent {
            id: z2,
            replica: new_r,
            deps: vec![z1],
            actor: ActorMeta::named("alice"),
            op: thread_open("a", &zero_dep_body),
        }),
        Err(EncodeError::LineTooLarge { .. })
    ));

    let z1_line = format!(
        "{{\"v\":2,\"id\":\"{z1}\",\"replica\":\"{old_r}\",\"deps\":[],\"actor\":{{\"name\":\"alice\"}},\"op\":\"thread_open\",\"target\":\"{z1}\",\"data\":{{\"channel\":\"a\",\"body\":\"{zero_dep_json_body}\"}}}}\n"
    );
    let z2_line = format!(
        "{{\"v\":2,\"id\":\"{z2}\",\"replica\":\"{old_r}\",\"deps\":[\"{z1}\"],\"actor\":{{\"name\":\"alice\"}},\"op\":\"thread_open\",\"target\":\"{z2}\",\"data\":{{\"channel\":\"a\",\"body\":\"{zero_dep_json_body}\"}}}}\n"
    );
    let empty_surv = BoardJournal::new().replay();

    let mut h_lone = BoardHistoricalGraph::new();
    let d_lone = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: z1_line.as_bytes().to_vec(),
        }],
        &[],
    );
    let p_lone = plan_board_rekey(&empty_surv, old_r, new_r, &d_lone, &mut h_lone, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert_eq!(
        p_lone
            .reemitted
            .iter()
            .map(|r| r.old_id)
            .collect::<Vec<_>>(),
        vec![z1]
    );
    assert!(p_lone.quarantined.is_empty());

    let mut mix2 = z1_line.as_bytes().to_vec();
    mix2.extend_from_slice(z2_line.as_bytes());
    mix2.extend_from_slice(&enc(g1, old_r, vec![], thread_open("ok", "g1")));
    mix2.extend_from_slice(&enc(g2, old_r, vec![g1], thread_open("ok", "g2")));
    let mut h_mix2 = BoardHistoricalGraph::new();
    let d_mix2 = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: mix2,
        }],
        &[],
    );
    let p_mix2 = plan_board_rekey(&empty_surv, old_r, new_r, &d_mix2, &mut h_mix2, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert_eq!(
        p_mix2
            .reemitted
            .iter()
            .map(|r| r.old_id)
            .collect::<Vec<_>>(),
        vec![g1, g2]
    );
}

#[test]
fn preflight_quarantines_zero_dep_second_hop_and_verified_ancestor() {
    let foreign_f = rep(0xaaaa_0001);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);
    let mut seq = 45_000u64;
    let zero_dep_json_body = "\\u0001".repeat(43_648);
    let g1 = minted_id(1_700_050_000_001, 1);
    let z1 = minted_id(1_700_050_000_003, 3);
    let z2 = minted_id(1_700_050_000_004, 4);
    let z1_line = format!(
        "{{\"v\":2,\"id\":\"{z1}\",\"replica\":\"{old_r}\",\"deps\":[],\"actor\":{{\"name\":\"alice\"}},\"op\":\"thread_open\",\"target\":\"{z1}\",\"data\":{{\"channel\":\"a\",\"body\":\"{zero_dep_json_body}\"}}}}\n"
    );
    let z2_line = format!(
        "{{\"v\":2,\"id\":\"{z2}\",\"replica\":\"{old_r}\",\"deps\":[\"{z1}\"],\"actor\":{{\"name\":\"alice\"}},\"op\":\"thread_open\",\"target\":\"{z2}\",\"data\":{{\"channel\":\"a\",\"body\":\"{zero_dep_json_body}\"}}}}\n"
    );
    let empty_surv = BoardJournal::new().replay();

    // 1. Chained [z1 -> z2] ties [g1] at length 1, emits z1, and quarantines z2.
    let mut mix1 = z1_line.as_bytes().to_vec();
    mix1.extend_from_slice(z2_line.as_bytes());
    mix1.extend_from_slice(&enc(g1, old_r, vec![], thread_open("ok", "g1")));
    let mut h_mix1 = BoardHistoricalGraph::new();
    let d_mix1 = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: mix1,
        }],
        &[],
    );
    let p_mix1 = plan_board_rekey(&empty_surv, old_r, new_r, &d_mix1, &mut h_mix1, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert_eq!(
        p_mix1
            .reemitted
            .iter()
            .map(|r| r.old_id)
            .collect::<Vec<_>>(),
        vec![z1]
    );
    assert!(
        p_mix1
            .quarantined
            .iter()
            .any(|q| q.event_id == Some(z2) && q.reason.contains("required causal dependency"))
    );

    // 2. ZeroDepsOnly event reaching a verified surviving ancestor via connector is unviable.
    let sv_root = minted_id(1_700_051_000_001, 1);
    let sv_bytes = enc(sv_root, foreign_f, vec![], thread_open("f", "surv"));
    let mut sv_j = BoardJournal::new();
    sv_j.add_segment(&sv_bytes, foreign_f, "f");
    let sv_proj = sv_j.replay();

    let conn = minted_id(1_700_051_000_002, 2);
    let z_sv = minted_id(1_700_051_000_009, 9);
    let z_sv_line = format!(
        "{{\"v\":2,\"id\":\"{z_sv}\",\"replica\":\"{old_r}\",\"deps\":[\"{conn}\"],\"actor\":{{\"name\":\"alice\"}},\"op\":\"thread_open\",\"target\":\"{z_sv}\",\"data\":{{\"channel\":\"a\",\"body\":\"{zero_dep_json_body}\"}}}}\n"
    );
    let mut sv_mix = enc(conn, old_r, vec![sv_root], BoardOp::Checkpoint);
    sv_mix.extend_from_slice(z_sv_line.as_bytes());
    sv_mix.extend_from_slice(&enc(g1, old_r, vec![], thread_open("ok", "g1")));

    let mut h_sv = BoardHistoricalGraph::new();
    h_sv.record_local_segment(foreign_f, &sv_bytes);
    let d_sv = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: sv_mix,
        }],
        &[],
    );
    let p_sv = plan_board_rekey(&sv_proj, old_r, new_r, &d_sv, &mut h_sv, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert_eq!(
        p_sv.reemitted.iter().map(|r| r.old_id).collect::<Vec<_>>(),
        vec![g1]
    );
}

#[test]
fn preflight_rejects_zero_dep_non_thread_open_message_add() {
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);
    let mut seq = 48_000u64;
    let empty_surv = BoardJournal::new().replay();

    let root_c = minted_id(1_700_050_500_001, 1);
    let raw_msg = "\u{0001}".repeat(43_653);
    let msg_z = minted_id(1_700_050_500_009, 9);
    let msg_z_bytes = encode_board_event(&BoardEvent {
        id: msg_z,
        replica: old_r,
        deps: vec![],
        actor: ActorMeta::named("alice"),
        op: reply_op(root_c, &raw_msg),
    })
    .unwrap();
    assert!(matches!(
        encode_board_event(&BoardEvent {
            id: msg_z,
            replica: new_r,
            deps: vec![root_c],
            actor: ActorMeta::named("alice"),
            op: reply_op(root_c, &raw_msg),
        }),
        Err(EncodeError::LineTooLarge { .. })
    ));

    let mut msg_mix = enc(root_c, old_r, vec![], thread_open("ok", "root"));
    msg_mix.extend_from_slice(&msg_z_bytes);
    let mut h_msg = BoardHistoricalGraph::new();
    let d_msg = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: msg_mix,
        }],
        &[],
    );
    let p_msg = plan_board_rekey(&empty_surv, old_r, new_r, &d_msg, &mut h_msg, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert_eq!(
        p_msg.reemitted.iter().map(|r| r.old_id).collect::<Vec<_>>(),
        vec![root_c]
    );
    assert_eq!(p_msg.quarantined.len(), 1);
    assert_eq!(p_msg.quarantined[0].event_id, Some(msg_z));
}

#[test]
fn rekey_compaction_checkpoint_uses_bounded_actor_metadata() {
    let foreign_f = rep(0xaaaa_0001);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);

    let b1 = minted_id(1_700_060_000_001, 1);
    let b2 = minted_id(1_700_060_000_002, 2);
    let b3 = minted_id(1_700_060_000_003, 3);
    let b4 = minted_id(1_700_060_000_004, 4);
    let mut f_bytes = enc(b1, foreign_f, vec![], thread_open("a", "b1"));
    f_bytes.extend_from_slice(&enc(b2, foreign_f, vec![], thread_open("a", "b2")));
    f_bytes.extend_from_slice(&enc(b3, foreign_f, vec![], thread_open("a", "b3")));
    f_bytes.extend_from_slice(&enc(b4, foreign_f, vec![], thread_open("a", "b4")));
    let mut surv_j = BoardJournal::new();
    surv_j.add_segment(&f_bytes, foreign_f, "f");
    let surviving = surv_j.replay();

    let cp_gone = minted_id(1_700_060_000_005, 5);
    let cand_id = minted_id(1_700_060_000_006, 6);
    let big_actor = ActorMeta {
        name: "alice".to_owned(),
        agent: None,
        thread: None,
        project: Some("p".repeat(261_840)),
    };
    assert!(matches!(
        encode_board_event(&BoardEvent {
            id: minted_id(1_700_060_000_007, 7),
            replica: new_r,
            deps: vec![b1, b2, b3, b4],
            actor: big_actor.clone(),
            op: BoardOp::Checkpoint,
        }),
        Err(EncodeError::LineTooLarge { .. })
    ));

    let cand_bytes = encode_board_event(&BoardEvent {
        id: cand_id,
        replica: old_r,
        deps: vec![cp_gone],
        actor: big_actor.clone(),
        op: thread_open("a", "x"),
    })
    .unwrap();
    let mut own_bytes = enc(cp_gone, old_r, vec![b1, b2, b3, b4], BoardOp::Checkpoint);
    own_bytes.extend_from_slice(&cand_bytes);

    let mut history = BoardHistoricalGraph::new();
    history.record_local_segment(foreign_f, &f_bytes);
    let diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: own_bytes,
        }],
        &[],
    );
    let mut seq = 50_000u64;
    let plan = plan_board_rekey(&surviving, old_r, new_r, &diff, &mut history, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert_eq!(plan.reemitted.len(), 1);
    assert_eq!(plan.reemitted[0].old_id, cand_id);
    assert_eq!(plan.checkpoints.len(), 1);
    assert!(plan.quarantined.is_empty());

    assert_eq!(plan.reemitted_lines.len(), 2);
    let ParsedLine::Home(cp_rec) = parse_board_line(&plan.reemitted_lines[0], new_r) else {
        panic!("expected checkpoint home record");
    };
    let ParsedPayload::Op {
        actor: cp_actor,
        op: BoardOp::Checkpoint,
        ..
    } = cp_rec.payload
    else {
        panic!("expected checkpoint op");
    };
    assert_eq!(cp_actor, ActorMeta::named("alice"));

    let ParsedLine::Home(dom_rec) = parse_board_line(&plan.reemitted_lines[1], new_r) else {
        panic!("expected domain home record");
    };
    let ParsedPayload::Op {
        actor: dom_actor,
        op: BoardOp::ThreadOpen { .. },
        ..
    } = dom_rec.payload
    else {
        panic!("expected thread_open op");
    };
    assert_eq!(dom_actor, big_actor);
}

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

fn retract_op(message_uid: EventId) -> BoardOp {
    BoardOp::MessageRetract {
        message_uid,
        state: RetractState::Retracted,
        reason: Some("inert".to_owned()),
    }
}

#[test]
fn viability_stays_exact_beyond_256_distinct_surviving_targets() {
    let foreign_f = rep(0xaaaa_0001);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);

    // 257 verified surviving threads T_0..T_256.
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

    // Branch A (smaller IDs): 256 valid chained replies each reaching and targeting T_i.
    let mut own_bytes = Vec::new();
    let mut prev_a: Option<EventId> = None;
    let mut branch_a = Vec::with_capacity(256);
    for (idx, &tid) in threads.iter().take(256).enumerate() {
        let cid = minted_id(1_700_001_000_000 + idx as u64, idx as u64 + 1);
        let mut deps = vec![tid];
        if let Some(p) = prev_a {
            deps.push(p);
        }
        own_bytes.extend_from_slice(&enc(cid, old_r, deps, reply_op(tid, "valid")));
        branch_a.push(cid);
        prev_a = Some(cid);
    }

    // Branch B (larger IDs): 260 invalid chained replies targeting T_256 without reaching it.
    let mut prev_b: Option<EventId> = None;
    for idx in 0..260u64 {
        let bid = minted_id(1_700_002_000_000 + idx, idx + 1);
        let deps = prev_b.into_iter().collect();
        own_bytes.extend_from_slice(&enc(bid, old_r, deps, reply_op(threads[256], "flawed")));
        prev_b = Some(bid);
    }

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
    assert_eq!(plan.quarantined.len(), 260);
}

#[test]
fn archived_stand_in_cycle_post_merge_own_cycle_and_fork_unblock_all_quarantine() {
    let foreign_f = rep(0xaaaa_0001);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);
    let mut seq = 20_000u64;

    // 1. Pre-commit crash moved cyclic stand-in S([T,D]) + D([S]) into fork_home while local_home
    //    has replacement D([]): retract R([S]) must stay quarantined.
    let t = minted_id(1_700_010_000_001, 1);
    let s = minted_id(1_700_010_000_002, 2);
    let d = minted_id(1_700_010_000_003, 3);
    let r = minted_id(1_700_010_000_004, 4);
    let mut local_f = enc(t, foreign_f, vec![], thread_open("a", "t"));
    local_f.extend_from_slice(&enc(d, foreign_f, vec![], thread_open("a", "d new")));
    let mut fork_f = enc(s, foreign_f, vec![t, d], thread_open("a", "s1"));
    fork_f.extend_from_slice(&enc(s, foreign_f, vec![t, d], thread_open("a", "s2")));
    fork_f.extend_from_slice(&enc(d, foreign_f, vec![s], thread_open("a", "d old")));
    let r_bytes = enc(r, old_r, vec![s], retract_op(t));

    let mut j1 = BoardJournal::new();
    j1.add_segment(&local_f, foreign_f, "f");
    let surv1 = j1.replay();
    let mut h1 = BoardHistoricalGraph::new();
    h1.record_local_segment(foreign_f, &local_f);
    h1.record_fork_segment(foreign_f, &fork_f);
    let diff1 = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: r_bytes,
        }],
        &[],
    );
    let p1 = plan_board_rekey(&surv1, old_r, new_r, &diff1, &mut h1, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert!(p1.reemitted.is_empty());
    assert_eq!(p1.quarantined.len(), 1);

    // 2. Published own retract R([T, D]) with freshly fetched foreign D([R]) forming a cycle.
    let t2 = minted_id(1_700_020_000_001, 1);
    let r2 = minted_id(1_700_020_000_002, 2);
    let d2 = minted_id(1_700_020_000_003, 3);
    let t2_bytes = enc(t2, foreign_f, vec![], thread_open("a", "t2"));
    let r2_bytes = enc(r2, old_r, vec![t2, d2], retract_op(t2));
    let d2_bytes = enc(d2, foreign_f, vec![r2], thread_open("a", "d2"));

    let mut j2 = BoardJournal::new();
    j2.add_segment(&t2_bytes, foreign_f, "f1");
    j2.add_segment(&d2_bytes, foreign_f, "f2");
    j2.add_segment(&r2_bytes, old_r, "o1");
    let surv2 = j2.replay();
    assert!(!surv2.ancestry().contains(r2));

    let mut h2 = BoardHistoricalGraph::new();
    h2.record_local_segment(foreign_f, &t2_bytes);
    h2.record_local_segment(old_r, &r2_bytes);
    h2.record_remote_segment(foreign_f, &d2_bytes);
    h2.record_remote_segment(old_r, &r2_bytes);
    let diff2 = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: r2_bytes.clone(),
        }],
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: r2_bytes,
        }],
    );
    let p2 = plan_board_rekey(&surv2, old_r, new_r, &diff2, &mut h2, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert!(p2.reemitted.is_empty());
    assert_eq!(p2.quarantined.len(), 1);

    // 3. Fork archive erasing C1's deps must not unblock a dependent cyclic stand-in S <-> D.
    let c1 = minted_id(1_700_030_000_001, 1);
    let c2 = minted_id(1_700_030_000_002, 2);
    let s3 = minted_id(1_700_030_000_003, 3);
    let d3 = minted_id(1_700_030_000_004, 4);
    let mut loc3 = enc(c1, foreign_f, vec![c2], thread_open("a", "c1"));
    loc3.extend_from_slice(&enc(c2, foreign_f, vec![c1], thread_open("a", "c2")));
    let mut fork3 = enc(c1, foreign_f, vec![], thread_open("a", "c1 fork"));
    fork3.extend_from_slice(&enc(s3, foreign_f, vec![c1, d3], thread_open("a", "s1")));
    fork3.extend_from_slice(&enc(s3, foreign_f, vec![c1, d3], thread_open("a", "s2")));
    let d3_bytes = enc(d3, old_r, vec![s3], thread_open("b", "d3"));

    let surv3 = BoardJournal::new().replay();
    let mut h3 = BoardHistoricalGraph::new();
    h3.record_local_segment(foreign_f, &loc3);
    h3.record_fork_segment(foreign_f, &fork3);
    let diff3 = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: d3_bytes,
        }],
        &[],
    );
    let p3 = plan_board_rekey(&surv3, old_r, new_r, &diff3, &mut h3, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert!(p3.reemitted.is_empty());
    assert_eq!(p3.quarantined.len(), 1);
    assert_eq!(p3.quarantined[0].event_id, Some(d3));
}

#[test]
fn preflight_avoids_probe_id_collision_and_handles_zero_dep_size_boundary() {
    let foreign_f = rep(0xaaaa_0001);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);
    let mut seq = 30_000u64;

    // 1. Target thread uses the exact former hardcoded probe UUIDv7: valid reply must recover.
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

    // 2. Two chained ZeroDepsOnly events (omitted `kind`, fits at 0 deps, >262,144 bytes with 1
    //    dep, larger IDs) must score at most 1 and lose to a 2-event valid branch with smaller IDs.
    let g1 = minted_id(1_700_050_000_001, 1);
    let g2 = minted_id(1_700_050_000_002, 2);
    let z1 = minted_id(1_700_050_000_003, 3);
    let z2 = minted_id(1_700_050_000_004, 4);
    let big_body = "x".repeat(261_895);
    let z1_line = format!(
        "{{\"v\":2,\"id\":\"{z1}\",\"replica\":\"{old_r}\",\"deps\":[],\"actor\":{{\"name\":\"alice\"}},\"op\":\"thread_open\",\"target\":\"{z1}\",\"data\":{{\"channel\":\"a\",\"body\":\"{big_body}\"}}}}\n"
    );
    let z2_line = format!(
        "{{\"v\":2,\"id\":\"{z2}\",\"replica\":\"{old_r}\",\"deps\":[\"{z1}\"],\"actor\":{{\"name\":\"alice\"}},\"op\":\"thread_open\",\"target\":\"{z2}\",\"data\":{{\"channel\":\"a\",\"body\":\"{big_body}\"}}}}\n"
    );
    let mut mix = z1_line.into_bytes();
    mix.extend_from_slice(z2_line.as_bytes());
    mix.extend_from_slice(&enc(g1, old_r, vec![], thread_open("ok", "g1")));
    mix.extend_from_slice(&enc(g2, old_r, vec![g1], thread_open("ok", "g2")));

    let empty_surv = BoardJournal::new().replay();
    let mut h_mix = BoardHistoricalGraph::new();
    let d_mix = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: mix,
        }],
        &[],
    );
    let p_mix = plan_board_rekey(&empty_surv, old_r, new_r, &d_mix, &mut h_mix, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    let rec: Vec<EventId> = p_mix.reemitted.iter().map(|r| r.old_id).collect();
    assert_eq!(rec, vec![g1, g2]);
}

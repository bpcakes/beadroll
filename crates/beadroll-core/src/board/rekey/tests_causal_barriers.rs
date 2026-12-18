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
fn archived_unique_cycles_stay_blocked_across_pre_commit_retry() {
    let foreign_f = rep(0xaaaa_0001);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);
    let mut seq = 20_000u64;

    // 1. Archived single-variant cycle U[T, V] <-> V[U] with remote replacement V[] and own
    //    retract R[U]: retry must still block U and quarantine R.
    let t1 = minted_id(1_700_010_000_001, 1);
    let u1 = minted_id(1_700_010_000_002, 2);
    let v1 = minted_id(1_700_010_000_003, 3);
    let r1 = minted_id(1_700_010_000_004, 4);
    let mut loc1 = enc(t1, foreign_f, vec![], thread_open("a", "t1"));
    loc1.extend_from_slice(&enc(v1, foreign_f, vec![], thread_open("a", "v1 new")));
    let mut fork1 = enc(u1, foreign_f, vec![t1, v1], thread_open("a", "u1"));
    fork1.extend_from_slice(&enc(v1, foreign_f, vec![u1], thread_open("a", "v1 old")));
    let r1_bytes = enc(r1, old_r, vec![u1], retract_op(t1));

    let mut j1 = BoardJournal::new();
    j1.add_segment(&loc1, foreign_f, "f");
    let surv1 = j1.replay();
    let mut h1 = BoardHistoricalGraph::new();
    h1.record_local_segment(foreign_f, &loc1);
    h1.record_fork_segment(foreign_f, &fork1);
    let d1 = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: r1_bytes,
        }],
        &[],
    );
    let p1 = plan_board_rekey(&surv1, old_r, new_r, &d1, &mut h1, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert!(p1.reemitted.is_empty());
    assert_eq!(p1.quarantined.len(), 1);

    // 2. Archived direct pure-Unique cycle D[R] <-> R[T, D] with remote replacement D'[].
    let t2 = minted_id(1_700_011_000_001, 1);
    let d2 = minted_id(1_700_011_000_002, 2);
    let r2 = minted_id(1_700_011_000_003, 3);
    let mut loc2 = enc(t2, foreign_f, vec![], thread_open("a", "t2"));
    loc2.extend_from_slice(&enc(d2, foreign_f, vec![], thread_open("a", "d2 new")));
    let fork2 = enc(d2, foreign_f, vec![r2], thread_open("a", "d2 old"));
    let r2_bytes = enc(r2, old_r, vec![t2, d2], retract_op(t2));

    let mut j2 = BoardJournal::new();
    j2.add_segment(&loc2, foreign_f, "f");
    let surv2 = j2.replay();
    let mut h2 = BoardHistoricalGraph::new();
    h2.record_local_segment(foreign_f, &loc2);
    h2.record_fork_segment(foreign_f, &fork2);
    let d2_diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: r2_bytes,
        }],
        &[],
    );
    let p2 = plan_board_rekey(&surv2, old_r, new_r, &d2_diff, &mut h2, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert!(p2.reemitted.is_empty());
    assert_eq!(p2.quarantined.len(), 1);
}

#[test]
fn archived_stand_in_cycles_stay_blocked_when_unarchived_or_replaced() {
    let foreign_f = rep(0xaaaa_0001);
    let foreign_g = rep(0xaaaa_0002);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);
    let mut seq = 25_000u64;

    // 1. Archived dep-blocked stand-in cycle: C1 <-> C2 archived & replaced by C1[], while
    //    stand-in S([C1, D]) stayed unarchived on another foreign replica and own D([S]) exists.
    let c1 = minted_id(1_700_012_000_001, 1);
    let c2 = minted_id(1_700_012_000_002, 2);
    let s3 = minted_id(1_700_012_000_003, 3);
    let d3 = minted_id(1_700_012_000_004, 4);
    let loc3_f = enc(c1, foreign_f, vec![], thread_open("a", "c1 new"));
    let mut loc3_g = enc(s3, foreign_g, vec![c1, d3], thread_open("a", "s1"));
    loc3_g.extend_from_slice(&enc(s3, foreign_g, vec![c1, d3], thread_open("a", "s2")));
    let mut fork3 = enc(c1, foreign_f, vec![c2], thread_open("a", "c1 old"));
    fork3.extend_from_slice(&enc(c2, foreign_f, vec![c1], thread_open("a", "c2 old")));
    let d3_bytes = enc(d3, old_r, vec![s3], thread_open("b", "d3"));

    let mut j3 = BoardJournal::new();
    j3.add_segment(&loc3_f, foreign_f, "f");
    j3.add_segment(&loc3_g, foreign_g, "g");
    let surv3 = j3.replay();
    let mut h3 = BoardHistoricalGraph::new();
    h3.record_local_segment(foreign_f, &loc3_f);
    h3.record_local_segment(foreign_g, &loc3_g);
    h3.record_fork_segment(foreign_f, &fork3);
    let d3_diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: d3_bytes,
        }],
        &[],
    );
    let p3 = plan_board_rekey(&surv3, old_r, new_r, &d3_diff, &mut h3, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert!(p3.reemitted.is_empty());
    assert_eq!(p3.quarantined.len(), 1);
    assert_eq!(p3.quarantined[0].event_id, Some(d3));

    // 2. Archived breakable cyclic stand-in S([T, D]) <-> D([S]) where remote replaced BOTH D([])
    //    and S([T]) so S is placed in surviving (unverified): retract R([S]) stays quarantined.
    let t4 = minted_id(1_700_013_000_001, 1);
    let s4 = minted_id(1_700_013_000_002, 2);
    let d4 = minted_id(1_700_013_000_003, 3);
    let r4 = minted_id(1_700_013_000_004, 4);
    let mut loc4 = enc(t4, foreign_f, vec![], thread_open("a", "t4"));
    loc4.extend_from_slice(&enc(d4, foreign_f, vec![], thread_open("a", "d4 new")));
    loc4.extend_from_slice(&enc(s4, foreign_f, vec![t4], thread_open("a", "s4 new")));
    let mut fork4 = enc(s4, foreign_f, vec![t4, d4], thread_open("a", "s4 v1"));
    fork4.extend_from_slice(&enc(s4, foreign_f, vec![t4, d4], thread_open("a", "s4 v2")));
    fork4.extend_from_slice(&enc(d4, foreign_f, vec![s4], thread_open("a", "d4 old")));
    let r4_bytes = enc(r4, old_r, vec![s4], retract_op(t4));

    let mut j4 = BoardJournal::new();
    j4.add_segment(&loc4, foreign_f, "f");
    let surv4 = j4.replay();
    let mut h4 = BoardHistoricalGraph::new();
    h4.record_local_segment(foreign_f, &loc4);
    h4.record_fork_segment(foreign_f, &fork4);
    let d4_diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: r4_bytes,
        }],
        &[],
    );
    let p4 = plan_board_rekey(&surv4, old_r, new_r, &d4_diff, &mut h4, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert!(p4.reemitted.is_empty());
    assert_eq!(p4.quarantined.len(), 1);

    // 3. Inverse direction: local_home has unbreakable C1 <-> C2 while fork_home has C1([]) and
    //    stand-in S([C1, D]) x2 alongside own D([S]): fork archive must not unblock S <-> D.
    let lc1 = minted_id(1_700_014_000_001, 1);
    let lc2 = minted_id(1_700_014_000_002, 2);
    let ls5 = minted_id(1_700_014_000_003, 3);
    let ld5 = minted_id(1_700_014_000_004, 4);
    let mut loc5 = enc(lc1, foreign_f, vec![lc2], thread_open("a", "c1"));
    loc5.extend_from_slice(&enc(lc2, foreign_f, vec![lc1], thread_open("a", "c2")));
    let mut fork5 = enc(lc1, foreign_f, vec![], thread_open("a", "c1 fork"));
    fork5.extend_from_slice(&enc(ls5, foreign_f, vec![lc1, ld5], thread_open("a", "s1")));
    fork5.extend_from_slice(&enc(ls5, foreign_f, vec![lc1, ld5], thread_open("a", "s2")));
    let ld5_bytes = enc(ld5, old_r, vec![ls5], thread_open("b", "d5"));

    let surv5 = BoardJournal::new().replay();
    let mut h5 = BoardHistoricalGraph::new();
    h5.record_local_segment(foreign_f, &loc5);
    h5.record_fork_segment(foreign_f, &fork5);
    let d5_diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: ld5_bytes,
        }],
        &[],
    );
    let p5 = plan_board_rekey(&surv5, old_r, new_r, &d5_diff, &mut h5, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert!(p5.reemitted.is_empty());
    assert_eq!(p5.quarantined.len(), 1);
    assert_eq!(p5.quarantined[0].event_id, Some(ld5));
}

#[test]
fn post_merge_cycle_retains_canonical_edges_and_archived_stand_in_chains() {
    let foreign_f = rep(0xaaaa_0001);
    let foreign_g = rep(0xaaaa_0002);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);
    let mut seq = 40_000u64;

    // 1. Retained local canonical X[R] with archived fork variant X[], published own retract
    //    R[T, D], and freshly fetched remote D[X] form post-merge cycle R -> D -> X -> R.
    let t = minted_id(1_700_020_000_001, 1);
    let r = minted_id(1_700_020_000_002, 2);
    let x = minted_id(1_700_020_000_003, 3);
    let d = minted_id(1_700_020_000_004, 4);
    let mut loc_f = enc(t, foreign_f, vec![], thread_open("a", "t"));
    loc_f.extend_from_slice(&enc(x, foreign_f, vec![r], thread_open("a", "x local")));
    let fork_f = enc(x, foreign_f, vec![], thread_open("a", "x archived"));
    let d_bytes = enc(d, foreign_g, vec![x], thread_open("a", "d remote"));
    let r_bytes = enc(r, old_r, vec![t, d], retract_op(t));

    let mut j = BoardJournal::new();
    j.add_segment(&loc_f, foreign_f, "f");
    j.add_segment(&d_bytes, foreign_g, "g");
    j.add_segment(&r_bytes, old_r, "o");
    let surv = j.replay();
    assert!(!surv.ancestry().contains(r));

    for use_post_merge in [false, true] {
        let mut h = BoardHistoricalGraph::new();
        h.record_local_segment(foreign_f, &loc_f);
        h.record_local_segment(old_r, &r_bytes);
        h.record_fork_segment(foreign_f, &fork_f);
        h.record_remote_segment(foreign_g, &d_bytes);
        h.record_remote_segment(old_r, &r_bytes);
        if use_post_merge {
            h.record_post_merge_segment(foreign_f, &loc_f);
            h.record_post_merge_segment(foreign_g, &d_bytes);
            h.record_post_merge_segment(old_r, &r_bytes);
        }
        let diff = diff_replica_segments(
            &[SegmentData {
                file: "000001.jsonl".to_owned(),
                bytes: r_bytes.clone(),
            }],
            &[SegmentData {
                file: "000001.jsonl".to_owned(),
                bytes: r_bytes.clone(),
            }],
        );
        let plan = plan_board_rekey(&surv, old_r, new_r, &diff, &mut h, |ms| {
            seq += 1;
            minted_id(ms, seq)
        });
        assert!(plan.reemitted.is_empty());
        assert_eq!(plan.quarantined.len(), 1);
    }

    // 2. Archived stand-in X1[D, Y] / X2[D] + Y[X], published own C[X], and freshly fetched
    //    remote D[C] form post-merge cycle C -> X -> D -> C; C must be quarantined.
    let cx = minted_id(1_700_021_000_001, 1);
    let cy = minted_id(1_700_021_000_002, 2);
    let cc = minted_id(1_700_021_000_003, 3);
    let cd = minted_id(1_700_021_000_004, 4);
    let mut fork_xy = enc(cx, foreign_f, vec![cd, cy], thread_open("a", "x1"));
    fork_xy.extend_from_slice(&enc(cx, foreign_f, vec![cd], thread_open("a", "x2")));
    fork_xy.extend_from_slice(&enc(cy, foreign_f, vec![cx], thread_open("a", "y")));
    let cc_bytes = enc(cc, old_r, vec![cx], thread_open("a", "c"));
    let cd_bytes = enc(cd, foreign_g, vec![cc], thread_open("a", "d"));

    let mut jc = BoardJournal::new();
    jc.add_segment(&cc_bytes, old_r, "o");
    jc.add_segment(&cd_bytes, foreign_g, "g");
    let surv_c = jc.replay();
    let mut hc = BoardHistoricalGraph::new();
    hc.record_local_segment(old_r, &cc_bytes);
    hc.record_fork_segment(foreign_f, &fork_xy);
    hc.record_remote_segment(old_r, &cc_bytes);
    hc.record_remote_segment(foreign_g, &cd_bytes);
    let diff_c = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: cc_bytes.clone(),
        }],
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: cc_bytes,
        }],
    );
    let plan_c = plan_board_rekey(&surv_c, old_r, new_r, &diff_c, &mut hc, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert!(plan_c.reemitted.is_empty());
    assert_eq!(plan_c.quarantined.len(), 1);
}

#[test]
fn asymmetric_surviving_stand_in_never_invents_phantom_union_cycle() {
    let foreign_f = rep(0xaaaa_0001);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);

    // Asymmetric conflicting variants S1[T, X] and S2[T] settle by intersection to StandIn([T]).
    // Own branch X[S] -> X2[X] legitimately descends from T and must beat shorter branch G[].
    let t = minted_id(1_700_030_000_001, 1);
    let s = minted_id(1_700_030_000_002, 2);
    let x = minted_id(1_700_030_000_003, 3);
    let x2 = minted_id(1_700_030_000_004, 4);
    let g = minted_id(1_700_030_000_005, 5);

    let mut f_bytes = enc(t, foreign_f, vec![], thread_open("a", "root"));
    f_bytes.extend_from_slice(&enc(s, foreign_f, vec![t, x], thread_open("a", "s1")));
    f_bytes.extend_from_slice(&enc(s, foreign_f, vec![t], thread_open("a", "s2")));

    let mut own_bytes = enc(g, old_r, vec![], thread_open("b", "other"));
    own_bytes.extend_from_slice(&enc(x, old_r, vec![s], reply_op(t, "reply 1")));
    own_bytes.extend_from_slice(&enc(x2, old_r, vec![x], reply_op(t, "reply 2")));

    let mut surv_j = BoardJournal::new();
    surv_j.add_segment(&f_bytes, foreign_f, "f");
    let surviving = surv_j.replay();
    assert!(surviving.ancestry().contains(s));

    let mut history = BoardHistoricalGraph::new();
    history.record_local_segment(foreign_f, &f_bytes);
    let diff = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: own_bytes,
        }],
        &[],
    );
    let mut seq = 60_000u64;
    let plan = plan_board_rekey(&surviving, old_r, new_r, &diff, &mut history, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    let recovered: Vec<EventId> = plan.reemitted.iter().map(|r| r.old_id).collect();
    assert_eq!(recovered, vec![x, x2]);
    assert_eq!(plan.quarantined.len(), 1);
    assert_eq!(plan.quarantined[0].event_id, Some(g));
}

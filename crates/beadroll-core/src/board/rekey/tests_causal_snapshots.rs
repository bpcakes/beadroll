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
fn canonical_cycle_never_suppresses_archived_cycle_sharing_a_node() {
    let foreign_f = rep(0xaaaa_0001);
    let foreign_g = rep(0xaaaa_0002);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);
    let mut seq = 10_000u64;

    // 1. Canonical V[W] <-> W[V], archived V[R], own retract R[T, V]: R stays quarantined.
    let t1 = minted_id(1_700_100_000_001, 1);
    let v1 = minted_id(1_700_100_000_002, 2);
    let w1 = minted_id(1_700_100_000_003, 3);
    let r1 = minted_id(1_700_100_000_004, 4);
    let t1_bytes = enc(t1, foreign_g, vec![], thread_open("a", "t1"));
    let mut loc_f1 = enc(v1, foreign_f, vec![w1], thread_open("a", "v new"));
    loc_f1.extend_from_slice(&enc(w1, foreign_f, vec![v1], thread_open("a", "w new")));
    let fork_f1 = enc(v1, foreign_f, vec![r1], thread_open("a", "v old"));
    let r1_bytes = enc(r1, old_r, vec![t1, v1], retract_op(t1));

    let mut j1 = BoardJournal::new();
    j1.add_segment(&t1_bytes, foreign_g, "g");
    j1.add_segment(&loc_f1, foreign_f, "f");
    let surv1 = j1.replay();
    let mut h1 = BoardHistoricalGraph::new();
    h1.record_local_segment(foreign_g, &t1_bytes);
    h1.record_local_segment(foreign_f, &loc_f1);
    h1.record_fork_segment(foreign_f, &fork_f1);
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

    // 2. Canonical X[Z] <-> Z[X], archived X[Y] <-> Y[T, X], own retract R[Y]: R stays quarantined.
    let t2 = minted_id(1_700_101_000_001, 1);
    let x2 = minted_id(1_700_101_000_002, 2);
    let y2 = minted_id(1_700_101_000_003, 3);
    let z2 = minted_id(1_700_101_000_004, 4);
    let r2 = minted_id(1_700_101_000_005, 5);
    let t2_bytes = enc(t2, foreign_g, vec![], thread_open("a", "t2"));
    let mut loc_f2 = enc(x2, foreign_f, vec![z2], thread_open("a", "x new"));
    loc_f2.extend_from_slice(&enc(z2, foreign_f, vec![x2], thread_open("a", "z new")));
    let mut fork_f2 = enc(x2, foreign_f, vec![y2], thread_open("a", "x old"));
    fork_f2.extend_from_slice(&enc(y2, foreign_f, vec![t2, x2], thread_open("a", "y old")));
    let r2_bytes = enc(r2, old_r, vec![y2], retract_op(t2));

    let mut j2 = BoardJournal::new();
    j2.add_segment(&t2_bytes, foreign_g, "g");
    j2.add_segment(&loc_f2, foreign_f, "f");
    let surv2 = j2.replay();
    let mut h2 = BoardHistoricalGraph::new();
    h2.record_local_segment(foreign_g, &t2_bytes);
    h2.record_local_segment(foreign_f, &loc_f2);
    h2.record_fork_segment(foreign_f, &fork_f2);
    let d2 = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: r2_bytes,
        }],
        &[],
    );
    let p2 = plan_board_rekey(&surv2, old_r, new_r, &d2, &mut h2, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert!(p2.reemitted.is_empty());
    assert_eq!(p2.quarantined.len(), 1);
}

#[test]
fn multiple_fork_generations_and_canonical_conflict_subsets_preserve_archived_cycles() {
    let foreign_f = rep(0xaaaa_0001);
    let foreign_g = rep(0xaaaa_0002);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);
    let mut seq = 20_000u64;

    // 1. Two separate fork archives on F: earlier V[] and later U[T, V] <-> V[U].
    let t1 = minted_id(1_700_110_000_001, 1);
    let u1 = minted_id(1_700_110_000_002, 2);
    let v1 = minted_id(1_700_110_000_003, 3);
    let r1 = minted_id(1_700_110_000_004, 4);
    let t1_bytes = enc(t1, foreign_g, vec![], thread_open("a", "t1"));
    let loc_f1 = enc(v1, foreign_f, vec![], thread_open("a", "v current"));
    let old_fork = enc(v1, foreign_f, vec![], thread_open("a", "v ancient"));
    let mut recent_fork = enc(u1, foreign_f, vec![t1, v1], thread_open("a", "u recent"));
    recent_fork.extend_from_slice(&enc(v1, foreign_f, vec![u1], thread_open("a", "v recent")));
    let r1_bytes = enc(r1, old_r, vec![u1], retract_op(t1));

    let mut j1 = BoardJournal::new();
    j1.add_segment(&t1_bytes, foreign_g, "g");
    j1.add_segment(&loc_f1, foreign_f, "f");
    let surv1 = j1.replay();
    let mut h1 = BoardHistoricalGraph::new();
    h1.record_local_segment(foreign_g, &t1_bytes);
    h1.record_local_segment(foreign_f, &loc_f1);
    h1.record_fork_segment(foreign_f, &old_fork);
    h1.record_fork_segment(foreign_f, &recent_fork);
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

    // 2. Single archive U[T, V] <-> V[U] where canonical F retained identical V[U] AND added
    //    conflicting V[]: archived unique V[U] must still close the cycle.
    let t2 = minted_id(1_700_111_000_001, 1);
    let u2 = minted_id(1_700_111_000_002, 2);
    let v2 = minted_id(1_700_111_000_003, 3);
    let r2 = minted_id(1_700_111_000_004, 4);
    let t2_bytes = enc(t2, foreign_g, vec![], thread_open("a", "t2"));
    let v_shared = enc(v2, foreign_f, vec![u2], thread_open("a", "v same"));
    let mut loc_f2 = v_shared.clone();
    loc_f2.extend_from_slice(&enc(v2, foreign_f, vec![], thread_open("a", "v conflict")));
    let mut fork_f2 = enc(u2, foreign_f, vec![t2, v2], thread_open("a", "u2"));
    fork_f2.extend_from_slice(&v_shared);
    let r2_bytes = enc(r2, old_r, vec![u2], retract_op(t2));

    let mut j2 = BoardJournal::new();
    j2.add_segment(&t2_bytes, foreign_g, "g");
    j2.add_segment(&loc_f2, foreign_f, "f");
    let surv2 = j2.replay();
    let mut h2 = BoardHistoricalGraph::new();
    h2.record_local_segment(foreign_g, &t2_bytes);
    h2.record_local_segment(foreign_f, &loc_f2);
    h2.record_fork_segment(foreign_f, &fork_f2);
    let d2 = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: r2_bytes,
        }],
        &[],
    );
    let p2 = plan_board_rekey(&surv2, old_r, new_r, &d2, &mut h2, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert!(p2.reemitted.is_empty());
    assert_eq!(p2.quarantined.len(), 1);
}

#[test]
fn multi_replica_archived_conflict_breakable_stand_in_and_unrelated_archive_recover() {
    let f1 = rep(0xaaaa_0001);
    let f2 = rep(0xaaaa_0002);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);
    let mut seq = 30_000u64;

    // 1. F1 archived S1[T, R] while sibling replica F2 kept S2[T]: multi-replica overlay settles
    //    S to StandIn([T]) and recovers valid reply R[T, S].
    let t1 = minted_id(1_700_120_000_001, 1);
    let s1 = minted_id(1_700_120_000_002, 2);
    let r1 = minted_id(1_700_120_000_003, 3);
    let mut f2_bytes = enc(t1, f2, vec![], thread_open("a", "t1"));
    f2_bytes.extend_from_slice(&enc(s1, f2, vec![t1], thread_open("a", "s2")));
    let f1_fork = enc(s1, f1, vec![t1, r1], thread_open("a", "s1"));
    let r1_bytes = enc(r1, old_r, vec![t1, s1], reply_op(t1, "valid"));

    let mut j1 = BoardJournal::new();
    j1.add_segment(&f2_bytes, f2, "f2");
    let surv1 = j1.replay();
    let mut h1 = BoardHistoricalGraph::new();
    h1.record_local_segment(f2, &f2_bytes);
    h1.record_fork_segment(f1, &f1_fork);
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
    assert_eq!(
        p1.reemitted.iter().map(|r| r.old_id).collect::<Vec<_>>(),
        vec![r1]
    );

    // 2. Canonical post-merge stand-in S1[R], S2[R] with unpublished own reply R[T, S]: S breaks
    //    under replay-equivalent post-merge settlement and R recovers cleanly.
    let t2 = minted_id(1_700_121_000_001, 1);
    let s2 = minted_id(1_700_121_000_002, 2);
    let r2 = minted_id(1_700_121_000_003, 3);
    let mut loc2 = enc(t2, f1, vec![], thread_open("a", "t2"));
    loc2.extend_from_slice(&enc(s2, f1, vec![r2], thread_open("a", "s v1")));
    loc2.extend_from_slice(&enc(s2, f1, vec![r2], thread_open("a", "s v2")));
    let r2_bytes = enc(r2, old_r, vec![t2, s2], reply_op(t2, "valid"));

    let mut j2 = BoardJournal::new();
    j2.add_segment(&loc2, f1, "f1");
    let surv2 = j2.replay();
    let mut h2 = BoardHistoricalGraph::new();
    h2.record_local_segment(f1, &loc2);
    h2.record_post_merge_segment(f1, &loc2);
    let d2 = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: r2_bytes,
        }],
        &[],
    );
    let p2 = plan_board_rekey(&surv2, old_r, new_r, &d2, &mut h2, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert_eq!(
        p2.reemitted.iter().map(|r| r.old_id).collect::<Vec<_>>(),
        vec![r2]
    );

    // 3. Healthy canonical K1[X, Y], K2[X, Y], X[K], Y[] with unrelated archived Y[Z] <-> Z[Y]:
    //    X stays verified surviving and own reply R[X] recovers cleanly.
    let k = minted_id(1_700_122_000_001, 1);
    let x = minted_id(1_700_122_000_002, 2);
    let y = minted_id(1_700_122_000_003, 3);
    let z = minted_id(1_700_122_000_004, 4);
    let rx = minted_id(1_700_122_000_005, 5);
    let mut kx_bytes = enc(k, f1, vec![x, y], thread_open("a", "k1"));
    kx_bytes.extend_from_slice(&enc(k, f1, vec![x, y], thread_open("a", "k2")));
    kx_bytes.extend_from_slice(&enc(x, f1, vec![k], thread_open("a", "x root")));
    let y_cur = enc(y, f2, vec![], thread_open("a", "y cur"));
    let mut yz_fork = enc(y, f2, vec![z], thread_open("a", "y old"));
    yz_fork.extend_from_slice(&enc(z, f2, vec![y], thread_open("a", "z old")));
    let rx_bytes = enc(rx, old_r, vec![x], reply_op(x, "healthy reply"));

    let mut j3 = BoardJournal::new();
    j3.add_segment(&kx_bytes, f1, "f1");
    j3.add_segment(&y_cur, f2, "f2");
    let surv3 = j3.replay();
    let mut h3 = BoardHistoricalGraph::new();
    h3.record_local_segment(f1, &kx_bytes);
    h3.record_local_segment(f2, &y_cur);
    h3.record_fork_segment(f2, &yz_fork);
    let d3 = diff_replica_segments(
        &[SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: rx_bytes,
        }],
        &[],
    );
    let p3 = plan_board_rekey(&surv3, old_r, new_r, &d3, &mut h3, |ms| {
        seq += 1;
        minted_id(ms, seq)
    });
    assert_eq!(
        p3.reemitted.iter().map(|r| r.old_id).collect::<Vec<_>>(),
        vec![rx]
    );
}

#[test]
fn run_one_fork_replaced_connector_blocks_cycle_with_freshly_fetched_remote_edge() {
    let f1 = rep(0xaaaa_0001);
    let f2 = rep(0xaaaa_0002);
    let old_r = rep(0xbbbb_0001);
    let new_r = rep(0xcccc_0001);
    let mut seq = 40_000u64;

    // Pre-merge local (no fork archives yet): T[] on f2, X[T, D] on f1, own retract C[X].
    // Fresh remote: f2 adds D[C]; f1 replaces X with either X[M] (unplaced) or X[] (placed).
    let t = minted_id(1_700_130_000_001, 1);
    let x = minted_id(1_700_130_000_002, 2);
    let d = minted_id(1_700_130_000_003, 3);
    let c = minted_id(1_700_130_000_004, 4);
    let missing_m = minted_id(1_700_130_000_009, 9);

    let t_bytes = enc(t, f2, vec![], thread_open("a", "t"));
    let x_local = enc(x, f1, vec![t, d], thread_open("a", "x local"));
    let c_bytes = enc(c, old_r, vec![x], retract_op(t));
    let mut f2_post = t_bytes.clone();
    f2_post.extend_from_slice(&enc(d, f2, vec![c], thread_open("a", "d remote")));

    for x_remote in [
        enc(x, f1, vec![missing_m], thread_open("a", "x unplaced")),
        enc(x, f1, vec![], thread_open("a", "x placed")),
    ] {
        let mut j = BoardJournal::new();
        j.add_segment(&f2_post, f2, "f2");
        j.add_segment(&x_remote, f1, "f1");
        let surv = j.replay();

        let mut h = BoardHistoricalGraph::new();
        h.record_local_segment(f2, &t_bytes);
        h.record_local_segment(f1, &x_local);
        h.record_remote_segment(f2, &f2_post);
        h.record_remote_segment(f1, &x_remote);
        h.record_post_merge_segment(f2, &f2_post);
        h.record_post_merge_segment(f1, &x_remote);

        let diff = diff_replica_segments(
            &[SegmentData {
                file: "000001.jsonl".to_owned(),
                bytes: c_bytes.clone(),
            }],
            &[],
        );
        let plan = plan_board_rekey(&surv, old_r, new_r, &diff, &mut h, |ms| {
            seq += 1;
            minted_id(ms, seq)
        });
        assert!(plan.reemitted.is_empty());
        assert_eq!(plan.quarantined.len(), 1);
    }
}

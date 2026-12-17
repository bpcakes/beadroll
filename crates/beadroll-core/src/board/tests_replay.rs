use std::collections::BTreeMap;

use super::tests::{encode_all, ev_id, msg_ev, open_ev, rep};
use super::*;
use crate::id::EventId;

pub(super) fn all_topo_orders(
    nodes: &[EventId],
    deps: &BTreeMap<EventId, Vec<EventId>>,
) -> Vec<Vec<EventId>> {
    fn dfs(
        nodes: &[EventId],
        deps: &BTreeMap<EventId, Vec<EventId>>,
        chosen: &mut Vec<EventId>,
        out: &mut Vec<Vec<EventId>>,
    ) {
        if chosen.len() == nodes.len() {
            out.push(chosen.clone());
            return;
        }
        for &node in nodes {
            if chosen.contains(&node) {
                continue;
            }
            let ready = deps
                .get(&node)
                .is_none_or(|ds| ds.iter().all(|d| chosen.contains(d)));
            if ready {
                chosen.push(node);
                dfs(nodes, deps, chosen, out);
                chosen.pop();
            }
        }
    }
    let mut out = Vec::new();
    dfs(nodes, deps, &mut Vec::new(), &mut out);
    out
}

#[test]
fn clock_skew_diamond_registers_are_invariant_across_all_topological_orders() {
    let (r1, r2) = (rep("11111111"), rep("22222222"));
    let (root, c, a, b, d) = (
        ev_id(1_700_000_000_000, 1),
        ev_id(1_700_000_020_000, 20),
        ev_id(1_700_000_010_000, 10),
        ev_id(1_700_000_015_000, 15),
        ev_id(1_700_000_005_000, 5),
    );
    let events = vec![
        open_ev(root, (r1, "georg"), vec![], "general", "root", "fyi", &[]),
        BoardEvent {
            id: c,
            replica: r1,
            deps: vec![root],
            actor: ActorMeta::named("georg"),
            op: BoardOp::ThreadStatus {
                thread_uid: root,
                status: ThreadStatus::Resolved,
                reason: Some("c".to_owned()),
            },
        },
        BoardEvent {
            id: a,
            replica: r1,
            deps: vec![c],
            actor: ActorMeta::named("georg"),
            op: BoardOp::ThreadStatus {
                thread_uid: root,
                status: ThreadStatus::Open,
                reason: Some("a-wins".to_owned()),
            },
        },
        BoardEvent {
            id: b,
            replica: r2,
            deps: vec![root],
            actor: ActorMeta::named("anna"),
            op: BoardOp::ThreadStatus {
                thread_uid: root,
                status: ThreadStatus::Archived,
                reason: Some("b".to_owned()),
            },
        },
        BoardEvent {
            id: d,
            replica: r2,
            deps: vec![b],
            actor: ActorMeta::named("anna"),
            op: BoardOp::ThreadStatus {
                thread_uid: root,
                status: ThreadStatus::Resolved,
                reason: Some("d-smaller-id".to_owned()),
            },
        },
    ];

    let mut journal = BoardJournal::new();
    let mut deps_map: BTreeMap<EventId, Vec<EventId>> = BTreeMap::new();
    let mut nodes = Vec::new();
    for ev in &events {
        nodes.push(ev.id);
        deps_map.insert(ev.id, ev.deps.clone());
        journal.add_segment(&encode_board_event(ev).unwrap(), ev.replica, "seg");
    }

    let orders = all_topo_orders(&nodes, &deps_map);
    assert_eq!(orders.len(), 6);
    let baseline = journal.replay();
    assert_eq!(baseline.thread(root).unwrap().status(), ThreadStatus::Open);
    assert_eq!(baseline.thread(root).unwrap().status_winner().unwrap().0, a);
    assert_eq!(baseline.thread(root).unwrap().status_heads.len(), 2);

    for order in orders {
        let proj = journal.replay_with_order(&order);
        assert_eq!(proj.threads(), baseline.threads());
        assert_eq!(proj.messages(), baseline.messages());
        assert_eq!(proj.history_digest(), baseline.history_digest());
    }
}

#[test]
fn poset_thread_local_kahn_preserves_transitivity_through_checkpoints_and_other_threads() {
    let (r1, r2) = (rep("11111111"), rep("22222222"));
    let (t_a, m1, t_b, cp, m2, m3) = (
        ev_id(1_700_000_000_000, 1),
        ev_id(1_700_000_050_000, 50),
        ev_id(1_700_000_060_000, 60),
        ev_id(1_700_000_070_000, 70),
        ev_id(1_700_000_010_000, 10),
        ev_id(1_700_000_020_000, 20),
    );
    let events = vec![
        open_ev(t_a, (r1, "georg"), vec![], "alpha", "Thread A", "fyi", &[]),
        msg_ev(
            m1,
            (r1, "georg"),
            vec![t_a],
            t_a,
            "first",
            None,
            MessageAwaitDelta::default(),
        ),
        open_ev(t_b, (r1, "georg"), vec![m1], "beta", "Thread B", "fyi", &[]),
        BoardEvent {
            id: cp,
            replica: r1,
            deps: vec![t_b],
            actor: ActorMeta::named("georg"),
            op: BoardOp::Checkpoint,
        },
        msg_ev(
            m2,
            (r1, "georg"),
            vec![cp],
            t_a,
            "transitively after m1",
            Some(m1),
            MessageAwaitDelta::default(),
        ),
        msg_ev(
            m3,
            (r2, "anna"),
            vec![t_a],
            t_a,
            "concurrent with m1",
            None,
            MessageAwaitDelta::default(),
        ),
    ];

    let mut journal = BoardJournal::new();
    let mut deps_map: BTreeMap<EventId, Vec<EventId>> = BTreeMap::new();
    let mut nodes = Vec::new();
    for ev in &events {
        nodes.push(ev.id);
        deps_map.insert(ev.id, ev.deps.clone());
        journal.add_segment(&encode_board_event(ev).unwrap(), ev.replica, "seg");
    }

    let baseline = journal.replay();
    assert_eq!(
        baseline.thread(t_a).unwrap().message_order,
        vec![t_a, m3, m1, m2]
    );
    for order in all_topo_orders(&nodes, &deps_map) {
        let proj = journal.replay_with_order(&order);
        assert_eq!(
            proj.thread(t_a).unwrap().message_order,
            vec![t_a, m3, m1, m2]
        );
    }
}

#[test]
fn long_linear_thread_with_early_branch_orders_in_sparse_time_and_memory() {
    let (r1, r2) = (rep("11111111"), rep("22222222"));
    let root = ev_id(1_700_000_000_000, 1);
    let side = ev_id(1_700_000_000_005, 999_999);

    let mut seg1 = encode_board_event(&open_ev(
        root,
        (r1, "georg"),
        vec![],
        "scale",
        "root",
        "fyi",
        &[],
    ))
    .unwrap();
    let mut prev = root;
    let total_linear = 10_000u64;
    for i in 1..=total_linear {
        let id = ev_id(1_700_000_000_000 + i, u128::from(i + 1));
        seg1.extend_from_slice(
            &encode_board_event(&msg_ev(
                id,
                (r1, "georg"),
                vec![prev],
                root,
                "m",
                None,
                MessageAwaitDelta::default(),
            ))
            .unwrap(),
        );
        prev = id;
    }
    let seg2 = encode_board_event(&msg_ev(
        side,
        (r2, "anna"),
        vec![root],
        root,
        "early branch",
        None,
        MessageAwaitDelta::default(),
    ))
    .unwrap();

    let mut journal = BoardJournal::new();
    journal.add_segment(&seg1, r1, "r1");
    journal.add_segment(&seg2, r2, "r2");
    let proj = journal.replay();
    let thread = proj.thread(root).unwrap();
    assert!(thread.had_branch);
    assert_eq!(thread.message_order.len(), (total_linear as usize) + 2);
    assert_eq!(thread.message_order[0], root);
    // `side` has timestamp +5, so it sorts after linear messages 1..=5 and before 6.
    assert_eq!(thread.message_order[6], side);
    assert_eq!(*thread.message_order.last().unwrap(), prev);
}

#[test]
fn independent_roots_stay_sparse_and_foreign_breaks_are_applied_and_diagnosed() {
    let r = rep("33333333");
    let mut seg = Vec::new();
    for i in 0u128..3_200 {
        let ev = BoardEvent {
            id: ev_id(1_700_000_000_000 + i as u64, i + 1),
            replica: r,
            deps: vec![],
            actor: ActorMeta::named("georg"),
            op: BoardOp::Checkpoint,
        };
        seg.extend_from_slice(&encode_board_event(&ev).unwrap());
    }
    let mut journal = BoardJournal::new();
    journal.add_segment(&seg, r, "broken");
    let proj = journal.replay();
    assert_eq!(proj.ancestry().len(), 3_200);
    assert_eq!(proj.ancestry().chain_count(), 3_200);
    assert_eq!(proj.ancestry().sets.len(), 1);
    assert_eq!(proj.ancestry().positions_len(), 0);
    assert!(proj.has_chain_break(r));
    assert_eq!(proj.chain_breaks()[&r].len(), 3_199);
    assert!(proj.causes_for(r).has_chain_break);
    assert!(proj.causes_for(r).predecessor_placed);
}

#[test]
fn interleaved_branches_alternating_replicas_and_post_merge_runs_keep_clocks_compact() {
    let (r1, r2) = (rep("11111111"), rep("22222222"));

    // 1. Interleaved two-branch same-replica history A1, B1, A2, B2, ... reuses 2 chains and 0 positions.
    let mut seg = Vec::new();
    let (mut prev_a, mut prev_b): (Option<EventId>, Option<EventId>) = (None, None);
    for i in 0u64..2_000 {
        let id_a = ev_id(1_700_000_000_000 + i * 2, u128::from(i * 2 + 1));
        let id_b = ev_id(1_700_000_000_000 + i * 2 + 1, u128::from(i * 2 + 2));
        seg.extend_from_slice(&encode_all(&[
            BoardEvent {
                id: id_a,
                replica: r1,
                deps: prev_a.into_iter().collect(),
                actor: ActorMeta::named("georg"),
                op: BoardOp::Checkpoint,
            },
            BoardEvent {
                id: id_b,
                replica: r1,
                deps: prev_b.into_iter().collect(),
                actor: ActorMeta::named("georg"),
                op: BoardOp::Checkpoint,
            },
        ]));
        prev_a = Some(id_a);
        prev_b = Some(id_b);
    }
    let mut j_inter = BoardJournal::new();
    j_inter.add_segment(&seg, r1, "interleaved");
    let p_inter = j_inter.replay();
    assert_eq!(p_inter.ancestry().chain_count(), 2);
    assert_eq!(p_inter.ancestry().positions_len(), 0);
    assert!(
        p_inter
            .ancestry()
            .reaches(prev_a.unwrap(), ev_id(1_700_000_000_000, 1))
    );
    assert!(
        !p_inter
            .ancestry()
            .reaches(prev_a.unwrap(), ev_id(1_700_000_000_001, 2))
    );

    // 2. Alternating two-replica linear conversation collapses onto 1 chain with 0 positions.
    let (mut seg_a, mut seg_b) = (Vec::new(), Vec::new());
    let mut tip: Option<EventId> = None;
    for i in 0u64..1_000 {
        let id = ev_id(1_700_000_100_000 + i, u128::from(i + 1));
        let (replica, target_seg) = if i % 2 == 0 {
            (r1, &mut seg_a)
        } else {
            (r2, &mut seg_b)
        };
        target_seg.extend_from_slice(
            &encode_board_event(&BoardEvent {
                id,
                replica,
                deps: tip.into_iter().collect(),
                actor: ActorMeta::named("georg"),
                op: BoardOp::Checkpoint,
            })
            .unwrap(),
        );
        tip = Some(id);
    }
    let mut j_alt = BoardJournal::new();
    j_alt.add_segment(&seg_a, r1, "a");
    j_alt.add_segment(&seg_b, r2, "b");
    let p_alt = j_alt.replay();
    assert_eq!(p_alt.ancestry().chain_count(), 1);
    assert_eq!(p_alt.ancestry().positions_len(), 0);
}

#[test]
fn post_merge_linear_runs_share_off_chain_clock_with_zero_extra_positions() {
    let r1 = rep("11111111");
    let mut roots = Vec::new();
    let mut seg_merge = Vec::new();
    for i in 0u64..256 {
        let id = ev_id(1_700_000_200_000 + i, u128::from(i + 1));
        roots.push(id);
        seg_merge.extend_from_slice(
            &encode_board_event(&BoardEvent {
                id,
                replica: r1,
                deps: vec![],
                actor: ActorMeta::named("georg"),
                op: BoardOp::Checkpoint,
            })
            .unwrap(),
        );
    }
    let mut merge_tip: Option<EventId> = None;
    for (chunk_idx, chunk) in roots.chunks(32).enumerate() {
        let id = ev_id(
            1_700_000_300_000 + chunk_idx as u64,
            (chunk_idx + 1) as u128,
        );
        let mut deps = chunk.to_vec();
        if let Some(prev) = merge_tip {
            deps.push(prev);
        }
        seg_merge.extend_from_slice(
            &encode_board_event(&BoardEvent {
                id,
                replica: r1,
                deps,
                actor: ActorMeta::named("georg"),
                op: BoardOp::Checkpoint,
            })
            .unwrap(),
        );
        merge_tip = Some(id);
    }
    let mut j_before_tail = BoardJournal::new();
    j_before_tail.add_segment(&seg_merge, r1, "m");
    let positions_after_merge = j_before_tail.replay().ancestry().positions_len();

    let mut cur = merge_tip.unwrap();
    for i in 0u64..2_000 {
        let id = ev_id(1_700_000_400_000 + i, u128::from(i + 1));
        seg_merge.extend_from_slice(
            &encode_board_event(&BoardEvent {
                id,
                replica: r1,
                deps: vec![cur],
                actor: ActorMeta::named("georg"),
                op: BoardOp::Checkpoint,
            })
            .unwrap(),
        );
        cur = id;
    }
    let mut j_after_tail = BoardJournal::new();
    j_after_tail.add_segment(&seg_merge, r1, "m");
    let p_tail = j_after_tail.replay();
    assert_eq!(p_tail.ancestry().positions_len(), positions_after_merge);
    assert!(p_tail.ancestry().reaches(cur, roots[0]));
    assert!(p_tail.ancestry().reaches(cur, roots[255]));
}

#[test]
fn ancestry_digest_matches_frozen_spec_vector_and_sorts_dep_digests() {
    let r = rep("c3d4e5f6");
    let root_id = EventId::parse("01950000-0001-7000-8000-000000000001").unwrap();
    let spec_line = "{\"v\":2,\"id\":\"01950000-0001-7000-8000-000000000001\",\"replica\":\"c3d4e5f6\",\"deps\":[],\"actor\":{\"name\":\"orch-alpha\"},\"op\":\"thread_open\",\"target\":\"01950000-0001-7000-8000-000000000001\",\"data\":{\"channel\":\"alpha/decisions\",\"body\":\"Ship?\",\"kind\":\"approval\",\"awaiting\":[\"anna\",\"georg\"]}}\n";
    let mut journal = BoardJournal::new();
    journal.add_segment(spec_line.as_bytes(), r, "spec");
    let proj = journal.replay();
    assert_eq!(
        proj.ancestry().ancestry_digest(root_id).unwrap().to_hex(),
        "cdf2e9a410212c411dce50d2c1c3d789"
    );

    // Multi-dep event hashes dep ancestry digests sorted by digest value, not by dep EventId.
    let mut pair = None;
    let mut j2 = BoardJournal::new();
    let mut dep_ids = Vec::new();
    for seq in 1u128..32 {
        let id = ev_id(1_700_000_000_000, seq);
        let line = encode_board_event(&BoardEvent {
            id,
            replica: r,
            deps: vec![],
            actor: ActorMeta::named("georg"),
            op: BoardOp::Checkpoint,
        })
        .unwrap();
        j2.add_segment(&line, r, "deps");
        dep_ids.push(id);
    }
    let p_deps = j2.replay();
    'search: for i in 0..dep_ids.len() {
        for j in (i + 1)..dep_ids.len() {
            let da = p_deps.ancestry().ancestry_digest(dep_ids[i]).unwrap();
            let db = p_deps.ancestry().ancestry_digest(dep_ids[j]).unwrap();
            if da > db {
                pair = Some(((dep_ids[i], da), (dep_ids[j], db)));
                break 'search;
            }
        }
    }
    let ((id_lo, dig_hi), (id_hi, dig_lo)) = pair.unwrap();
    assert!(id_lo < id_hi && dig_lo < dig_hi);

    let join_id = ev_id(1_700_000_001_000, 100);
    let join_bytes = encode_board_event(&BoardEvent {
        id: join_id,
        replica: r,
        deps: vec![id_lo, id_hi],
        actor: ActorMeta::named("georg"),
        op: BoardOp::Checkpoint,
    })
    .unwrap();
    j2.add_segment(&join_bytes, r, "join");
    let p_join = j2.replay();

    let raw_no_lf = &join_bytes[..join_bytes.len() - 1];
    let content_digest = digest::normal_content_digest(raw_no_lf);
    let expected = digest::compute_ancestry_digest(
        &content_digest,
        &[dig_lo, dig_hi],
        digest::StandInFlag::Normal,
    );
    assert_eq!(p_join.ancestry().ancestry_digest(join_id), Some(expected));
}

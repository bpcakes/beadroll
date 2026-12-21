use std::collections::BTreeMap;

use super::fixtures::{
    checkpoint_by, encode_all, ev_id, plain_fyi, plain_reply, rep, retract_ev, status_ev,
};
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
fn retraction_history_preserves_superseded_withdrawals_in_deterministic_causal_order() {
    use RetractState::{Active, Retracted};

    let (a, b) = (rep("11111111"), rep("22222222"));
    let [root, reply, undo, other, withdraw] = [1, 2, 3, 4, 5].map(|n| ev_id(n, 0));
    let events = [
        plain_fyi(root, (a, "bob"), vec![], "general", "root"),
        plain_reply(reply, (a, "bob"), vec![root], root, "reply", None),
        retract_ev(withdraw, (a, "bob"), vec![reply], reply, Retracted, None),
        retract_ev(undo, (a, "bob"), vec![withdraw], reply, Active, None),
        retract_ev(other, (b, "bob"), vec![reply], root, Retracted, None),
    ];
    let mut journal = BoardJournal::new();
    for event in &events {
        journal.add_event(event, "seg");
    }
    let ids = events.each_ref().map(|event| event.id);
    let deps = events.iter().map(|ev| (ev.id, ev.deps.clone())).collect();
    for order in all_topo_orders(&ids, &deps) {
        let projection = journal.replay_with_order(&order);
        let thread = projection.thread(root).unwrap();
        let history: Vec<_> = thread
            .retractions
            .iter()
            .map(|op| (op.event_id, op.message_uid, op.state))
            .collect();
        assert_eq!(
            history,
            [
                (other, root, Retracted),
                (withdraw, reply, Retracted),
                (undo, reply, Active),
            ]
        );
        assert!(!projection.message(reply).unwrap().is_retracted());
        assert_eq!(
            BoardProjection::decode(&projection.encode()).unwrap(),
            projection
        );
    }
    let mut reordered = journal.replay();
    reordered
        .threads
        .get_mut(&root)
        .unwrap()
        .retractions
        .swap(0, 1);
    assert!(BoardProjection::decode(&reordered.encode()).is_err());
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
        plain_fyi(root, (r1, "georg"), vec![], "general", "root"),
        status_ev(
            c,
            (r1, "georg"),
            vec![root],
            root,
            ThreadStatus::Resolved,
            Some("c"),
        ),
        status_ev(
            a,
            (r1, "georg"),
            vec![c],
            root,
            ThreadStatus::Open,
            Some("a-wins"),
        ),
        status_ev(
            b,
            (r2, "anna"),
            vec![root],
            root,
            ThreadStatus::Archived,
            Some("b"),
        ),
        status_ev(
            d,
            (r2, "anna"),
            vec![b],
            root,
            ThreadStatus::Resolved,
            Some("d-smaller-id"),
        ),
    ];

    let mut journal = BoardJournal::new();
    let mut deps_map: BTreeMap<EventId, Vec<EventId>> = BTreeMap::new();
    let mut nodes = Vec::new();
    for ev in &events {
        nodes.push(ev.id);
        deps_map.insert(ev.id, ev.deps.clone());
        journal.add_event(ev, "seg");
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
        plain_fyi(t_a, (r1, "georg"), vec![], "alpha", "Thread A"),
        plain_reply(m1, (r1, "georg"), vec![t_a], t_a, "first", None),
        plain_fyi(t_b, (r1, "georg"), vec![m1], "beta", "Thread B"),
        checkpoint_by(cp, r1, vec![t_b], "georg"),
        plain_reply(
            m2,
            (r1, "georg"),
            vec![cp],
            t_a,
            "transitively after m1",
            Some(m1),
        ),
        plain_reply(m3, (r2, "anna"), vec![t_a], t_a, "concurrent with m1", None),
    ];

    let mut journal = BoardJournal::new();
    let mut deps_map: BTreeMap<EventId, Vec<EventId>> = BTreeMap::new();
    let mut nodes = Vec::new();
    for ev in &events {
        nodes.push(ev.id);
        deps_map.insert(ev.id, ev.deps.clone());
        journal.add_event(ev, "seg");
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

    let mut seg1 = plain_fyi(root, (r1, "georg"), vec![], "scale", "root").encoded();
    let mut prev = root;
    let total_linear = 10_000u64;
    for i in 1..=total_linear {
        let id = ev_id(1_700_000_000_000 + i, u128::from(i + 1));
        seg1.extend(plain_reply(id, (r1, "georg"), vec![prev], root, "m", None).encoded());
        prev = id;
    }
    let seg2 = plain_reply(side, (r2, "anna"), vec![root], root, "early branch", None).encoded();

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
        let ev = checkpoint_by(
            ev_id(1_700_000_000_000 + i as u64, i + 1),
            r,
            vec![],
            "georg",
        );
        seg.extend(ev.encoded());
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
            checkpoint_by(id_a, r1, prev_a.into_iter().collect(), "georg"),
            checkpoint_by(id_b, r1, prev_b.into_iter().collect(), "georg"),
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
        target_seg.extend(checkpoint_by(id, replica, tip.into_iter().collect(), "georg").encoded());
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
        seg_merge.extend(checkpoint_by(id, r1, vec![], "georg").encoded());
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
        seg_merge.extend(checkpoint_by(id, r1, deps, "georg").encoded());
        merge_tip = Some(id);
    }
    let mut j_before_tail = BoardJournal::new();
    j_before_tail.add_segment(&seg_merge, r1, "m");
    let positions_after_merge = j_before_tail.replay().ancestry().positions_len();

    let mut cur = merge_tip.unwrap();
    for i in 0u64..2_000 {
        let id = ev_id(1_700_000_400_000 + i, u128::from(i + 1));
        seg_merge.extend(checkpoint_by(id, r1, vec![cur], "georg").encoded());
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
        j2.add_event(&checkpoint_by(id, r, vec![], "georg"), "deps");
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
    let join_bytes = checkpoint_by(join_id, r, vec![id_lo, id_hi], "georg").encoded();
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

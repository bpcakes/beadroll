use std::collections::BTreeMap;

use super::tests::{ev_id, msg_ev, open_ev, rep};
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
fn admission_enforces_262144_byte_limit_and_stray_mismatched_replica_never_poisons_home() {
    let r1 = rep("11111111");
    let r2 = rep("22222222");
    let id1 = ev_id(1_700_000_000_000, 1);
    let id2 = ev_id(1_700_000_000_100, 2);

    let prefix = format!(
        "{{\"v\":2,\"id\":\"{id1}\",\"replica\":\"11111111\",\"deps\":[],\"actor\":{{\"name\":\"georg\"}},\"op\":\"thread_open\",\"target\":\"{id1}\",\"data\":{{\"channel\":\"general\",\"body\":\""
    );
    let suffix = "\"}}";
    let exact_pad = BOARD_MAX_EVENT_BYTES - 1 - prefix.len() - suffix.len();
    let exact_line = format!("{prefix}{}{suffix}\n", "a".repeat(exact_pad));
    assert_eq!(exact_line.len(), BOARD_MAX_EVENT_BYTES);

    let over_line = format!("{prefix}{}{suffix}\n", "a".repeat(exact_pad + 1));
    let mut j_over = BoardJournal::new();
    j_over.add_segment(over_line.as_bytes(), r1, "over");
    let p_over = j_over.replay();
    assert!(p_over.ancestry().is_empty());
    assert_eq!(p_over.diagnostics()[0].kind, TroubleKind::Invalid);

    let stray = format!(
        "{{\"v\":2,\"id\":\"{id1}\",\"replica\":\"11111111\",\"deps\":[],\"actor\":{{\"name\":\"eve\"}},\"op\":\"thread_open\",\"target\":\"{id1}\",\"data\":{{\"channel\":\"hijack\",\"body\":\"poison\"}}}}\n"
    );
    let r2_ok_1 = encode_board_event(&msg_ev(
        id2,
        (r2, "anna"),
        vec![id1],
        id1,
        "clean reply",
        None,
        MessageAwaitDelta::default(),
    ))
    .unwrap();
    let id3 = ev_id(1_700_000_000_200, 3);
    let r2_ok_2 = encode_board_event(&BoardEvent {
        id: id3,
        replica: r2,
        deps: vec![id2],
        actor: ActorMeta::named("anna"),
        op: BoardOp::Checkpoint,
    })
    .unwrap();
    let mut seg2 = r2_ok_1;
    seg2.extend_from_slice(stray.as_bytes());
    seg2.extend_from_slice(&r2_ok_2);

    let mut journal = BoardJournal::new();
    journal.add_segment(&seg2, r2, "r2");
    journal.add_segment(exact_line.as_bytes(), r1, "r1");
    let proj = journal.replay();

    assert_eq!(proj.thread(id1).unwrap().channel, "general");
    assert_eq!(proj.message(id1).unwrap().actor.name, "georg");
    assert_eq!(proj.message(id2).unwrap().body, "clean reply");
    assert!(proj.chain_breaks().is_empty());
    assert!(
        proj.diagnostics()
            .iter()
            .any(|d| d.kind == TroubleKind::Invalid && d.event == Some(id1))
    );
    assert!(
        !proj
            .diagnostics()
            .iter()
            .any(|d| d.kind == TroubleKind::Quarantined)
    );
}

#[test]
fn home_conflict_stand_in_is_deterministic_and_keeps_dependents_placed() {
    let r1 = rep("11111111");
    let r2 = rep("22222222");
    let root = ev_id(1_700_000_000_000, 1);
    let conflict = ev_id(1_700_000_000_100, 2);
    let extra_a = ev_id(1_700_000_000_050, 3);
    let extra_b = ev_id(1_700_000_000_060, 4);
    let after = ev_id(1_700_000_000_200, 5);

    let mut seg1 = Vec::new();
    for ev in [
        open_ev(root, (r1, "georg"), vec![], "general", "root", "fyi", &[]),
        BoardEvent {
            id: extra_a,
            replica: r1,
            deps: vec![root],
            actor: ActorMeta::named("georg"),
            op: BoardOp::Checkpoint,
        },
        msg_ev(
            conflict,
            (r1, "georg"),
            vec![root, extra_a],
            root,
            "variant A",
            None,
            MessageAwaitDelta::default(),
        ),
        msg_ev(
            after,
            (r1, "georg"),
            vec![conflict],
            root,
            "after stand-in",
            None,
            MessageAwaitDelta::default(),
        ),
    ] {
        seg1.extend_from_slice(&encode_board_event(&ev).unwrap());
    }

    let mut seg2 = Vec::new();
    for ev in [
        BoardEvent {
            id: extra_b,
            replica: r2,
            deps: vec![root],
            actor: ActorMeta::named("anna"),
            op: BoardOp::Checkpoint,
        },
        msg_ev(
            conflict,
            (r2, "anna"),
            vec![root, extra_b],
            root,
            "variant B",
            None,
            MessageAwaitDelta::default(),
        ),
    ] {
        seg2.extend_from_slice(&encode_board_event(&ev).unwrap());
    }

    let mut j_ab = BoardJournal::new();
    j_ab.add_segment(&seg1, r1, "r1");
    j_ab.add_segment(&seg2, r2, "r2");
    let p_ab = j_ab.replay();

    let mut j_ba = BoardJournal::new();
    j_ba.add_segment(&seg2, r2, "r2");
    j_ba.add_segment(&seg1, r1, "r1");
    let p_ba = j_ba.replay();

    let stand_ab = p_ab.ancestry().get(conflict).unwrap();
    let stand_ba = p_ba.ancestry().get(conflict).unwrap();
    assert_eq!(stand_ab.kind, PlacedKind::StandIn);
    assert_eq!(stand_ab.deps.as_ref(), &[root]);
    assert_eq!(stand_ab.ancestry_digest, stand_ba.ancestry_digest);
    assert_eq!(p_ab.history_digest(), p_ba.history_digest());
    assert!(p_ab.message(conflict).is_none());
    assert_eq!(p_ab.message(after).unwrap().body, "after stand-in");
    assert!(p_ab.ancestry().reaches(after, root));
    assert!(!p_ab.ancestry().reaches(conflict, extra_a));
    assert!(!p_ab.ancestry().reaches(conflict, extra_b));
    assert_ne!(stand_ab.chain, p_ab.ancestry().get(root).unwrap().chain);
    assert_ne!(stand_ab.chain, p_ab.ancestry().get(extra_a).unwrap().chain);
    assert_ne!(stand_ab.chain, p_ab.ancestry().get(extra_b).unwrap().chain);
    assert!(
        p_ab.diagnostics()
            .iter()
            .any(|d| d.kind == TroubleKind::Quarantined && d.event == Some(conflict))
    );
}

#[test]
fn cyclic_stand_in_falls_back_to_empty_deps_while_missing_dep_stays_pending() {
    let r1 = rep("11111111");
    let r2 = rep("22222222");
    let s = ev_id(1_700_000_001_000, 10);
    let d = ev_id(1_700_000_001_100, 11);
    let s1 = encode_board_event(&BoardEvent {
        id: s,
        replica: r1,
        deps: vec![d],
        actor: ActorMeta::named("georg"),
        op: BoardOp::Checkpoint,
    })
    .unwrap();
    let s2 = encode_board_event(&BoardEvent {
        id: s,
        replica: r2,
        deps: vec![d],
        actor: ActorMeta::named("anna"),
        op: BoardOp::Checkpoint,
    })
    .unwrap();
    let d_line = encode_board_event(&BoardEvent {
        id: d,
        replica: r1,
        deps: vec![s],
        actor: ActorMeta::named("georg"),
        op: BoardOp::Checkpoint,
    })
    .unwrap();
    let mut j_cyc = BoardJournal::new();
    let mut c1 = s1;
    c1.extend_from_slice(&d_line);
    j_cyc.add_segment(&c1, r1, "c1");
    j_cyc.add_segment(&s2, r2, "c2");
    let p_cyc = j_cyc.replay();
    assert!(p_cyc.pending().is_empty());
    assert_eq!(p_cyc.ancestry().get(s).unwrap().deps.as_ref(), &[]);
    assert!(p_cyc.ancestry().reaches(d, s));

    // Stand-in whose intersection includes a genuinely missing dep remains pending.
    let missing = ev_id(1_700_000_001_000, 999);
    let sm = ev_id(1_700_000_001_200, 12);
    let m1 = encode_board_event(&BoardEvent {
        id: sm,
        replica: r1,
        deps: vec![missing],
        actor: ActorMeta::named("georg"),
        op: BoardOp::Checkpoint,
    })
    .unwrap();
    let m2 = encode_board_event(&BoardEvent {
        id: sm,
        replica: r2,
        deps: vec![missing],
        actor: ActorMeta::named("anna"),
        op: BoardOp::Checkpoint,
    })
    .unwrap();
    let mut j_miss = BoardJournal::new();
    j_miss.add_segment(&m1, r1, "m1");
    j_miss.add_segment(&m2, r2, "m2");
    let p_miss = j_miss.replay();
    assert_eq!(p_miss.pending(), &[sm]);
}

#[test]
fn flaw_placement_unknown_kind_and_degraded_message_await_preserve_forward_compat() {
    let r = rep("aaaaaaaa");
    let t = ev_id(1_700_000_000_000, 1);
    let future_v3 = ev_id(1_700_000_000_100, 2);
    let unknown_op = ev_id(1_700_000_000_200, 3);
    let degraded_msg = ev_id(1_700_000_000_300, 4);
    let bad_reply_to = ev_id(1_700_000_000_400, 5);
    let after = ev_id(1_700_000_000_500, 6);

    let mut seg = encode_board_event(&open_ev(
        t,
        (r, "georg"),
        vec![],
        "general",
        "custom kind thread",
        "incident-p0",
        &[],
    ))
    .unwrap();
    seg.extend_from_slice(
        format!(
            "{{\"v\":3,\"id\":\"{future_v3}\",\"replica\":\"aaaaaaaa\",\"deps\":[\"{t}\"],\"actor\":{{\"name\":\"georg\"}},\"op\":\"future_thing\",\"target\":\"{t}\",\"data\":{{}}}}\n"
        )
        .as_bytes(),
    );
    seg.extend_from_slice(
        format!(
            "{{\"v\":2,\"id\":\"{unknown_op}\",\"replica\":\"aaaaaaaa\",\"deps\":[\"{future_v3}\"],\"actor\":{{\"name\":\"georg\"}},\"op\":\"message_edit\",\"target\":\"{t}\",\"data\":{{\"body\":\"edited\"}}}}\n"
        )
        .as_bytes(),
    );
    seg.extend_from_slice(
        format!(
            "{{\"v\":2,\"id\":\"{degraded_msg}\",\"replica\":\"aaaaaaaa\",\"deps\":[\"{unknown_op}\"],\"actor\":{{\"name\":\"anna\"}},\"op\":\"message_add\",\"target\":\"{t}\",\"data\":{{\"body\":\"still visible @georg\",\"await_add\":[\"georg\"],\"await_future\":true}}}}\n"
        )
        .as_bytes(),
    );
    seg.extend_from_slice(
        &encode_board_event(&msg_ev(
            bad_reply_to,
            (r, "anna"),
            vec![degraded_msg],
            t,
            "bad reply_to",
            Some(unknown_op),
            MessageAwaitDelta::default(),
        ))
        .unwrap(),
    );
    seg.extend_from_slice(
        &encode_board_event(&msg_ev(
            after,
            (r, "georg"),
            vec![bad_reply_to],
            t,
            "downstream alive",
            Some(degraded_msg),
            MessageAwaitDelta::default(),
        ))
        .unwrap(),
    );

    let mut journal = BoardJournal::new();
    journal.add_segment(&seg, r, "seg");
    let proj = journal.replay();

    assert!(proj.pending().is_empty());
    assert!(proj.chain_breaks().is_empty());
    assert_eq!(proj.thread(t).unwrap().kind(), "incident-p0");
    assert_eq!(proj.thread(t).unwrap().kind_rank(), 4);
    assert_eq!(
        proj.ancestry().get(future_v3).unwrap().kind,
        PlacedKind::Flaw { target: Some(t) }
    );
    assert_eq!(
        proj.ancestry().get(unknown_op).unwrap().kind,
        PlacedKind::Flaw { target: Some(t) }
    );
    assert_eq!(
        proj.ancestry().get(bad_reply_to).unwrap().kind,
        PlacedKind::Flaw { target: Some(t) }
    );
    assert!(proj.message(bad_reply_to).is_none());
    assert_eq!(
        proj.message(degraded_msg).unwrap().body,
        "still visible @georg"
    );
    assert_eq!(proj.message(degraded_msg).unwrap().mentions, vec!["georg"]);
    assert!(proj.thread(t).unwrap().awaiting.is_empty());
    assert_eq!(proj.message(after).unwrap().body, "downstream alive");
}

#[test]
fn clock_skew_diamond_registers_are_invariant_across_all_topological_orders() {
    let r1 = rep("11111111");
    let r2 = rep("22222222");
    let root = ev_id(1_700_000_000_000, 1);
    let c = ev_id(1_700_000_020_000, 20);
    let a = ev_id(1_700_000_010_000, 10);
    let b = ev_id(1_700_000_015_000, 15);
    let d = ev_id(1_700_000_005_000, 5);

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
    let r1 = rep("11111111");
    let r2 = rep("22222222");
    let t_a = ev_id(1_700_000_000_000, 1);
    let m1 = ev_id(1_700_000_050_000, 50);
    let t_b = ev_id(1_700_000_060_000, 60);
    let cp = ev_id(1_700_000_070_000, 70);
    let m2 = ev_id(1_700_000_010_000, 10);
    let m3 = ev_id(1_700_000_020_000, 20);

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
fn broken_chains_stay_o_n_memory_and_foreign_breaks_are_applied_and_diagnosed() {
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
    assert!(proj.ancestry().positions.is_empty());
    assert!(proj.has_chain_break(r));
    assert_eq!(proj.chain_breaks()[&r].len(), 3_199);
    assert!(proj.causes_for(r).has_chain_break);
    assert!(proj.causes_for(r).predecessor_placed);
}

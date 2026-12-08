use super::super::graph::{build_relay_graph, compute_dag_metrics_with_cap};
use super::*;

#[test]
fn striped_reach_handles_source_only_fan_in_roots_accurately() {
    let mut b = Builder::new();
    let target_a = b.create("ex-ta", "task", 1);
    let target_b = b.create("ex-tb", "task", 1);
    let downstream = b.create("ex-down", "task", 0);
    b.blocks(&downstream, &target_a);
    b.blocks(&downstream, &target_b);

    let mut first_root = None;
    for idx in 0..40 {
        let root = b.create(&format!("ex-src-{idx:02}"), "task", 2);
        b.blocks(&target_a, &root);
        b.blocks(&target_b, &root);
        if idx == 0 {
            first_root = Some(root);
        }
    }
    let first_root = first_root.expect("first source created");
    let upstream = b.create("ex-up", "task", 1);
    b.blocks(&first_root, &upstream);

    let st = b.build();
    let graph = build_relay_graph(&st);
    let exact = compute_dag_metrics_with_cap(&graph.active, &graph.edges, usize::MAX);
    let fallback = compute_dag_metrics_with_cap(&graph.active, &graph.edges, 0);
    let exact_counts = exact.unblocks_transitive.expect("bitset active");
    let reach = fallback.fallback.expect("fallback active");

    let upstream_idx = graph
        .active
        .iter()
        .position(|issue| issue.key() == "ex-up")
        .expect("upstream present");
    let first_idx = graph
        .active
        .iter()
        .position(|issue| issue.key() == "ex-src-00")
        .expect("first source present");
    assert_eq!(
        exact_counts[upstream_idx],
        exact_counts[first_idx] + 1,
        "upstream must reach ex-src-00 and its downstream targets"
    );

    let all_nodes: Vec<usize> = (0..graph.active.len()).collect();
    let batched = reach.counts_for_nodes(&all_nodes);
    for idx in 0..graph.active.len() {
        assert_eq!(
            batched.get(&idx).copied(),
            Some(exact_counts[idx]),
            "fan-in mismatch for {}",
            graph.active[idx].key()
        );
    }
}

#[test]
fn cyclic_open_epics_share_scc_progress_and_batched_closed_epics_match_direct() {
    let mut b = Builder::new();
    let e0 = b.create("ex-ce0", "epic", 1);
    let e1 = b.create("ex-ce1", "epic", 1);
    let e2 = b.create("ex-ce2", "epic", 1);
    let leaf_done = b.create("ex-ld", "task", 2);
    let leaf_open = b.create("ex-lo", "task", 2);
    b.parent(&e1, &e0);
    b.parent(&e2, &e1);
    b.parent(&e0, &e2);
    b.parent(&leaf_done, &e1);
    b.parent(&leaf_open, &e2);
    b.close(&leaf_done);

    let c0 = b.create("ex-cl0", "epic", 1);
    let c1 = b.create("ex-cl1", "epic", 1);
    let c2 = b.create("ex-cl2", "epic", 1);
    let open_leaf = b.create("ex-col", "task", 2);
    let done_leaf = b.create("ex-cdl", "task", 2);
    b.parent(&c1, &c0);
    b.parent(&c2, &c1);
    b.parent(&open_leaf, &c2);
    b.parent(&done_leaf, &c2);
    b.close(&done_leaf);
    b.close(&c0);
    b.close(&c1);
    b.close(&c2);

    let st = b.build();
    let lev = st.leverage();
    let readiness = st.readiness();
    for key in ["ex-ce0", "ex-ce1", "ex-ce2"] {
        let uid = st.resolve(key).unwrap().uid();
        let batched = lev
            .epics()
            .iter()
            .find(|epic| epic.uid == uid)
            .expect("cyclic open epic present");
        let direct = st.epic_progress_of(uid, &readiness).unwrap();
        assert_eq!(
            (batched.done, batched.total, batched.ready, batched.held),
            (direct.done, direct.total, direct.ready, direct.held),
            "cyclic epic mismatch for {key}"
        );
    }

    let closed_uids: Vec<EventId> = ["ex-cl0", "ex-cl1", "ex-cl2"]
        .into_iter()
        .map(|key| st.resolve(key).unwrap().uid())
        .collect();
    let batched_closed = st.epic_progress_for(&closed_uids, &readiness);
    assert_eq!(batched_closed.len(), 3);
    for prog in batched_closed {
        let direct = st.epic_progress_of(prog.uid, &readiness).unwrap();
        assert_eq!(
            (
                prog.done,
                prog.total,
                prog.ready,
                prog.held,
                prog.closed,
                prog.ready_to_close(),
            ),
            (
                direct.done,
                direct.total,
                direct.ready,
                direct.held,
                direct.closed,
                direct.ready_to_close(),
            ),
            "closed epic batch mismatch for {}",
            prog.id
        );
    }
}

#[test]
fn diamond_chain_epics_with_chords_match_direct_epic_progress() {
    let mut b = Builder::new();
    let mut nodes = Vec::new();
    for idx in 0..=8 {
        nodes.push(b.create(&format!("ex-d{idx:02}"), "epic", 1));
    }
    for idx in 0..8 {
        let left = b.create(&format!("ex-l{idx:02}"), "task", 2);
        let right = b.create(&format!("ex-r{idx:02}"), "task", 2);
        let side = b.create(&format!("ex-s{idx:02}"), "task", 2);
        b.parent(&left, &nodes[idx]);
        b.parent(&right, &nodes[idx]);
        b.parent(&side, &left);
        b.parent(&nodes[idx + 1], &left);
        b.parent(&nodes[idx + 1], &right);
        if idx % 2 == 0 {
            b.close(&side);
        }
        if idx % 3 == 0 {
            b.close(&right);
        }
    }
    b.parent(&nodes[1], &nodes[0]);
    let leaf = b.create("ex-dleaf", "task", 2);
    b.parent(&leaf, &nodes[8]);
    b.close(&leaf);

    let st = b.build();
    let lev = st.leverage();
    let readiness = st.readiness();
    assert_eq!(lev.epics().len(), 9);
    for epic in lev.epics() {
        let direct = st.epic_progress_of(epic.uid, &readiness).unwrap();
        assert_eq!(
            (
                epic.done,
                epic.total,
                epic.ready,
                epic.held,
                epic.ready_to_close(),
            ),
            (
                direct.done,
                direct.total,
                direct.ready,
                direct.held,
                direct.ready_to_close(),
            ),
            "diamond-chain epic progress mismatch for {}",
            epic.id
        );
    }
}

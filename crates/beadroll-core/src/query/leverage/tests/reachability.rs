use super::super::graph::build_relay_graph;
use super::*;

#[test]
fn condensed_reach_matches_exact_bitset_across_fanout_chains_and_cycles() {
    let mut b = Builder::new();
    let mut keys = Vec::new();
    let stage = b.create("ex-stage", "task", 1);
    keys.push(stage.clone());

    let mut roots = Vec::new();
    for idx in 0..8 {
        let key = format!("ex-pre-{idx}");
        let uid = b.create(&key, "task", 1);
        b.blocks(&stage, &uid);
        roots.push(uid);
        keys.push(key);
    }

    let chain_head = b.create("ex-ch-0", "task", 1);
    b.blocks(&chain_head, &stage);
    let mut prev = chain_head;
    for idx in 1..6 {
        let key = format!("ex-ch-{idx}");
        let cur = b.create(&key, "task", 1);
        b.blocks(&cur, &prev);
        prev = cur;
    }

    let cyc_a = b.create("ex-cyc-a", "task", 1);
    let cyc_b = b.create("ex-cyc-b", "task", 1);
    b.blocks(&cyc_a, &stage);
    b.blocks(&cyc_b, &cyc_a);
    b.blocks(&cyc_a, &cyc_b);

    let fan_sink = b.create("ex-sink", "task", 0);
    b.blocks(&fan_sink, &prev);
    b.blocks(&fan_sink, &cyc_b);
    for idx in 0..70 {
        let key = format!("ex-leaf-{idx}");
        let leaf = b.create(&key, "task", 2);
        b.blocks(&leaf, &stage);
        if idx % 2 == 0 {
            b.blocks(&fan_sink, &leaf);
        }
    }

    let st = b.build();
    let graph = build_relay_graph(&st);
    let exact_counts = oracle_transitive_counts(graph.active.len(), &graph.edges);
    let readiness = st.readiness();
    let lev = st.leverage_with(&readiness);
    let batched = lev.metrics_for(&graph.active);
    for (idx, issue) in graph.active.iter().enumerate() {
        assert_eq!(
            batched.get(&issue.uid()).map(|m| m.unblocks_transitive),
            Some(exact_counts[idx]),
            "batched mismatch for {}",
            issue.key()
        );
        assert_eq!(
            lev.of(issue).unblocks_transitive,
            exact_counts[idx],
            "single mismatch for {}",
            issue.key()
        );
    }
}

#[test]
fn condensed_reach_deduplicates_chain_into_fork_and_epic_spine_reuses_diamond() {
    let mut b = Builder::new();
    let sink = b.create("ex-sink", "task", 0);
    let fork_a = b.create("ex-fa", "task", 1);
    let fork_b = b.create("ex-fb", "task", 1);
    let fork = b.create("ex-fork", "task", 1);
    b.blocks(&sink, &fork_a);
    b.blocks(&sink, &fork_b);
    b.blocks(&fork_a, &fork);
    b.blocks(&fork_b, &fork);

    let mut prev = fork;
    for idx in 0..80 {
        let key = format!("ex-c-{idx}");
        let cur = b.create(&key, "task", 2);
        b.blocks(&prev, &cur);
        prev = cur;
    }

    let d_bot = b.create("ex-db", "task", 2);
    b.close(&d_bot);
    let d_left = b.create("ex-dl", "task", 1);
    let d_right = b.create("ex-dr", "task", 2);
    b.close(&d_left);
    let d_top = b.create("ex-dt", "task", 1);
    b.parent(&d_bot, &d_left);
    b.parent(&d_bot, &d_right);
    b.parent(&d_left, &d_top);
    b.parent(&d_right, &d_top);

    let mut spine_parent = d_top;
    let mut epic_keys = Vec::new();
    for idx in 0..16 {
        let ekey = format!("ex-sp-{idx:02}");
        let epic = b.create(&ekey, "epic", 1);
        let side = b.create(&format!("ex-sd-{idx:02}"), "task", 2);
        if idx % 2 == 0 {
            b.close(&side);
        }
        b.parent(&spine_parent, &epic);
        b.parent(&side, &epic);
        epic_keys.push(ekey);
        spine_parent = epic;
    }

    let st = b.build();
    let graph = build_relay_graph(&st);
    let exact_counts = oracle_transitive_counts(graph.active.len(), &graph.edges);
    let readiness = st.readiness();
    let lev = st.leverage_with(&readiness);

    let forward: Vec<&crate::state::Issue> = graph.active.clone();
    let reverse: Vec<&crate::state::Issue> = graph.active.iter().copied().rev().collect();
    let interleaved: Vec<&crate::state::Issue> = (0..graph.active.len())
        .map(|idx| graph.active[(idx * 17) % graph.active.len()])
        .collect();
    for order in [forward, reverse, interleaved] {
        let batched = lev.metrics_for(&order);
        for (idx, issue) in graph.active.iter().enumerate() {
            assert_eq!(
                batched.get(&issue.uid()).map(|m| m.unblocks_transitive),
                Some(exact_counts[idx]),
                "chain-to-fork mismatch for {}",
                issue.key()
            );
        }
    }

    let epics = st.epic_progress(&readiness, None);
    assert_eq!(epics.len(), epic_keys.len());
    for epic in &epics {
        let direct = st
            .epic_progress_for(&[epic.uid], &readiness)
            .into_iter()
            .next()
            .unwrap();
        assert_eq!(epic, &direct, "spine tally mismatch for {}", epic.id);
    }

    let mut items: Vec<_> = st.issues().filter(|i| !st.is_done(i)).collect();
    let metrics = lev.sort_with_metrics(&mut items, SortOrder::Leverage);
    for issue in &items {
        assert_eq!(metrics.get(&issue.uid()), Some(&lev.of(issue)));
        assert_eq!(
            lev.effective_priority(issue),
            lev.of(issue).effective_priority
        );
    }
}

#[test]
fn condensed_reach_partitions_disconnected_forks_and_blocking_dependents_index_matches() {
    let mut b = Builder::new();
    let mut fork_roots = Vec::new();
    for idx in 0..12 {
        let root = b.create(&format!("ex-fr-{idx:02}"), "task", 1);
        let left = b.create(&format!("ex-fl-{idx:02}"), "task", 2);
        let right = b.create(&format!("ex-frr-{idx:02}"), "task", 2);
        b.blocks(&left, &root);
        b.blocks(&right, &root);
        fork_roots.push(root);
    }

    let hub = b.create("ex-hub", "task", 1);
    let dl = b.create("ex-dl", "task", 1);
    let dr = b.create("ex-dr", "task", 1);
    let sink = b.create("ex-sink", "task", 0);
    b.blocks(&dl, &hub);
    b.blocks(&dr, &hub);
    b.blocks(&sink, &dl);
    b.blocks(&sink, &dr);
    for idx in 0..4 {
        let r = b.create(&format!("ex-sr-{idx}"), "task", 2);
        b.blocks(&hub, &r);
        let side = b.create(&format!("ex-ss-{idx}"), "task", 2);
        b.blocks(&side, &r);
    }

    let st = b.build();
    let hub_uid = st.resolve("ex-hub").unwrap().uid();
    let mut hub_deps: Vec<&str> = st
        .blocking_dependents(hub_uid)
        .iter()
        .filter_map(|uid| st.issue(*uid).map(crate::state::Issue::key))
        .collect();
    hub_deps.sort_unstable();
    assert_eq!(hub_deps, ["ex-dl", "ex-dr"]);
    assert!(
        st.blocking_dependents(st.resolve("ex-sink").unwrap().uid())
            .is_empty()
    );

    let graph = build_relay_graph(&st);
    let exact_counts = oracle_transitive_counts(graph.active.len(), &graph.edges);
    let readiness = st.readiness();
    let lev = st.leverage_with(&readiness);
    let batched = lev.metrics_for(&graph.active);
    for (idx, issue) in graph.active.iter().enumerate() {
        assert_eq!(
            batched.get(&issue.uid()).map(|m| m.unblocks_transitive),
            Some(exact_counts[idx]),
            "component partition mismatch for {}",
            issue.key()
        );
    }
    let _ = fork_roots;
}

#[test]
fn epics_sharing_sole_child_chain_match_direct_epic_progress() {
    let mut b = Builder::new();
    let shared = b.create("ex-shared", "task", 1);
    let mut prev = shared.clone();
    let mut chain = Vec::new();
    for idx in 0..8 {
        let task = b.create(&format!("ex-ch-{idx:02}"), "task", 2);
        b.parent(&task, &prev);
        chain.push(task.clone());
        prev = task;
    }
    b.close(&chain[0]);
    b.close(&chain[7]);
    let gate = b.create("ex-gate", "task", 1);
    b.blocks(&chain[3], &gate);

    for idx in 0..8 {
        let epic = b.create(&format!("ex-se-{idx:02}"), "epic", 1);
        b.parent(&shared, &epic);
    }

    let d_hub = b.create("ex-dhub", "task", 1);
    let d_left = b.create("ex-dl", "task", 2);
    let d_right = b.create("ex-dr", "task", 2);
    let d_leaf = b.create("ex-dleaf", "task", 2);
    b.parent(&d_left, &d_hub);
    b.parent(&d_right, &d_hub);
    b.parent(&d_leaf, &d_left);
    b.parent(&d_leaf, &d_right);
    b.close(&d_leaf);
    for idx in 0..4 {
        let epic = b.create(&format!("ex-de-{idx:02}"), "epic", 2);
        b.parent(&d_hub, &epic);
    }

    let st = b.build();
    let readiness = st.readiness();
    let lev = st.leverage_with(&readiness);
    assert_eq!(lev.epics().len(), 12);
    for epic in lev.epics() {
        let direct = st
            .epic_progress_for(&[epic.uid], &readiness)
            .into_iter()
            .next()
            .expect("open epic progress exists");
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
            "batched epic progress mismatch for {}",
            epic.id
        );
    }
}

use std::collections::HashSet;

use super::CondensedDag;

fn naive_reach_weight(adj: &[Vec<usize>], start: usize, weights: &[usize]) -> usize {
    let mut seen = HashSet::from([start]);
    let mut stack = vec![start];
    let mut total = 0usize;
    while let Some(u) = stack.pop() {
        total += weights[u];
        for &v in &adj[u] {
            if seen.insert(v) {
                stack.push(v);
            }
        }
    }
    total
}

fn assert_dag_matches_oracle(adj: &[Vec<usize>], node_weights: &[usize]) {
    let dag = CondensedDag::from_adjacency(adj.len(), adj);
    for (scc, targets) in dag.edges().iter().enumerate() {
        for &child in targets {
            assert!(child < scc, "tarjan order violated: edge {scc} -> {child}");
        }
    }
    let scc_weights: Vec<usize> = dag
        .sccs()
        .iter()
        .map(|members| members.iter().map(|&n| node_weights[n]).sum())
        .collect();
    let all_queries: Vec<usize> = (0..adj.len()).map(|n| dag.assigned()[n]).collect();
    let counts = dag.reachable_counts(&all_queries, &scc_weights);
    let sums = dag.reachable_sums(&all_queries, &scc_weights, |&w| w == 0, |acc, v| *acc += v);
    for node in 0..adj.len() {
        let expected = naive_reach_weight(adj, node, node_weights);
        assert_eq!(
            counts[node], expected,
            "reachable_counts mismatch at {node}"
        );
        assert_eq!(sums[node], expected, "reachable_sums mismatch at {node}");
        let single = dag.reachable_counts(&[dag.assigned()[node]], &scc_weights);
        assert_eq!(single, [expected], "single-query mismatch at {node}");
    }
}

#[test]
fn trees_forests_and_sole_spines_match_oracle() {
    let mut adj = vec![Vec::new(); 16];
    adj[0] = vec![1, 2];
    adj[1] = vec![3, 4];
    adj[2] = vec![5];
    adj[5] = vec![6];
    adj[6] = vec![7];
    adj[8] = vec![9];
    adj[9] = vec![10];
    adj[10] = vec![11];
    adj[12] = vec![13, 14, 15];
    let weights = vec![1; 16];
    assert_dag_matches_oracle(&adj, &weights);
}

#[test]
fn disconnected_forks_and_source_fan_in_match_oracle() {
    let mut adj = Vec::new();
    for _ in 0..80 {
        let root = adj.len();
        adj.push(vec![root + 1, root + 2]);
        adj.push(Vec::new());
        adj.push(Vec::new());
    }
    let ta = adj.len();
    adj.push(Vec::new());
    let tb = adj.len();
    adj.push(Vec::new());
    let sink = adj.len();
    adj.push(Vec::new());
    adj[ta].push(sink);
    adj[tb].push(sink);
    let first_src = adj.len();
    for _ in 0..40 {
        adj.push(vec![ta, tb]);
    }
    adj.push(vec![first_src]);
    let weights = vec![1; adj.len()];
    assert_dag_matches_oracle(&adj, &weights);
}

#[test]
fn cycles_self_loops_and_source_sccs_are_exact() {
    let mut adj = vec![Vec::new(); 10];
    adj[0] = vec![1];
    adj[1] = vec![2, 3];
    adj[2] = vec![0];
    adj[3] = vec![4];
    adj[4] = vec![3, 5];
    adj[5] = vec![5];
    adj[6] = vec![7];
    adj[7] = vec![6, 8];
    adj[8] = vec![9];
    let weights = vec![1, 2, 0, 1, 3, 1, 1, 1, 2, 1];
    assert_dag_matches_oracle(&adj, &weights);

    let dag = CondensedDag::from_adjacency(adj.len(), &adj);
    let mut source_members: Vec<Vec<usize>> = dag
        .source_sccs()
        .map(|scc| {
            let mut members = dag.sccs()[scc].clone();
            members.sort_unstable();
            members
        })
        .collect();
    source_members.sort();
    assert_eq!(source_members, vec![vec![0, 1, 2], vec![6, 7]]);
}

#[test]
fn two_wide_diamond_ladder_matches_oracle_for_counts_and_tuple_sums() {
    let layers = 80usize;
    let count = layers * 2;
    let mut adj = vec![Vec::new(); count];
    for layer in 0..(layers - 1) {
        let l = layer * 2;
        let r = l + 1;
        let nl = (layer + 1) * 2;
        let nr = nl + 1;
        adj[l].push(nl);
        adj[l].push(nr);
        adj[r].push(nl);
        adj[r].push(nr);
        if layer + 2 < layers {
            adj[l].push((layer + 2) * 2);
        }
    }
    let weights: Vec<usize> = (0..count).map(|i| usize::from(i % 3 != 0)).collect();
    assert_dag_matches_oracle(&adj, &weights);

    let dag = CondensedDag::from_adjacency(count, &adj);
    let pair_weights: Vec<(usize, usize)> = dag
        .sccs()
        .iter()
        .map(|members| {
            members.iter().fold((0usize, 0usize), |acc, &n| {
                (acc.0 + usize::from(n % 2 == 0), acc.1 + 1)
            })
        })
        .collect();
    let queries: Vec<usize> = (0..count).map(|n| dag.assigned()[n]).collect();
    let got = dag.reachable_sums(
        &queries,
        &pair_weights,
        |&(a, b)| a == 0 && b == 0,
        |acc, v| {
            acc.0 += v.0;
            acc.1 += v.1;
        },
    );
    for layer in 0..layers {
        let remaining_layers = layers - layer - 1;
        let expected_total = 1 + remaining_layers * 2;
        let expected_even = usize::from(true) + remaining_layers;
        assert_eq!(got[layer * 2], (expected_even, expected_total));
        assert_eq!(got[layer * 2 + 1], (remaining_layers, expected_total));
    }
}

#[test]
fn large_graph_above_stripe_cap_matches_exact_counts() {
    let ladder_layers = 1200usize;
    let chain_len = 2200usize;
    let total = ladder_layers * 2 + chain_len;
    assert!(total > 4096);
    let mut adj = vec![Vec::new(); total];
    for layer in 0..(ladder_layers - 1) {
        let l = layer * 2;
        let r = l + 1;
        let nl = (layer + 1) * 2;
        let nr = nl + 1;
        adj[l].push(nl);
        adj[l].push(nr);
        adj[r].push(nl);
        adj[r].push(nr);
    }
    let chain_start = ladder_layers * 2;
    adj[chain_start - 2].push(chain_start);
    adj[chain_start - 1].push(chain_start);
    for idx in 0..(chain_len - 1) {
        adj[chain_start + idx].push(chain_start + idx + 1);
    }
    let dag = CondensedDag::from_adjacency(total, &adj);
    let scc_weights: Vec<usize> = dag.sccs().iter().map(Vec::len).collect();
    let queries: Vec<usize> = (0..total).map(|n| dag.assigned()[n]).collect();
    let counts = dag.reachable_counts(&queries, &scc_weights);
    for layer in 0..ladder_layers {
        let expected = 1 + (ladder_layers - layer - 1) * 2 + chain_len;
        assert_eq!(counts[layer * 2], expected);
        assert_eq!(counts[layer * 2 + 1], expected);
    }
    for idx in 0..chain_len {
        assert_eq!(counts[chain_start + idx], chain_len - idx);
    }
    assert!(dag.reachable_counts(&[], &scc_weights).is_empty());
    assert_eq!(dag.reachable_counts(&[usize::MAX], &scc_weights), [0]);
}

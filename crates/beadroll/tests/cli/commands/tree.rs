use std::collections::BTreeMap;

use beadroll_test_support::events::Event;
use beadroll_test_support::{Json, Machine, git, json, json_ids};

use super::fixtures::{machine, progress_of, write_segment};

fn tree_with_cycles(machine: &Machine, replica: &str, edges: &[(&str, &str)]) -> Json {
    let mut uids = BTreeMap::new();
    for &(child, parent) in edges {
        for key in [child, parent] {
            uids.entry(key)
                .or_insert_with(|| machine.show(key)["uid"].as_str().unwrap().to_owned());
        }
    }
    let mut previous = None;
    let mut events = Vec::new();
    for (index, &(child, parent)) in edges.iter().enumerate() {
        let id = format!("01ff0000-0000-7000-8000-{:012x}", index + 1);
        let child = uids[child].as_str();
        let parent = uids[parent].as_str();
        let mut deps = Vec::from_iter(previous.as_deref());
        deps.extend([child, parent]);
        events.push(
            Event::new(&id, "dep_add")
                .replica(replica)
                .deps(&deps)
                .actor(json!({"agent": "codex"}))
                .issue(child)
                .data(json!({"to": parent, "type": "parent-child"}))
                .json(),
        );
        previous = Some(id);
    }
    write_segment(machine, replica, &events);
    machine.bead(["tree", "--all"]).unwrap()
}

fn assert_cycle_roots(tree: &Json, cycles: &[&[&str]]) {
    let roots = tree["roots"].as_array().unwrap();
    assert_eq!(roots.len(), cycles.len(), "{tree:?}");
    for cycle in cycles {
        assert!(
            roots
                .iter()
                .any(|root| cycle.contains(&root.as_str().unwrap())),
            "expected one root from {cycle:?} in {roots:?}"
        );
    }
}

fn assert_primary_progress(tree: &Json, key: &str, expected: (i64, i64)) {
    let nodes = tree["nodes"].as_array().unwrap();
    let node = nodes
        .iter()
        .find(|node| {
            node["id"].as_str() == Some(key)
                && node.get("shared").is_none()
                && node.get("cycle").is_none()
        })
        .unwrap_or_else(|| panic!("missing primary node {key} in {nodes:?}"));
    assert_eq!(progress_of(node), Some(expected), "{key}: {node:?}");
}

#[test]
fn tree_depth_zero_reuses_shared_sole_child_progress_across_roots() {
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "tree");
    let shared = m.create("Shared child");
    let mut prev = shared.clone();
    let mut chain = Vec::new();
    for idx in 0..4 {
        prev = m.create_with(&format!("Chain {idx}"), &["--parent", &prev]);
        chain.push(prev.clone());
    }
    m.bead(["close", &chain[0], "-r", "done"]).unwrap();

    let mut roots = Vec::new();
    for idx in 0..4 {
        let root = m.create(&format!("Root {idx}"));
        m.bead(["dep", "add", &shared, &root, "--type", "parent-child"])
            .unwrap();
        roots.push(root);
    }

    let shallow = m.bead(["tree", "--all", "--depth", "0"]).unwrap();
    for root in &roots {
        assert_primary_progress(&shallow, root, (1, 5));
    }
}

#[test]
fn tree_depth_zero_scopes_blockers_to_rooted_node() {
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "tree-root");
    let blocker = m.create("Direct blocker");
    let isolated = m.create("Isolated root");
    m.bead(["dep", "add", &isolated, &blocker]).unwrap();

    let rooted = m.bead(["tree", &isolated, "--depth", "0"]).unwrap();
    let rooted_nodes = rooted["nodes"].as_array().unwrap();
    assert_eq!(rooted_nodes.len(), 1, "{rooted:?}");
    assert_eq!(rooted_nodes[0]["id"].as_str(), Some(isolated.as_str()));
    assert_eq!(rooted_nodes[0]["blocked"].as_bool(), Some(true));
    let blockers: Vec<&str> = rooted_nodes[0]["blocked_by"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Json::as_str)
        .collect();
    assert_eq!(blockers, [blocker.as_str()]);
}

#[test]
fn human_tree_shows_external_epic_blockers_and_omits_direct_children() {
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "tree-epic");
    let epic = m.create_with("Blocked epic", &["-t", "epic"]);
    let done_child = m.create_with("Done epic child", &["--parent", &epic]);
    let open_child = m.create_with("Open epic child", &["--parent", &epic]);
    let ext_blocker = m.create("External prerequisite");
    m.bead(["close", &done_child, "-r", "done"]).unwrap();
    m.bead(["dep", "add", &epic, &ext_blocker]).unwrap();

    let human_tree = m.cmd(["tree", &epic, "--all"]).run();
    human_tree.assert_ok();
    let epic_line = human_tree
        .stdout
        .lines()
        .find(|line| line.contains(&epic))
        .expect("epic line present in human tree");
    assert!(
        epic_line.contains(&ext_blocker),
        "human tree must show external blocker on epic: {epic_line}"
    );
    assert!(
        !epic_line.contains(&open_child),
        "human tree must omit direct child blockers already counted in epic progress: {epic_line}"
    );

    let depth_zero = m.cmd(["tree", &epic, "--depth", "0"]).run();
    depth_zero.assert_ok();
    let only_line = depth_zero
        .stdout
        .lines()
        .find(|line| line.contains(&epic))
        .expect("epic line present at depth 0");
    assert!(
        only_line.contains(&ext_blocker) && !only_line.contains(&open_child),
        "depth-0 human tree must still show external blocker and omit child blockers: {only_line}"
    );
}

#[test]
fn tree_reexpands_shared_node_when_later_reached_at_shallower_depth() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let root = a.create_with("Root", &["-t", "epic", "-p", "1"]);
    let branch = a.create_with("Branch A", &["--parent", &root, "-p", "1"]);
    let shared = a.create_with("Shared X", &["--parent", &branch, "-p", "2"]);
    let mid = a.create_with("Mid Y", &["--parent", &shared, "-p", "2"]);
    let deep = a.create_with("Deep Z", &["--parent", &mid, "-p", "2"]);
    a.bead(["dep", "add", &shared, &root, "--type", "parent-child"]);

    let capped = a.bead(["tree", &root, "--depth", "3"]).unwrap();
    let ids = json_ids(&capped["nodes"]);
    assert!(
        ids.contains(&deep),
        "Z is depth 3 via root->X->Y->Z and must appear: {ids:?}"
    );
}

#[test]
fn tree_diamond_chain_reports_exact_primary_progress() {
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "diam");
    let d0 = m.create("Diamond 0");
    let l0 = m.create_with("Left 0", &["--parent", &d0]);
    let r0 = m.create_with("Right 0", &["--parent", &d0]);
    let d1 = m.create_with("Diamond 1", &["--parent", &l0]);
    m.bead(["dep", "add", &d1, &r0, "--type", "parent-child"])
        .unwrap();
    m.bead(["dep", "add", &d1, &d0, "--type", "parent-child"])
        .unwrap();
    let l1 = m.create_with("Left 1", &["--parent", &d1]);
    let r1 = m.create_with("Right 1", &["--parent", &d1]);
    let d2 = m.create_with("Diamond 2", &["--parent", &l1]);
    m.bead(["dep", "add", &d2, &r1, "--type", "parent-child"])
        .unwrap();
    m.bead(["close", &r0, &d2, "-r", "done"]).unwrap();

    let tree = m.bead(["tree", &d0, "--all"]).unwrap();
    for (key, expected) in [
        (&d0, (2, 6)),
        (&l0, (1, 4)),
        (&r0, (1, 4)),
        (&d1, (1, 3)),
        (&l1, (1, 1)),
        (&r1, (1, 1)),
    ] {
        assert_primary_progress(&tree, key, expected);
    }
}

#[test]
fn tree_connected_cycles_pick_only_upstream_source_scc_as_root() {
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "cycles");
    let cyc_a = m.create_with("Upstream A", &["-p", "2"]);
    let cyc_b = m.create_with("Upstream B", &["-p", "2"]);
    let cyc_c = m.create_with("Downstream C", &["-p", "0"]);
    let cyc_d = m.create_with("Downstream D", &["-p", "0"]);
    let cycle_tree = tree_with_cycles(
        &m,
        "e1e2e3e4",
        &[
            (&cyc_b, &cyc_a),
            (&cyc_a, &cyc_b),
            (&cyc_d, &cyc_c),
            (&cyc_c, &cyc_d),
            (&cyc_c, &cyc_a),
        ],
    );
    assert_cycle_roots(&cycle_tree, &[&[&cyc_a, &cyc_b]]);
}

#[test]
fn tree_independent_parent_cycles_with_leaves_keep_both_roots_and_progress() {
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "cyc");
    let a1 = m.create_with("Cycle 1 A", &["-p", "1"]);
    let a2 = m.create_with("Cycle 1 B", &["-p", "1"]);
    let leaf1 = m.create_with("Cycle 1 leaf", &["-p", "2"]);
    let b1 = m.create_with("Cycle 2 A", &["-p", "1"]);
    let b2 = m.create_with("Cycle 2 B", &["-p", "1"]);
    let b3 = m.create_with("Cycle 2 C", &["-p", "1"]);
    let leaf2 = m.create_with("Cycle 2 leaf", &["-p", "2"]);
    m.bead(["close", &leaf1, "-r", "done"]).unwrap();
    m.bead(["close", &b2, "-r", "done"]).unwrap();

    let tree = tree_with_cycles(
        &m,
        "c1c2c3c4",
        &[
            (&a2, &a1),
            (&a1, &a2),
            (&leaf1, &a2),
            (&b2, &b1),
            (&b3, &b2),
            (&b1, &b3),
            (&leaf2, &b3),
        ],
    );
    assert_cycle_roots(&tree, &[&[&a1, &a2], &[&b1, &b2, &b3]]);
    for (key, expected) in [
        (&a1, (1, 2)),
        (&a2, (1, 2)),
        (&b1, (1, 3)),
        (&b2, (0, 3)),
        (&b3, (1, 3)),
    ] {
        assert_primary_progress(&tree, key, expected);
    }
}

#[test]
fn rooted_and_unscoped_tree_keep_open_descendants_under_closed_parent() {
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "bridge");
    let epic = m.create_with("Root epic", &["-t", "epic"]);
    let closed_parent = m.create_with("Closed phase", &["--parent", &epic]);
    let open_child = m.create_with("Open follow-up", &["--parent", &closed_parent]);
    let closed_done_parent = m.create_with("Finished phase", &["--parent", &epic]);
    let closed_leaf = m.create_with("Finished leaf", &["--parent", &closed_done_parent]);
    m.bead(["close", &closed_parent, &closed_done_parent, &closed_leaf])
        .unwrap();

    for tree in [m.bead(["tree", &epic]).unwrap(), m.bead(["tree"]).unwrap()] {
        let nodes = tree["nodes"].as_array().unwrap();
        let ids = json_ids(&tree["nodes"]);
        assert_eq!(
            ids,
            [epic.as_str(), closed_parent.as_str(), open_child.as_str()],
            "closed bridge parent must connect open descendant while closed-only branch stays hidden: {tree:?}"
        );
        let child_node = nodes
            .iter()
            .find(|n| n["id"].as_str() == Some(open_child.as_str()))
            .unwrap();
        assert_eq!(child_node["parent"].as_str(), Some(closed_parent.as_str()));
        assert_eq!(child_node["depth"].as_i64(), Some(2));
    }
}

#[test]
fn tree_marks_shared_leaves_and_depth_capped_nodes_shared() {
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "shared");
    let root = m.create_with("Root", &["-t", "epic"]);
    let left = m.create_with("Left", &["--parent", &root, "-p", "1"]);
    let right = m.create_with("Right", &["--parent", &root, "-p", "2"]);
    let leaf = m.create_with("Shared leaf", &["--parent", &left]);
    m.bead(["dep", "add", &leaf, &right, "--type", "parent-child"])
        .unwrap();

    let full = m.bead(["tree", &root]).unwrap();
    let leaf_nodes: Vec<&Json> = full["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|n| n["id"].as_str() == Some(leaf.as_str()))
        .collect();
    assert_eq!(leaf_nodes.len(), 2, "{full:?}");
    assert!(leaf_nodes[0].get("shared").is_none(), "{leaf_nodes:?}");
    assert_eq!(leaf_nodes[1]["shared"], Json::Bool(true), "{leaf_nodes:?}");

    let _deep = m.create_with("Deep under shared", &["--parent", &leaf]);
    let capped = m.bead(["tree", &root, "--depth", "2"]).unwrap();
    let capped_nodes: Vec<&Json> = capped["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|n| n["id"].as_str() == Some(leaf.as_str()))
        .collect();
    assert_eq!(capped_nodes.len(), 2, "{capped:?}");
    assert!(capped_nodes[0].get("shared").is_none(), "{capped_nodes:?}");
    assert_eq!(
        capped_nodes[1]["shared"],
        Json::Bool(true),
        "{capped_nodes:?}"
    );
}

#[test]
fn tree_pairs_claim_owner_with_claim_branch_not_later_comment_branch() {
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "branch");
    let task = m.create("Branch attribution task");
    git(["checkout", "-b", "feature-a"], Some(m.checkout()));
    m.bead(["claim", &task, "--actor", "alice"]).unwrap();
    git(["checkout", "main"], Some(m.checkout()));
    m.bead(["comments", "add", &task, "review note", "--actor", "bob"])
        .unwrap();

    let tree = m.bead(["tree"]).unwrap();
    let node = &tree["nodes"][0];
    assert_eq!(node["claim_owner"].as_str(), Some("alice"), "{tree:?}");
    assert_eq!(node["branch"].as_str(), Some("feature-a"), "{tree:?}");
}

#[test]
fn tree_and_context_surface_competing_provisional_claims_separately() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let pred = a.create("Contested predecessor");
    let waiter = a.create("Waiting task");
    a.bead(["dep", "add", &waiter, &pred]).unwrap();
    a.bead(["sync"]).unwrap();
    b.bead(["sync"]).unwrap();

    a.bead(["claim", &pred, "--offline", "--actor", "alice"])
        .unwrap();
    b.bead(["claim", &pred, "--offline", "--actor", "bob"])
        .unwrap();
    crate::fixtures::exchange(&a, &b);

    let tree = a.bead(["tree"]).unwrap();
    let pred_node = tree["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["id"].as_str() == Some(pred.as_str()))
        .unwrap();
    assert!(
        pred_node.get("claim_owner").is_none(),
        "provisional claims must not masquerade as confirmed claim_owner: {pred_node:?}"
    );
    assert_eq!(
        pred_node["provisional_owners"],
        Json::Array(vec![Json::from("alice"), Json::from("bob")]),
        "{pred_node:?}"
    );
    let human_tree = a.cmd(["tree"]).run();
    human_tree.assert_ok();
    assert!(
        human_tree.stdout.contains("(provisional: alice, bob)"),
        "{}",
        human_tree.stdout
    );

    let ctx = a.bead(["context", &waiter]).unwrap();
    let pred_row = &ctx["predecessors"][0];
    assert!(pred_row.get("claim_owner").is_none(), "{pred_row:?}");
    assert_eq!(
        pred_row["provisional_owners"],
        Json::Array(vec![Json::from("alice"), Json::from("bob")]),
        "{pred_row:?}"
    );
    let human_ctx = a.cmd(["context", &waiter]).run();
    human_ctx.assert_ok();
    assert!(
        human_ctx.stdout.contains("(provisional: alice, bob)"),
        "{}",
        human_ctx.stdout
    );
}

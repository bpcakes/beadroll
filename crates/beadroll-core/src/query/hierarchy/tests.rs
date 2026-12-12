use std::collections::HashSet;

use crate::query::fixture::Builder;

use super::{NodeMarker, TreePosition, TreeScope};

#[test]
fn hierarchy_tree_handles_cycles_shared_subtrees_and_depth_reexpansion() {
    let mut b = Builder::new("hx");
    let root_a = b.create("hx-a", "epic", 0);
    let [mid, shared_branch] = b.tasks(["hx-mid", "hx-sh"], 1);
    let [leaf, done_leaf] = b.tasks(["hx-leaf", "hx-done"], 2);
    b.parent(&mid, &root_a);
    b.parent(&shared_branch, &mid);
    b.parent(&shared_branch, &root_a);
    b.parent(&leaf, &shared_branch);
    b.parent(&done_leaf, &shared_branch);
    b.close(&done_leaf);

    let cyc_a = b.create("hx-ca", "task", 2);
    let cyc_b = b.create("hx-cb", "task", 3);
    b.parent(&cyc_b, &cyc_a);
    b.parent(&cyc_a, &cyc_b);

    let st = b.build();
    let tree = st.hierarchy_tree(None, TreeScope::Open, Some(2));
    let root_keys: Vec<&str> = tree.roots.iter().map(|i| i.key()).collect();
    assert_eq!(root_keys, ["hx-a", "hx-ca"]);

    let sh_entries: Vec<_> = tree
        .entries
        .iter()
        .filter(|e| e.issue.key() == "hx-sh")
        .collect();
    assert_eq!(sh_entries.len(), 2);
    assert_eq!(sh_entries[0].depth, 2);
    assert_eq!(sh_entries[0].marker, NodeMarker::Normal);
    assert_eq!(sh_entries[1].depth, 1);
    assert_eq!(sh_entries[1].marker, NodeMarker::Normal);
    assert_eq!(
        (sh_entries[1].children_done, sh_entries[1].children_total),
        (1, 2)
    );

    let full = st.hierarchy_tree(None, TreeScope::Open, None);
    let full_sh: Vec<_> = full
        .entries
        .iter()
        .filter(|e| e.issue.key() == "hx-sh")
        .collect();
    assert_eq!(full_sh[0].marker, NodeMarker::Normal);
    assert_eq!(full_sh[1].marker, NodeMarker::Shared);

    let cyc_entries: Vec<_> = full
        .entries
        .iter()
        .filter(|e| matches!(e.issue.key(), "hx-ca" | "hx-cb"))
        .collect();
    assert_eq!(cyc_entries.len(), 3);
    assert_eq!(cyc_entries[0].position, TreePosition::Root);
    assert_eq!(cyc_entries[2].marker, NodeMarker::Cycle);
    assert_eq!(
        (cyc_entries[0].children_done, cyc_entries[0].children_total),
        (0, 1)
    );
}

#[test]
fn hierarchy_tree_progress_is_exact_on_two_wide_diamond_ladder() {
    let mut b = Builder::new("hx");
    let [last, _] = b.diamond_ladder("hx-", "task", 24);
    b.close(&last);
    let st = b.build();
    let tree = st.hierarchy_tree(None, TreeScope::All, None);
    for entry in &tree.entries {
        let direct = st.descendants(entry.issue.uid());
        let expected_done = direct
            .iter()
            .filter(|&&uid| st.issue(uid).is_some_and(|i| st.is_done(i)))
            .count();
        assert_eq!(
            (entry.children_done, entry.children_total),
            (expected_done, direct.len()),
            "progress mismatch for {}",
            entry.issue.key()
        );
    }
}

#[test]
fn issue_neighborhood_and_contested_descendants_cover_all_related_issues() {
    let mut b = Builder::new("hx");
    let epic = b.create("hx-ep", "epic", 0);
    let [gate, done_pred, target] = b.tasks(["hx-gate", "hx-done-p", "hx-target"], 1);
    let [sibling_mine, sibling_other, waiter] = b.tasks(["hx-sib-me", "hx-sib-ot", "hx-waiter"], 2);
    b.parent(&target, &epic);
    b.parent(&sibling_mine, &epic);
    b.parent(&sibling_other, &epic);
    b.blocks(&epic, &gate);
    b.blocks(&target, &done_pred);
    b.blocks(&waiter, &target);
    b.close(&done_pred);
    b.claim(&sibling_mine, "alice");
    b.claim(&sibling_other, "bob");

    let st = b.build();
    let issue = st.resolve("hx-target").unwrap();
    let nb = st.issue_neighborhood(issue);

    let anc_keys: Vec<&str> = nb.ancestors.iter().map(|i| i.key()).collect();
    assert_eq!(anc_keys, ["hx-ep"]);
    let pred_keys: Vec<&str> = nb.predecessors.iter().map(|i| i.key()).collect();
    assert_eq!(pred_keys, ["hx-done-p", "hx-gate"]);
    let dep_keys: Vec<&str> = nb.dependents_list().iter().map(|(i, _)| i.key()).collect();
    assert_eq!(dep_keys, ["hx-waiter"]);
    let sib_keys: Vec<&str> = nb.active_siblings.iter().map(|i| i.key()).collect();
    assert_eq!(sib_keys, ["hx-sib-me", "hx-sib-ot"]);

    let hydrated: HashSet<_> = nb.hydration_uids().into_iter().collect();
    for key in ["hx-target", "hx-ep", "hx-done-p", "hx-gate", "hx-waiter"] {
        assert!(hydrated.contains(&st.resolve(key).unwrap().uid()));
    }

    let contested_for_alice = st.contested_descendants(|owner| owner != "alice");
    assert!(contested_for_alice.contains(&st.resolve("hx-target").unwrap().uid()));
    assert!(contested_for_alice.contains(&st.resolve("hx-ep").unwrap().uid()));
    let contested_for_both = st.contested_descendants(|owner| owner != "alice" && owner != "bob");
    assert!(contested_for_both.is_empty());

    let chore = {
        let mut b2 = Builder::new("hx");
        let t = b2.create("hx-t", "task", 1);
        let e = b2.create("hx-e", "epic", 1);
        let c = b2.create("hx-c", "chore", 1);
        let d = b2.create("hx-d", "feature", 1);
        b2.close(&d);
        let _ = (t, e, c);
        b2.build()
    };
    assert!(chore.needs_acceptance_criteria(chore.resolve("hx-t").unwrap()));
    assert!(!chore.needs_acceptance_criteria(chore.resolve("hx-e").unwrap()));
    assert!(!chore.needs_acceptance_criteria(chore.resolve("hx-c").unwrap()));
    assert!(!chore.needs_acceptance_criteria(chore.resolve("hx-d").unwrap()));
}

fn primary_progress(tree: &super::HierarchyTree<'_>, key: &str) -> (usize, usize) {
    let entry = tree
        .entries
        .iter()
        .find(|e| e.issue.key() == key && e.marker == NodeMarker::Normal)
        .unwrap_or_else(|| panic!("missing primary node {key}"));
    (entry.children_done, entry.children_total)
}

#[test]
fn hierarchy_tree_reuses_shared_sole_child_progress_across_roots_at_depth_zero() {
    let mut b = Builder::new("hx");
    let shared = b.create("hx-shared", "task", 1);
    let mut prev = shared.clone();
    let mut chain = Vec::new();
    for idx in 0..4 {
        let next = b.create(&format!("hx-ch{idx}"), "task", 1);
        b.parent(&next, &prev);
        prev = next.clone();
        chain.push(next);
    }
    b.close(&chain[0]);

    let mut roots = Vec::new();
    for idx in 0..4 {
        let key = format!("hx-r{idx}");
        let root = b.create(&key, "task", 1);
        b.parent(&shared, &root);
        roots.push(key);
    }

    let st = b.build();
    let shallow = st.hierarchy_tree(None, TreeScope::All, Some(0));
    for root in &roots {
        assert_eq!(primary_progress(&shallow, root), (1, 5), "{root}");
    }
}

fn check_progress(b: &Builder, root: &str, expected: &[(&str, (usize, usize))]) {
    let st = b.build();
    let tree = st.hierarchy_tree(Some(st.resolve(root).unwrap().uid()), TreeScope::All, None);
    for &(key, counts) in expected {
        assert_eq!(primary_progress(&tree, key), counts, "{key}");
    }
}

#[test]
fn hierarchy_tree_progress_matches_diamond_chains_side_leaves_and_cross_edges() {
    let mut b = Builder::new("hx");
    let [d0, l0, r0, d1, l1, r1, d2] = b.tasks(
        [
            "hx-d0", "hx-l0", "hx-r0", "hx-d1", "hx-l1", "hx-r1", "hx-d2",
        ],
        1,
    );
    b.parent(&l0, &d0);
    b.parent(&r0, &d0);
    b.parent(&d1, &l0);
    b.parent(&d1, &r0);
    b.parent(&d1, &d0);
    b.parent(&l1, &d1);
    b.parent(&r1, &d1);
    b.parent(&d2, &l1);
    b.parent(&d2, &r1);
    b.close(&r0);
    b.close(&d2);
    check_progress(
        &b,
        "hx-d0",
        &[
            ("hx-d0", (2, 6)),
            ("hx-l0", (1, 4)),
            ("hx-r0", (1, 4)),
            ("hx-d1", (1, 3)),
            ("hx-l1", (1, 1)),
            ("hx-r1", (1, 1)),
        ],
    );

    let mut b2 = Builder::new("hx");
    let u0 = b2.create("hx-u0", "epic", 1);
    let [s0, u1, s1, u2, s2, d_top, dl, dr, d_bot] = b2.tasks(
        [
            "hx-s0", "hx-u1", "hx-s1", "hx-u2", "hx-s2", "hx-dt", "hx-dl", "hx-dr", "hx-db",
        ],
        1,
    );
    b2.parent(&s0, &u0);
    b2.parent(&u1, &u0);
    b2.parent(&s1, &u1);
    b2.parent(&u2, &u1);
    b2.parent(&s2, &u2);
    b2.parent(&d_top, &u2);
    b2.parent(&dl, &d_top);
    b2.parent(&dr, &d_top);
    b2.parent(&d_bot, &dl);
    b2.parent(&d_bot, &dr);
    b2.close(&s0);
    b2.close(&s2);
    b2.close(&dl);
    b2.close(&d_bot);
    check_progress(
        &b2,
        "hx-u0",
        &[
            ("hx-u0", (4, 9)),
            ("hx-u1", (3, 7)),
            ("hx-u2", (3, 5)),
            ("hx-dt", (2, 3)),
            ("hx-dl", (1, 1)),
            ("hx-dr", (1, 1)),
        ],
    );

    let mut b3 = Builder::new("hx");
    let top = b3.create("hx-top", "epic", 1);
    let [side, hub, left, right] = b3.tasks(["hx-side", "hx-hub", "hx-left", "hx-right"], 1);
    b3.parent(&side, &top);
    b3.parent(&hub, &top);
    b3.parent(&left, &hub);
    b3.parent(&right, &hub);
    b3.parent(&left, &right);
    b3.close(&side);
    b3.close(&left);
    check_progress(
        &b3,
        "hx-top",
        &[("hx-top", (2, 4)), ("hx-hub", (1, 2)), ("hx-right", (1, 1))],
    );
}

#[test]
fn hierarchy_tree_connected_cycles_pick_source_scc_and_independent_cycles_keep_progress() {
    let mut b = Builder::new("hx");
    let [ca, cb] = b.tasks(["hx-a", "hx-b"], 2);
    let [cc, cd] = b.tasks(["hx-c", "hx-d"], 0);
    b.parent(&cb, &ca);
    b.parent(&ca, &cb);
    b.parent(&cd, &cc);
    b.parent(&cc, &cd);
    b.parent(&cc, &ca);
    let st = b.build();
    let tree = st.hierarchy_tree(None, TreeScope::All, None);
    let roots: Vec<&str> = tree.roots.iter().map(|i| i.key()).collect();
    assert_eq!(roots.len(), 1, "{roots:?}");
    assert!(matches!(roots[0], "hx-a" | "hx-b"), "{roots:?}");

    let mut b2 = Builder::new("hx");
    let [a1, a2] = b2.tasks(["hx-a1", "hx-a2"], 1);
    let leaf1 = b2.create("hx-l1", "task", 2);
    let [b1, b2_node, b3] = b2.tasks(["hx-b1", "hx-b2", "hx-b3"], 1);
    let leaf2 = b2.create("hx-l2", "task", 2);
    b2.parent(&a2, &a1);
    b2.parent(&a1, &a2);
    b2.parent(&leaf1, &a2);
    b2.parent(&b2_node, &b1);
    b2.parent(&b3, &b2_node);
    b2.parent(&b1, &b3);
    b2.parent(&leaf2, &b3);
    b2.close(&leaf1);
    b2.close(&b2_node);
    let st2 = b2.build();
    let tree2 = st2.hierarchy_tree(None, TreeScope::All, None);
    let roots2: Vec<&str> = tree2.roots.iter().map(|i| i.key()).collect();
    assert_eq!(roots2.len(), 2, "{roots2:?}");
    assert!(roots2.iter().any(|&r| r == "hx-a1" || r == "hx-a2"));
    assert!(
        roots2
            .iter()
            .any(|&r| matches!(r, "hx-b1" | "hx-b2" | "hx-b3"))
    );
    for (key, expected) in [
        ("hx-a1", (1, 2)),
        ("hx-a2", (1, 2)),
        ("hx-b1", (1, 3)),
        ("hx-b2", (0, 3)),
        ("hx-b3", (1, 3)),
    ] {
        assert_eq!(primary_progress(&tree2, key), expected, "{key}");
    }
}

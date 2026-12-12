use std::collections::HashSet;

use crate::journal::Journal;
use crate::replay::replay;
use crate::state::State;

use super::{NodeMarker, TreePosition, TreeScope};

struct Builder {
    seq: u64,
    deps: Vec<String>,
    lines: Vec<String>,
}

impl Builder {
    fn new() -> Builder {
        let mut b = Builder {
            seq: 1,
            deps: Vec::new(),
            lines: Vec::new(),
        };
        b.push("init", None, r#"{"prefix":"hx"}"#);
        b
    }

    fn next_id(&mut self) -> String {
        let n = self.seq;
        self.seq += 1;
        format!("0191{:04x}-0000-7000-8000-{:012x}", n % 0x1_0000, n)
    }

    fn push(&mut self, op: &str, issue: Option<&str>, data: &str) -> String {
        let id = self.next_id();
        let deps: Vec<String> = self.deps.iter().map(|d| format!("\"{d}\"")).collect();
        let issue_field = match issue {
            Some(uid) => format!("\"{uid}\""),
            None if op == "create" => format!("\"{id}\""),
            None => "null".to_owned(),
        };
        let line = format!(
            r#"{{"v":1,"id":"{id}","replica":"a1b2c3d4","deps":[{deps}],"actor":{{"agent":"test"}},"op":"{op}","issue":{issue_field},"data":{data}}}"#,
            deps = deps.join(",")
        );
        self.lines.push(line);
        self.deps = vec![id.clone()];
        id
    }

    fn create(&mut self, key: &str, kind: &str, prio: i64) -> String {
        let data = format!(
            r#"{{"key":"{key}","fields":{{"title":"{key}","issue_type":"{kind}","priority":{prio},"status":"open"}}}}"#
        );
        self.push("create", None, &data)
    }

    fn parent(&mut self, child: &str, parent: &str) {
        let data = format!(r#"{{"to":"{parent}","type":"parent-child"}}"#);
        self.push("dep_add", Some(child), &data);
    }

    fn blocks(&mut self, waiter: &str, blocker: &str) {
        let data = format!(r#"{{"to":"{blocker}","type":"blocks"}}"#);
        self.push("dep_add", Some(waiter), &data);
    }

    fn close(&mut self, uid: &str) {
        self.push("close", Some(uid), "{}");
    }

    fn claim(&mut self, uid: &str, owner: &str) {
        let id = self.next_id();
        let deps: Vec<String> = self.deps.iter().map(|d| format!("\"{d}\"")).collect();
        let line = format!(
            r#"{{"v":1,"id":"{id}","replica":"a1b2c3d4","deps":[{deps}],"actor":{{"name":"{owner}"}},"op":"claim","issue":"{uid}","data":{{}}}}"#,
            deps = deps.join(",")
        );
        self.lines.push(line);
        self.deps = vec![id];
    }

    fn build(self) -> State {
        let raw = format!("{}\n", self.lines.join("\n"));
        let mut journal = Journal::new();
        journal.add_segment(raw.as_bytes(), "a1b2c3d4", "test");
        let invalid = journal.settled_view().invalid();
        assert!(invalid.is_empty(), "{invalid:?}");
        replay(journal).expect("state replays")
    }
}

#[test]
fn hierarchy_tree_handles_cycles_shared_subtrees_and_depth_reexpansion() {
    let mut b = Builder::new();
    let root_a = b.create("hx-a", "epic", 0);
    let mid = b.create("hx-mid", "task", 1);
    let shared_branch = b.create("hx-sh", "task", 1);
    let leaf = b.create("hx-leaf", "task", 2);
    let done_leaf = b.create("hx-done", "task", 2);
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
    let mut b = Builder::new();
    let layers = 24usize;
    let mut nodes = Vec::new();
    for layer in 0..layers {
        let l = b.create(&format!("hx-l{layer:02}"), "task", 1);
        let r = b.create(&format!("hx-r{layer:02}"), "task", 1);
        nodes.push((l, r));
    }
    for layer in 0..(layers - 1) {
        let (l, r) = &nodes[layer];
        let (nl, nr) = &nodes[layer + 1];
        b.parent(nl, l);
        b.parent(nr, l);
        b.parent(nl, r);
        b.parent(nr, r);
    }
    b.close(&nodes[layers - 1].0);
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
    let mut b = Builder::new();
    let epic = b.create("hx-ep", "epic", 0);
    let gate = b.create("hx-gate", "task", 1);
    let done_pred = b.create("hx-done-p", "task", 1);
    let target = b.create("hx-target", "task", 1);
    let sibling_mine = b.create("hx-sib-me", "task", 2);
    let sibling_other = b.create("hx-sib-ot", "task", 2);
    let waiter = b.create("hx-waiter", "task", 2);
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
        let mut b2 = Builder::new();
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
    let mut b = Builder::new();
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

#[test]
fn hierarchy_tree_progress_matches_diamond_chains_side_leaves_and_cross_edges() {
    let mut b = Builder::new();
    let d0 = b.create("hx-d0", "task", 1);
    let l0 = b.create("hx-l0", "task", 1);
    let r0 = b.create("hx-r0", "task", 1);
    let d1 = b.create("hx-d1", "task", 1);
    let l1 = b.create("hx-l1", "task", 1);
    let r1 = b.create("hx-r1", "task", 1);
    let d2 = b.create("hx-d2", "task", 1);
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
    let st = b.build();
    let tree = st.hierarchy_tree(
        Some(st.resolve("hx-d0").unwrap().uid()),
        TreeScope::All,
        None,
    );
    for (key, expected) in [
        ("hx-d0", (2, 6)),
        ("hx-l0", (1, 4)),
        ("hx-r0", (1, 4)),
        ("hx-d1", (1, 3)),
        ("hx-l1", (1, 1)),
        ("hx-r1", (1, 1)),
    ] {
        assert_eq!(primary_progress(&tree, key), expected, "{key}");
    }

    let mut b2 = Builder::new();
    let u0 = b2.create("hx-u0", "epic", 1);
    let s0 = b2.create("hx-s0", "task", 1);
    let u1 = b2.create("hx-u1", "task", 1);
    let s1 = b2.create("hx-s1", "task", 1);
    let u2 = b2.create("hx-u2", "task", 1);
    let s2 = b2.create("hx-s2", "task", 1);
    let d_top = b2.create("hx-dt", "task", 1);
    let dl = b2.create("hx-dl", "task", 1);
    let dr = b2.create("hx-dr", "task", 1);
    let d_bot = b2.create("hx-db", "task", 1);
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
    let st2 = b2.build();
    let tree2 = st2.hierarchy_tree(
        Some(st2.resolve("hx-u0").unwrap().uid()),
        TreeScope::All,
        None,
    );
    for (key, expected) in [
        ("hx-u0", (4, 9)),
        ("hx-u1", (3, 7)),
        ("hx-u2", (3, 5)),
        ("hx-dt", (2, 3)),
        ("hx-dl", (1, 1)),
        ("hx-dr", (1, 1)),
    ] {
        assert_eq!(primary_progress(&tree2, key), expected, "{key}");
    }

    let mut b3 = Builder::new();
    let top = b3.create("hx-top", "epic", 1);
    let side = b3.create("hx-side", "task", 1);
    let hub = b3.create("hx-hub", "task", 1);
    let left = b3.create("hx-left", "task", 1);
    let right = b3.create("hx-right", "task", 1);
    b3.parent(&side, &top);
    b3.parent(&hub, &top);
    b3.parent(&left, &hub);
    b3.parent(&right, &hub);
    b3.parent(&left, &right);
    b3.close(&side);
    b3.close(&left);
    let st3 = b3.build();
    let tree3 = st3.hierarchy_tree(
        Some(st3.resolve("hx-top").unwrap().uid()),
        TreeScope::All,
        None,
    );
    for (key, expected) in [("hx-top", (2, 4)), ("hx-hub", (1, 2)), ("hx-right", (1, 1))] {
        assert_eq!(primary_progress(&tree3, key), expected, "{key}");
    }
}

#[test]
fn hierarchy_tree_connected_cycles_pick_source_scc_and_independent_cycles_keep_progress() {
    let mut b = Builder::new();
    let ca = b.create("hx-a", "task", 2);
    let cb = b.create("hx-b", "task", 2);
    let cc = b.create("hx-c", "task", 0);
    let cd = b.create("hx-d", "task", 0);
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

    let mut b2 = Builder::new();
    let a1 = b2.create("hx-a1", "task", 1);
    let a2 = b2.create("hx-a2", "task", 1);
    let leaf1 = b2.create("hx-l1", "task", 2);
    let b1 = b2.create("hx-b1", "task", 1);
    let b2_node = b2.create("hx-b2", "task", 1);
    let b3 = b2.create("hx-b3", "task", 1);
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

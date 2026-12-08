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
        assert!(journal.invalid.is_empty(), "{:?}", journal.invalid);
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

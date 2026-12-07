use std::collections::BTreeSet;

use super::SortOrder;
use crate::id::EventId;
use crate::journal::Journal;
use crate::op::IntegerField;
use crate::replay::replay;
use crate::state::State;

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
        b.push("init", None, r#"{"prefix":"ex"}"#);
        b
    }

    fn next_id(&mut self) -> String {
        let n = self.seq;
        self.seq += 1;
        format!("0190{:04x}-0000-7000-8000-{:012x}", n % 0x1_0000, n)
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

    fn blocks(&mut self, waiter: &str, blocker: &str) {
        let data = format!(r#"{{"to":"{blocker}","type":"blocks"}}"#);
        self.push("dep_add", Some(waiter), &data);
    }

    fn parent(&mut self, child: &str, parent: &str) {
        let data = format!(r#"{{"to":"{parent}","type":"parent-child"}}"#);
        self.push("dep_add", Some(child), &data);
    }

    fn close(&mut self, uid: &str) {
        self.push("close", Some(uid), "{}");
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
fn effective_priority_inherits_highest_priority_downstream_waiter() {
    let mut b = Builder::new();
    let blocker = b.create("ex-blocker", "task", 3);
    let urgent = b.create("ex-urgent", "bug", 0);
    let standalone = b.create("ex-other", "task", 1);
    b.blocks(&urgent, &blocker);
    let st = b.build();
    let lev = st.leverage();
    let blk_issue = st.resolve("ex-blocker").unwrap();
    let other_issue = st.resolve("ex-other").unwrap();
    assert_eq!(lev.of(blk_issue).effective_priority, IntegerField::from(0));
    assert_eq!(lev.of(blk_issue).unblocks_now, 1);
    assert_eq!(lev.of(blk_issue).unblocks_transitive, 1);
    assert_eq!(lev.of(blk_issue).downstream_depth, 1);
    assert_eq!(
        lev.of(other_issue).effective_priority,
        IntegerField::from(1)
    );

    let mut ready = vec![other_issue, blk_issue];
    lev.sort(&mut ready, SortOrder::Leverage);
    assert_eq!(
        ready.iter().map(|i| i.key()).collect::<Vec<_>>(),
        ["ex-blocker", "ex-other"]
    );
    let _ = standalone;
}

#[test]
fn diamond_counts_sole_unblocks_and_deduplicates_transitive_reach() {
    let mut b = Builder::new();
    let a = b.create("ex-a", "task", 2);
    let left = b.create("ex-b", "task", 2);
    let right = b.create("ex-c", "task", 2);
    let d = b.create("ex-d", "task", 2);
    b.blocks(&left, &a);
    b.blocks(&right, &a);
    b.blocks(&d, &left);
    b.blocks(&d, &right);
    let st = b.build();
    let lev = st.leverage();

    let la = lev.of(st.resolve("ex-a").unwrap());
    assert_eq!(la.unblocks_now, 2);
    assert_eq!(la.unblocks_transitive, 3);
    assert_eq!(la.downstream_depth, 2);

    let lb = lev.of(st.resolve("ex-b").unwrap());
    assert_eq!(lb.unblocks_now, 0);
    assert_eq!(lb.unblocks_transitive, 1);
    assert_eq!(lb.downstream_depth, 1);
}

#[test]
fn blocking_cycle_condenses_into_scc_without_infinite_recursion() {
    let mut b = Builder::new();
    let a = b.create("ex-a", "task", 3);
    let c = b.create("ex-b", "task", 1);
    let leaf = b.create("ex-c", "task", 0);
    b.blocks(&a, &c);
    b.blocks(&c, &a);
    b.blocks(&leaf, &c);
    let st = b.build();
    let lev = st.leverage();
    let la = lev.of(st.resolve("ex-a").unwrap());
    assert_eq!(la.effective_priority, IntegerField::from(0));
    assert_eq!(la.unblocks_transitive, 2);
}

#[test]
fn bottlenecks_attributes_transitive_blockage_to_actionable_root_blockers() {
    let mut b = Builder::new();
    let root = b.create("ex-root", "task", 2);
    let mid = b.create("ex-mid", "task", 2);
    let leaf = b.create("ex-leaf", "task", 1);
    let other_root = b.create("ex-other", "task", 2);
    let other_leaf = b.create("ex-other-leaf", "task", 2);
    b.blocks(&mid, &root);
    b.blocks(&leaf, &mid);
    b.blocks(&other_leaf, &other_root);
    let st = b.build();
    let lev = st.leverage();

    let all = lev.bottlenecks(None);
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].blocker.key(), "ex-root");
    assert_eq!(
        all[0].blocked.iter().map(|i| i.key()).collect::<Vec<_>>(),
        ["ex-leaf", "ex-mid"]
    );
    assert_eq!(all[1].blocker.key(), "ex-other");

    let scope: BTreeSet<EventId> = [
        EventId::parse(&other_root).unwrap(),
        EventId::parse(&other_leaf).unwrap(),
    ]
    .into_iter()
    .collect();
    let scoped = lev.bottlenecks(Some(&scope));
    assert_eq!(scoped.len(), 1);
    assert_eq!(scoped[0].blocker.key(), "ex-other");
}

#[test]
fn epic_progress_and_epic_finish_sort_favor_nearly_finished_epics() {
    let mut b = Builder::new();
    let almost = b.create("ex-almost", "epic", 2);
    let a1 = b.create("ex-a1", "task", 2);
    let a2 = b.create("ex-a2", "task", 2);
    b.parent(&a1, &almost);
    b.parent(&a2, &almost);
    b.close(&a1);

    let fresh = b.create("ex-fresh", "epic", 1);
    let f1 = b.create("ex-f1", "task", 1);
    let f2 = b.create("ex-f2", "task", 1);
    let f3 = b.create("ex-f3", "task", 1);
    b.parent(&f1, &fresh);
    b.parent(&f2, &fresh);
    b.parent(&f3, &fresh);

    let st = b.build();
    let lev = st.leverage();
    assert_eq!(lev.epics().len(), 2);
    let almost_prog = lev.epics().iter().find(|e| e.id == "ex-almost").unwrap();
    assert_eq!(
        (almost_prog.done, almost_prog.total, almost_prog.remaining()),
        (1, 2, 1)
    );
    assert!(!almost_prog.ready_to_close());

    let mut items = vec![st.resolve("ex-f1").unwrap(), st.resolve("ex-a2").unwrap()];
    lev.sort(&mut items, SortOrder::EpicFinish);
    assert_eq!(items[0].key(), "ex-a2");
    assert_eq!(items[1].key(), "ex-f1");
}

#[test]
fn epic_remaining_picks_nearest_ancestor_across_nested_epics_diamonds_and_closed_parents() {
    let mut b = Builder::new();
    let outer = b.create("ex-outer", "epic", 1);
    let inner = b.create("ex-inner", "epic", 2);
    let closed_mid = b.create("ex-mid", "task", 2);
    let leaf = b.create("ex-leaf", "task", 2);
    let other = b.create("ex-other", "task", 2);
    b.parent(&inner, &outer);
    b.parent(&closed_mid, &inner);
    b.parent(&leaf, &closed_mid);
    b.parent(&leaf, &outer);
    b.parent(&other, &outer);
    b.close(&closed_mid);

    let st = b.build();
    let lev = st.leverage();
    assert_eq!(
        lev.of(st.resolve("ex-leaf").unwrap()).epic_remaining,
        Some(1)
    );
    assert_eq!(
        lev.of(st.resolve("ex-inner").unwrap()).epic_remaining,
        Some(3)
    );
    assert_eq!(
        lev.of(st.resolve("ex-other").unwrap()).epic_remaining,
        Some(3)
    );
}

#[test]
fn cycle_witness_and_scoped_cycles_reflect_planned_and_restricted_graphs() {
    use crate::query::{Edges, GraphChange, OtherParents};

    let mut b = Builder::new();
    let a = b.create("ex-a", "task", 2);
    let mid = b.create("ex-b", "task", 2);
    let c = b.create("ex-c", "task", 2);
    b.parent(&mid, &a);
    b.parent(&c, &mid);

    let x = b.create("ex-x", "task", 2);
    let y = b.create("ex-y", "task", 2);
    b.blocks(&x, &y);
    b.blocks(&y, &x);

    let st = b.build();
    let a_uid = EventId::parse(&a).unwrap();
    let c_uid = EventId::parse(&c).unwrap();
    let witness = st
        .cycle_witness(GraphChange::Parent {
            child: a_uid,
            parent: c_uid,
            others: OtherParents::Kept,
        })
        .expect("three-node parent loop");
    assert_eq!(witness.first(), witness.last());
    assert_eq!(witness.len(), 4, "{witness:?}");
    for key in ["ex-a", "ex-b", "ex-c"] {
        assert!(witness.iter().any(|k| k == key), "{witness:?}");
    }

    let clean_scope: BTreeSet<EventId> = [a_uid, EventId::parse(&mid).unwrap(), c_uid]
        .into_iter()
        .collect();
    assert!(st.cycles_in(Edges::Blocking, Some(&clean_scope)).is_empty());
    assert_eq!(st.cycles_in(Edges::Blocking, None).len(), 1);
}

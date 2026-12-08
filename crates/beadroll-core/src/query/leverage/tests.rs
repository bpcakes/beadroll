mod epics_and_fan_in;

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

#[test]
fn inherited_blockers_nested_epics_external_epic_blockers_and_recent_sort() {
    let mut b = Builder::new();
    let gate = b.create("ex-gate", "task", 3);
    let gate2 = b.create("ex-gate2", "task", 3);
    let top_epic = b.create("ex-top", "epic", 2);
    let sub_epic = b.create("ex-sub", "epic", 2);
    let child_a = b.create("ex-ca", "task", 0);
    let child_b = b.create("ex-cb", "task", 1);
    b.parent(&sub_epic, &top_epic);
    b.parent(&child_a, &sub_epic);
    b.parent(&child_b, &sub_epic);
    b.blocks(&top_epic, &gate);
    b.blocks(&top_epic, &gate2);

    let done_epic = b.create("ex-done-epic", "epic", 1);
    let done_child = b.create("ex-done-child", "task", 1);
    let ext_blocker = b.create("ex-ext", "task", 2);
    b.parent(&done_child, &done_epic);
    b.close(&done_child);
    b.blocks(&done_epic, &ext_blocker);

    let st = b.build();
    let lev = st.leverage();
    let lg = lev.of(st.resolve("ex-gate").unwrap());
    assert_eq!(lg.effective_priority, IntegerField::from(0));
    assert_eq!(lg.unblocks_now, 0);
    assert_eq!(lg.unblocks_transitive, 4);
    assert_eq!(lg.downstream_depth, 3);

    let top_prog = lev.epics().iter().find(|e| e.id == "ex-top").unwrap();
    assert_eq!((top_prog.done, top_prog.total), (0, 3));
    let sub_prog = lev.epics().iter().find(|e| e.id == "ex-sub").unwrap();
    assert_eq!((sub_prog.done, sub_prog.total), (0, 2));

    let blocked_epic = lev.epics().iter().find(|e| e.id == "ex-done-epic").unwrap();
    assert_eq!((blocked_epic.done, blocked_epic.total), (1, 1));
    assert!(
        !blocked_epic.ready_to_close(),
        "externally blocked epic must not report ready_to_close"
    );

    let bn = lev.bottlenecks(None);
    let gate_bn = bn
        .iter()
        .find(|row| row.blocker.key() == "ex-gate")
        .unwrap();
    assert_eq!(gate_bn.blocked.len(), 4);
}

#[test]
fn recent_sort_orders_by_parsed_instant_and_reopen_note_follows_winning_status() {
    use super::sort_recent;

    let mut j = Journal::new();
    let raw = concat!(
        r#"{"v":1,"id":"01900001-0000-7000-8000-000000000001","replica":"a1b2c3d4","deps":[],"actor":{"agent":"test"},"op":"init","issue":null,"data":{"prefix":"ex"}}"#,
        "\n",
        r#"{"v":1,"id":"01900002-0000-7000-8000-000000000002","replica":"a1b2c3d4","deps":["01900001-0000-7000-8000-000000000001"],"actor":{"agent":"test"},"op":"create","issue":"01900002-0000-7000-8000-000000000002","data":{"key":"ex-whole","fields":{"title":"Whole","issue_type":"task","priority":2,"status":"open","updated_at":"2026-10-09T12:00:00Z"},"imported":true}}"#,
        "\n",
        r#"{"v":1,"id":"01900003-0000-7000-8000-000000000003","replica":"a1b2c3d4","deps":["01900002-0000-7000-8000-000000000002"],"actor":{"agent":"test"},"op":"create","issue":"01900003-0000-7000-8000-000000000003","data":{"key":"ex-half","fields":{"title":"Half","issue_type":"task","priority":2,"status":"open","updated_at":"2026-10-09T12:00:00.500Z"},"imported":true}}"#,
        "\n",
        r#"{"v":1,"id":"01900004-0000-7000-8000-000000000004","replica":"a1b2c3d4","deps":["01900003-0000-7000-8000-000000000003"],"actor":{"agent":"test"},"op":"create","issue":"01900004-0000-7000-8000-000000000004","data":{"key":"ex-offset","fields":{"title":"Offset","issue_type":"task","priority":2,"status":"open","updated_at":"2026-10-09T14:01:00+02:00"},"imported":true}}"#,
        "\n",
        r#"{"v":1,"id":"01900005-0000-7000-8000-000000000005","replica":"a1b2c3d4","deps":["01900004-0000-7000-8000-000000000004"],"actor":{"agent":"test"},"op":"close","issue":"01900002-0000-7000-8000-000000000002","data":{"reason":"first"}}"#,
        "\n",
        r#"{"v":1,"id":"01900009-0000-7000-8000-000000000009","replica":"a1b2c3d4","deps":["01900005-0000-7000-8000-000000000005"],"actor":{"agent":"test"},"op":"reopen","issue":"01900002-0000-7000-8000-000000000002","data":{"reason":"keep this note"}}"#,
        "\n",
        r#"{"v":1,"id":"0190000a-0000-7000-8000-00000000000a","replica":"b1b2c3d4","deps":["01900005-0000-7000-8000-000000000005"],"actor":{"agent":"test"},"op":"comment","issue":"01900003-0000-7000-8000-000000000003","data":{"text":"delay"}}"#,
        "\n",
        r#"{"v":1,"id":"01900006-0000-7000-8000-000000000006","replica":"b1b2c3d4","deps":["0190000a-0000-7000-8000-00000000000a"],"actor":{"agent":"test"},"op":"close","issue":"01900002-0000-7000-8000-000000000002","data":{"reason":"skewed losing close"}}"#,
        "\n"
    );
    j.add_segment(raw.as_bytes(), "a1b2c3d4", "test");
    assert!(j.invalid.is_empty(), "{:?}", j.invalid);
    let st = replay(j).expect("replays");

    let mut items = vec![
        st.resolve("ex-whole").unwrap(),
        st.resolve("ex-half").unwrap(),
        st.resolve("ex-offset").unwrap(),
    ];
    sort_recent(&mut items);
    assert_eq!(
        items.iter().map(|i| i.key()).collect::<Vec<_>>(),
        ["ex-offset", "ex-half", "ex-whole"]
    );

    let target = st.resolve("ex-whole").unwrap();
    assert_eq!(target.status(), "open");
    let hydrated = target.hydrated().unwrap();
    let note = hydrated
        .reopen_reason()
        .expect("winning reopen note survives later losing close");
    assert_eq!(note.reason, "keep this note");
    let reopen_id = EventId::parse("01900009-0000-7000-8000-000000000009").unwrap();
    assert_eq!(
        st.status_event_reason(hydrated, reopen_id).as_deref(),
        Some("keep this note")
    );
}

#[test]
fn closed_epic_is_not_ready_to_close_and_scoped_progress_and_ancestors_deduplicate() {
    use std::collections::BTreeSet;

    use crate::state::Issue;

    let mut b = Builder::new();
    let closed_epic = b.create("ex-ce", "epic", 1);
    let done_child = b.create("ex-dc", "task", 1);
    b.parent(&done_child, &closed_epic);
    b.close(&done_child);
    b.close(&closed_epic);

    let root_epic = b.create("ex-re", "epic", 1);
    let sub_epic = b.create("ex-se", "epic", 1);
    let leaf_a = b.create("ex-la", "task", 2);
    let leaf_b = b.create("ex-lb", "task", 2);
    b.parent(&sub_epic, &root_epic);
    b.parent(&leaf_a, &sub_epic);
    b.parent(&leaf_b, &sub_epic);
    b.close(&leaf_a);

    let other_epic = b.create("ex-oe", "epic", 2);
    let other_leaf = b.create("ex-ol", "task", 2);
    b.parent(&other_leaf, &other_epic);

    let st = b.build();
    let readiness = st.readiness();
    let closed_uid = st.resolve("ex-ce").unwrap().uid();
    let closed_prog = st.epic_progress_of(closed_uid, &readiness).unwrap();
    assert!(closed_prog.closed);
    assert_eq!((closed_prog.done, closed_prog.total), (1, 1));
    assert!(!closed_prog.ready_to_close());

    let all_direct = st.epic_progress(&readiness, None);
    let all_leverage = st.leverage().epics().to_vec();
    assert_eq!(all_direct, all_leverage);

    let scope = BTreeSet::from([st.resolve("ex-se").unwrap().uid()]);
    let scoped = st.epic_progress(&readiness, Some(&scope));
    assert_eq!(scoped.len(), 1);
    assert_eq!(scoped[0].id, "ex-se");
    assert_eq!((scoped[0].done, scoped[0].total), (1, 2));

    let batch = [
        st.resolve("ex-la").unwrap().uid(),
        st.resolve("ex-lb").unwrap().uid(),
    ];
    let mut ancestors: Vec<&str> = st
        .ancestor_epics_of(&batch)
        .into_iter()
        .map(Issue::key)
        .collect();
    ancestors.sort_unstable();
    assert_eq!(ancestors, ["ex-re", "ex-se"]);
}

#[test]
fn condensed_reach_matches_exact_bitset_across_fanout_chains_and_cycles() {
    use super::graph::{build_relay_graph, compute_dag_metrics_with_cap};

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

    let exact = compute_dag_metrics_with_cap(&graph.active, &graph.edges, usize::MAX);
    let fallback = compute_dag_metrics_with_cap(&graph.active, &graph.edges, 0);
    let exact_counts = exact.unblocks_transitive.expect("bitset active");
    let reach = fallback.fallback.expect("fallback active");

    let all_nodes: Vec<usize> = (0..graph.active.len()).collect();
    let batched = reach.counts_for_nodes(&all_nodes);
    for idx in 0..graph.active.len() {
        assert_eq!(
            batched.get(&idx).copied(),
            Some(exact_counts[idx]),
            "batched mismatch for {}",
            graph.active[idx].key()
        );
        assert_eq!(
            reach.of_node(idx),
            exact_counts[idx],
            "single mismatch for {}",
            graph.active[idx].key()
        );
    }
}

#[test]
fn condensed_reach_deduplicates_chain_into_fork_and_epic_spine_reuses_diamond() {
    use super::graph::{build_relay_graph, compute_dag_metrics_with_cap};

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
    let exact = compute_dag_metrics_with_cap(&graph.active, &graph.edges, usize::MAX);
    let fallback = compute_dag_metrics_with_cap(&graph.active, &graph.edges, 0);
    let exact_counts = exact.unblocks_transitive.expect("bitset active");
    let reach = fallback.fallback.expect("fallback active");

    let forward: Vec<usize> = (0..graph.active.len()).collect();
    let reverse: Vec<usize> = (0..graph.active.len()).rev().collect();
    let mut interleaved = Vec::with_capacity(graph.active.len());
    for idx in 0..graph.active.len() {
        interleaved.push((idx * 17) % graph.active.len());
    }
    for order in [forward, reverse, interleaved] {
        let batched = reach.counts_for_nodes(&order);
        for &idx in &order {
            assert_eq!(
                batched.get(&idx).copied(),
                Some(exact_counts[idx]),
                "chain-to-fork mismatch for {}",
                graph.active[idx].key()
            );
        }
    }

    let readiness = st.readiness();
    let epics = st.epic_progress(&readiness, None);
    assert_eq!(epics.len(), epic_keys.len());
    for epic in &epics {
        let direct = st.epic_progress_of(epic.uid, &readiness).unwrap();
        assert_eq!(epic, &direct, "spine tally mismatch for {}", epic.id);
    }

    let lev = st.leverage();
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
    use super::graph::{build_relay_graph, compute_dag_metrics_with_cap};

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
    let exact = compute_dag_metrics_with_cap(&graph.active, &graph.edges, usize::MAX);
    let fallback = compute_dag_metrics_with_cap(&graph.active, &graph.edges, 0);
    let exact_counts = exact.unblocks_transitive.expect("bitset active");
    let reach = fallback.fallback.expect("fallback active");

    let all_nodes: Vec<usize> = (0..graph.active.len()).collect();
    let batched = reach.counts_for_nodes(&all_nodes);
    for idx in 0..graph.active.len() {
        assert_eq!(
            batched.get(&idx).copied(),
            Some(exact_counts[idx]),
            "component partition mismatch for {}",
            graph.active[idx].key()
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
    let lev = st.leverage();
    let readiness = st.readiness();
    assert_eq!(lev.epics().len(), 12);
    for epic in lev.epics() {
        let direct = st
            .epic_progress_of(epic.uid, &readiness)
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

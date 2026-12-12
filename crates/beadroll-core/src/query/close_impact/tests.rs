use crate::id::EventId;
use crate::journal::Journal;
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
        b.push("init", None, r#"{"prefix":"ci"}"#);
        b
    }

    fn next_id(&mut self) -> String {
        let n = self.seq;
        self.seq += 1;
        format!("0192{:04x}-0000-7000-8000-{:012x}", n % 0x1_0000, n)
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

    fn unblocks(&mut self, waiter: &str, blocker: &str) {
        let data = format!(r#"{{"to":"{blocker}","type":"blocks"}}"#);
        self.push("dep_remove", Some(waiter), &data);
    }

    fn close(&mut self, uid: &str) {
        self.push("close", Some(uid), "{}");
    }

    fn delete(&mut self, uid: &str) {
        self.push("delete", Some(uid), "{}");
    }

    fn build(&self) -> State {
        let raw = format!("{}\n", self.lines.join("\n"));
        let mut journal = Journal::new();
        journal.add_segment(raw.as_bytes(), "a1b2c3d4", "test");
        let invalid = journal.settled_view().invalid();
        assert!(invalid.is_empty(), "{invalid:?}");
        replay(journal).expect("state replays")
    }
}

fn keys(st: &State, uids: &[EventId]) -> Vec<String> {
    uids.iter()
        .filter_map(|uid| st.issue(*uid).map(|i| i.key().to_owned()))
        .collect()
}

#[test]
fn close_impact_tracks_direct_inherited_and_epic_unblocks() {
    let mut b = Builder::new();
    let epic = b.create("ci-epic", "epic", 1);
    let blocker = b.create("ci-blk", "task", 1);
    let waiter = b.create("ci-wait", "task", 2);
    let sub = b.create("ci-sub", "task", 2);
    let leaf = b.create("ci-leaf", "task", 2);
    b.parent(&blocker, &epic);
    b.blocks(&waiter, &blocker);
    b.parent(&sub, &waiter);

    let before_st = b.build();
    let leaf_uid = before_st.resolve("ci-leaf").unwrap().uid();
    assert!(!before_st.before_close(&[leaf_uid]).has_candidates());

    let blk_uid = before_st.resolve("ci-blk").unwrap().uid();
    let before = before_st.before_close(&[blk_uid]);
    assert!(before.has_candidates());

    b.close(&blocker);
    let after_st = b.build();
    let after_r = after_st.readiness();
    let impact = after_st.close_impact(&after_r, &before, &[blk_uid]);
    assert_eq!(
        keys(&after_st, &impact.unblocked),
        ["ci-epic", "ci-sub", "ci-wait"]
    );
    assert_eq!(impact.epic_progress.len(), 1);
    assert_eq!(impact.epic_progress[0].id, "ci-epic");
    assert!(impact.epic_progress[0].ready_to_close());
    let _ = leaf;
}

#[test]
fn close_impact_handles_blocked_parent_and_partial_supersession() {
    let mut b = Builder::new();
    let gate = b.create("ci-gate", "task", 1);
    let parent = b.create("ci-par", "task", 1);
    let child = b.create("ci-ch", "task", 2);
    let grand = b.create("ci-gr", "task", 2);
    let other_blk = b.create("ci-ob", "task", 1);
    let other_wait = b.create("ci-ow", "task", 2);
    b.blocks(&parent, &gate);
    b.parent(&child, &parent);
    b.parent(&grand, &child);
    b.blocks(&other_wait, &other_blk);

    let before_st = b.build();
    let par_uid = before_st.resolve("ci-par").unwrap().uid();
    let ch_uid = before_st.resolve("ci-ch").unwrap().uid();
    let ob_uid = before_st.resolve("ci-ob").unwrap().uid();
    let before = before_st.before_close(&[par_uid, ch_uid, ob_uid]);

    b.close(&parent);
    let after_st = b.build();
    let after_r = after_st.readiness();
    let impact = after_st.close_impact(&after_r, &before, &[par_uid, ob_uid]);
    assert_eq!(keys(&after_st, &impact.unblocked), ["ci-ch", "ci-gr"]);
}

#[test]
fn closing_unblocked_epic_does_not_credit_unrelated_remote_unblock() {
    let mut b = Builder::new();
    let epic = b.create("ci-ep", "epic", 1);
    let child = b.create("ci-ch", "task", 2);
    let remote_blk = b.create("ci-rb", "task", 1);
    b.parent(&child, &epic);
    b.blocks(&child, &remote_blk);

    let before_st = b.build();
    let epic_uid = before_st.resolve("ci-ep").unwrap().uid();
    let before = before_st.before_close(&[epic_uid]);

    b.close(&epic);
    b.close(&remote_blk);
    let after_st = b.build();
    let after_r = after_st.readiness();
    let impact = after_st.close_impact(&after_r, &before, &[epic_uid]);
    assert!(impact.unblocked.is_empty());
}

#[test]
fn close_impact_drops_candidate_when_blocking_dep_removed_concurrently() {
    let mut b = Builder::new();
    let blocker = b.create("ci-b", "task", 1);
    let waiter = b.create("ci-w", "task", 2);
    b.blocks(&waiter, &blocker);

    let before_st = b.build();
    let blk_uid = before_st.resolve("ci-b").unwrap().uid();
    let before = before_st.before_close(&[blk_uid]);

    b.unblocks(&waiter, &blocker);
    b.close(&blocker);
    let after_st = b.build();
    let after_r = after_st.readiness();
    let impact = after_st.close_impact(&after_r, &before, &[blk_uid]);
    assert!(impact.unblocked.is_empty());
}

#[test]
fn closing_tombstone_does_not_credit_peer_unblock() {
    let mut b = Builder::new();
    let deleted = b.create("ci-del", "task", 1);
    let peer_blk = b.create("ci-peer", "task", 1);
    let waiter = b.create("ci-wait", "task", 2);
    b.blocks(&waiter, &deleted);
    b.blocks(&waiter, &peer_blk);
    b.delete(&deleted);

    let before_st = b.build();
    let del_uid = before_st.resolve("ci-del").unwrap().uid();
    let before = before_st.before_close(&[del_uid]);
    assert!(!before.has_closing());
    assert!(!before.has_candidates());

    b.close(&peer_blk);
    b.close(&deleted);
    let after_st = b.build();
    let after_r = after_st.readiness();
    let impact = after_st.close_impact(&after_r, &before, &[del_uid]);
    assert!(impact.unblocked.is_empty());
    assert!(impact.epic_progress.is_empty());
}

#[test]
fn before_close_retains_closing_set_for_peer_added_epic() {
    let mut b = Builder::new();
    let epic = b.create("ci-epic", "epic", 1);
    let standalone = b.create("ci-solo", "task", 2);

    let before_st = b.build();
    let solo_uid = before_st.resolve("ci-solo").unwrap().uid();
    let before = before_st.before_close(&[solo_uid]);
    assert!(before.has_closing());
    assert!(!before.has_candidates());

    b.parent(&standalone, &epic);
    b.close(&standalone);
    let after_st = b.build();
    let after_r = after_st.readiness();
    let impact = after_st.close_impact(&after_r, &before, &[solo_uid]);
    assert_eq!(impact.epic_progress.len(), 1);
    assert_eq!(impact.epic_progress[0].id, "ci-epic");
    assert!(impact.epic_progress[0].ready_to_close());
}

#[test]
fn before_close_on_deep_nested_epic_chain_propagates_blockers_via_readiness() {
    let mut b = Builder::new();
    let gate = b.create("ci-gate", "task", 1);
    let mut chain: Vec<String> = Vec::new();
    for depth in 0..48 {
        let uid = b.create(&format!("ci-ep{depth}"), "epic", 2);
        if let Some(parent) = chain.last() {
            b.parent(&uid, parent);
        }
        chain.push(uid);
    }
    let leaf = b.create("ci-leaf", "task", 2);
    b.parent(&leaf, chain.last().unwrap());

    let unblocked_st = b.build();
    let leaf_uid = unblocked_st.resolve("ci-leaf").unwrap().uid();
    let chain_uids: Vec<EventId> = chain.iter().map(|id| EventId::parse(id).unwrap()).collect();
    let before_unblocked = unblocked_st.before_close(&chain_uids);
    assert!(before_unblocked.expand_seeds.is_empty());
    assert!(!before_unblocked.blocked_before.contains(&leaf_uid));

    b.blocks(&chain[0], &gate);
    let blocked_st = b.build();
    let before_blocked = blocked_st.before_close(&chain_uids);
    assert_eq!(before_blocked.expand_seeds.len(), chain_uids.len());
    assert!(before_blocked.blocked_before.contains(&leaf_uid));
    for uid in &chain {
        b.close(uid);
    }
    let after_st = b.build();
    let after_r = after_st.readiness();
    let impact = after_st.close_impact(&after_r, &before_blocked, &chain_uids);
    assert_eq!(keys(&after_st, &impact.unblocked), ["ci-leaf"]);
}

#[test]
fn before_close_deduplicates_repeated_closing_targets() {
    let mut b = Builder::new();
    let epic = b.create("ci-ep", "epic", 1);
    let blocker = b.create("ci-blk", "task", 1);
    b.parent(&blocker, &epic);
    for idx in 0..20 {
        let dep = b.create(&format!("ci-dep-{idx:02}"), "task", 2);
        b.blocks(&dep, &blocker);
    }

    let before_st = b.build();
    let blk_uid = before_st.resolve("ci-blk").unwrap().uid();
    let repeated = vec![blk_uid; 50];
    let before = before_st.before_close(&repeated);
    assert_eq!(before.expand_seeds[&blk_uid].len(), 20);
    assert_eq!(before.epic_seeds[&blk_uid].len(), 1);

    b.close(&blocker);
    let after_st = b.build();
    let after_r = after_st.readiness();
    let impact = after_st.close_impact(&after_r, &before, &repeated);
    assert_eq!(impact.unblocked.len(), 21);
    assert_eq!(impact.epic_progress.len(), 1);
}

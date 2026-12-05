use std::collections::BTreeSet;

use beadroll_core::event::{DONE, Field};
use beadroll_core::id::EventId;
use beadroll_core::query::{ReadyScope, sort_for_listing};
use beadroll_core::state::{Issue, State};
use beadroll_test_support::{Json, json};

use super::properties::fixture::{Fixture, fields, issue};

fn link(f: &mut Fixture, from: &str, to: &str, kind: &str) {
    let last = f.last();
    f.event(
        "dep_add",
        Some(from),
        "seed",
        &[&last],
        json!({"to": to, "type": kind}),
    );
}

fn adopt(f: &mut Fixture, child: &str, parent: &str) {
    link(f, child, parent, "parent-child");
}

fn wait(f: &mut Fixture, issue: &str, prerequisite: &str) {
    link(f, issue, prerequisite, "blocks");
}

fn apply(f: &mut Fixture, op: &str, uid: &str, data: Json) {
    let last = f.last();
    f.event(op, Some(uid), "seed", &[&last], data);
}

fn status(f: &mut Fixture, uid: &str, status: &str) {
    apply(f, "set", uid, fields(Field::Status, json!(status)));
}

fn epic(f: &mut Fixture, key: &str) -> String {
    let last = f.last();
    f.event(
        "create",
        None,
        "seed",
        &[&last],
        json!({"key": key, "fields": {"title": key, "issue_type": "epic"}}),
    )
}

fn dispute(f: &mut Fixture, uid: &str, tag: &str) {
    let last = f.last();
    f.event("close", Some(uid), &format!("a-{tag}"), &[&last], json!({}));
    f.event(
        "delete",
        Some(uid),
        &format!("b-{tag}"),
        &[&last],
        json!({}),
    );
}

fn uid(text: &str) -> EventId {
    EventId::parse(text).unwrap()
}

fn keys(issues: &[&Issue]) -> Vec<String> {
    issues.iter().map(|i| i.key().to_owned()).collect()
}

fn frontier<'s>(st: &'s State, beneath: Option<&BTreeSet<EventId>>) -> Vec<&'s Issue> {
    let mut items: Vec<&Issue> = st
        .issues()
        .filter(|i| i.status() == "open" && i.claim().is_none())
        .filter(|i| !st.disputed(i, Field::Status) && st.open_blockers(i).is_empty())
        .filter(|i| beneath.is_none_or(|beneath| beneath.contains(&i.uid())))
        .collect();
    sort_for_listing(&mut items);
    items
}

fn agree(st: &State) -> Vec<String> {
    let readiness = st.readiness();
    let lists = st.blocker_lists();
    let targets: Vec<_> = st.issues().step_by(2).collect();
    let scoped = st.blocker_lists_for(&targets);
    let details = st.details_of(st.issues());
    let mut held = Vec::new();
    for issue in st.issues() {
        let blockers = st.open_blockers(issue);
        assert_eq!(
            keys(&scoped.of(issue)),
            keys(&blockers),
            "scoped list for {}",
            issue.key()
        );
        let listed = !blockers.is_empty();
        assert_eq!(
            keys(&lists.of(issue)),
            keys(&blockers),
            "{} listed with every issue",
            issue.key()
        );
        let shown = listed && !st.is_done(issue);
        assert_eq!(
            details.of(issue.hydrated().unwrap()).get("blocked"),
            Some(&shown.into()),
            "{} shown with every issue",
            issue.key()
        );
        assert_eq!(
            st.is_blocked(issue),
            listed,
            "{} asked on its own",
            issue.key()
        );
        assert_eq!(
            readiness.is_blocked(issue),
            listed,
            "{} judged with every issue",
            issue.key()
        );
        if listed {
            held.push(issue.key().to_owned());
        }
    }
    assert_eq!(keys(&st.ready(ReadyScope::All)), keys(&frontier(st, None)));
    held
}

fn agree_beneath(st: &State, root: &str) -> Vec<String> {
    let beneath = st.descendants(uid(root));
    let scoped = st.ready(ReadyScope::Subtree(uid(root)));
    assert_eq!(keys(&scoped), keys(&frontier(st, Some(&beneath))));
    keys(&scoped)
}

fn chain(f: &mut Fixture, depth: usize) -> Vec<String> {
    let mut chain = vec![f.create("au-0")];
    for level in 1..depth {
        let child = f.create(&format!("au-{level}"));
        adopt(f, &child, &chain[level - 1]);
        chain.push(child);
    }
    chain
}

#[test]
fn a_chain_is_held_by_its_roots_prerequisite_until_a_done_ancestor_cuts_it_off() {
    let mut f = Fixture::new();
    let gate = f.issue.clone();
    let chain = chain(&mut f, 2_000);
    assert!(agree(&f.state()).is_empty());
    wait(&mut f, &chain[0], &gate);
    let st = f.state();
    let held = agree(&st);
    assert_eq!(held.len(), 2_000, "every issue of the chain, not the gate");
    assert!(!held.contains(&"au-one".to_owned()));
    assert_eq!(keys(&st.ready(ReadyScope::All)), ["au-one"]);
    status(&mut f, &gate, "in_progress");
    apply(
        &mut f,
        "claim",
        &gate,
        json!({"mode": "online", "generation": 1}),
    );
    assert_eq!(agree(&f.state()).len(), 2_000);
    apply(&mut f, "close", &chain[1_000], json!({}));
    let st = f.state();
    let held = agree(&st);
    assert_eq!(held.len(), 1_001, "au-0 to au-1000");
    assert!(held.contains(&"au-1000".to_owned()));
    assert!(!held.contains(&"au-1001".to_owned()));
    assert_eq!(st.ready(ReadyScope::All).len(), 999, "au-1001 to au-1999");
    apply(&mut f, "close", &gate, json!({}));
    assert!(agree(&f.state()).is_empty());
}

#[test]
fn a_chain_far_deeper_than_a_thread_stack_takes_is_judged_without_recursion() {
    let mut f = Fixture::new();
    let gate = f.issue.clone();
    let chain = chain(&mut f, 20_000);
    wait(&mut f, &chain[0], &gate);
    let st = f.state();
    let readiness = st.readiness();
    assert_eq!(
        st.issues().filter(|i| readiness.is_blocked(i)).count(),
        20_000
    );
    assert!(st.is_blocked(issue(&st, &chain[19_999])));
    assert_eq!(keys(&st.ready(ReadyScope::All)), ["au-one"]);
    assert_eq!(
        keys(&st.open_blockers(issue(&st, &chain[19_999]))),
        ["au-one"]
    );
    let lists = st.blocker_lists();
    assert!(
        (chain.iter()).all(|uid| keys(&lists.of(issue(&st, uid))) == ["au-one"]),
        "every issue of the chain lists the gate"
    );
    assert!(lists.of(issue(&st, &gate)).is_empty());
    let details = st.details_of(st.issues());
    assert!(
        (chain.iter()).all(|uid| details
            .of(issue(&st, uid).hydrated().unwrap())
            .get("blocked")
            == Some(&true.into())),
        "every detail of the chain is blocked"
    );
}

#[test]
fn distinct_blockers_gather_down_a_lattice_and_each_issue_lists_every_one_above_it() {
    let mut f = Fixture::new();
    let mut rows: Vec<Vec<String>> = Vec::new();
    for row in 0..6 {
        let mut made = Vec::new();
        for column in 0..3 {
            let issue = f.create(&format!("au-{row}-{column}"));
            let gate = f.create(&format!("au-gate-{row}-{column}"));
            wait(&mut f, &issue, &gate);
            if let Some(above) = rows.last() {
                let (left, right) = (above[column].clone(), above[(column + 1) % 3].clone());
                adopt(&mut f, &issue, &left);
                adopt(&mut f, &issue, &right);
            }
            made.push(issue);
        }
        rows.push(made);
    }
    let st = f.state();
    agree(&st);
    let deepest = keys(&st.blocker_lists().of(issue(&st, &rows[5][0])));
    assert_eq!(deepest.len(), 1 + 2 + 3 * 4, "{deepest:?}");
    let gate = st.resolve("au-gate-0-0").unwrap().uid().to_string();
    apply(&mut f, "close", &gate, json!({}));
    agree(&f.state());
    for uid in rows[2].clone() {
        apply(&mut f, "close", &uid, json!({}));
    }
    let st = f.state();
    agree(&st);
    let lists = st.blocker_lists();
    assert_eq!(keys(&lists.of(issue(&st, &rows[5][0]))).len(), 1 + 2 + 3);
    assert_eq!(keys(&lists.of(issue(&st, &rows[2][0]))).len(), 1 + 2 + 2);
}

#[test]
fn second_and_shared_parents_hold_through_whichever_of_them_is_held() {
    let mut f = Fixture::new();
    let gate = f.issue.clone();
    let free = f.create("au-free-parent");
    let held = f.create("au-held-parent");
    let child = f.create("au-child");
    adopt(&mut f, &child, &free);
    adopt(&mut f, &child, &held);
    let grandchild = f.create("au-grandchild");
    adopt(&mut f, &grandchild, &child);
    let sibling = f.create("au-sibling");
    adopt(&mut f, &sibling, &held);
    assert!(agree(&f.state()).is_empty());
    wait(&mut f, &held, &gate);
    assert_eq!(
        agree(&f.state()),
        ["au-held-parent", "au-child", "au-grandchild", "au-sibling"]
    );
    apply(&mut f, "close", &held, json!({}));
    assert_eq!(agree(&f.state()), ["au-held-parent"]);
    apply(&mut f, "reopen", &held, json!({}));
    status(&mut f, &held, "deferred");
    assert_eq!(
        agree(&f.state()),
        ["au-held-parent", "au-child", "au-grandchild", "au-sibling"]
    );
}

#[test]
fn a_merged_parent_cycle_ends_where_it_leads_back_and_a_self_parent_holds_nothing() {
    let mut f = Fixture::new();
    let gate = f.issue.clone();
    let k = f.create("au-k");
    let m = f.create("au-m");
    let n = f.create("au-n");
    let z = f.create("au-z");
    adopt(&mut f, &m, &k);
    adopt(&mut f, &n, &m);
    adopt(&mut f, &k, &n);
    adopt(&mut f, &z, &n);
    assert!(agree(&f.state()).is_empty());
    wait(&mut f, &m, &gate);
    assert_eq!(agree(&f.state()), ["au-k", "au-m", "au-n", "au-z"]);
    apply(&mut f, "close", &n, json!({}));
    assert_eq!(agree(&f.state()), ["au-m", "au-n"]);
    apply(&mut f, "close", &m, json!({}));
    assert_eq!(agree(&f.state()), ["au-m"], "held by its own prerequisite");
    let own = f.create("au-own");
    adopt(&mut f, &own, &own);
    let beneath = f.create("au-beneath-own");
    adopt(&mut f, &beneath, &own);
    assert_eq!(agree(&f.state()), ["au-m"]);
    wait(&mut f, &own, &gate);
    assert_eq!(agree(&f.state()), ["au-m", "au-own", "au-beneath-own"]);
}

#[test]
fn done_and_disputed_statuses_count_as_the_lists_count_them() {
    let mut f = Fixture::new();
    let gate = f.issue.clone();
    let closed = f.create("au-closed");
    apply(&mut f, "close", &closed, json!({}));
    let deleted = f.create("au-deleted");
    apply(&mut f, "delete", &deleted, json!({}));
    let deferred = f.create("au-deferred");
    status(&mut f, &deferred, "deferred");
    let started = f.create("au-started");
    status(&mut f, &started, "in_progress");
    let disputed = f.create("au-disputed");
    dispute(&mut f, &disputed, "target");
    let mut waiting = Vec::new();
    for (name, target) in [
        ("closed", &closed),
        ("deleted", &deleted),
        ("deferred", &deferred),
        ("started", &started),
        ("disputed", &disputed),
    ] {
        let issue = f.create(&format!("au-waits-{name}"));
        wait(&mut f, &issue, target);
        waiting.push(issue);
    }
    let done_parent = f.create("au-done-parent");
    wait(&mut f, &done_parent, &gate);
    apply(&mut f, "close", &done_parent, json!({}));
    let under_done = f.create("au-under-done");
    adopt(&mut f, &under_done, &done_parent);
    let disputed_parent = f.create("au-disputed-parent");
    wait(&mut f, &disputed_parent, &gate);
    dispute(&mut f, &disputed_parent, "parent");
    let under_disputed = f.create("au-under-disputed");
    adopt(&mut f, &under_disputed, &disputed_parent);
    let st = f.state();
    assert_eq!(issue(&st, &deferred).status(), "deferred");
    assert_eq!(issue(&st, &started).status(), "in_progress");
    for uid in [&disputed, &disputed_parent] {
        let issue = issue(&st, uid);
        assert!(DONE.contains(&issue.status()), "{}", issue.status());
        assert!(st.disputed(issue, Field::Status));
    }
    assert_eq!(
        agree(&st),
        [
            "au-waits-deferred",
            "au-waits-started",
            "au-waits-disputed",
            "au-done-parent",
            "au-disputed-parent",
            "au-under-disputed",
        ]
    );
}

#[test]
fn only_an_epic_waits_for_its_children_and_nothing_inherits_that_wait() {
    let mut f = Fixture::new();
    let epic_ = epic(&mut f, "au-epic");
    let child = f.create("au-child");
    adopt(&mut f, &child, &epic_);
    let grandchild = f.create("au-grandchild");
    adopt(&mut f, &grandchild, &child);
    let plain = f.create("au-plain");
    let under_plain = f.create("au-under-plain");
    adopt(&mut f, &under_plain, &plain);
    let nested = epic(&mut f, "au-nested-epic");
    adopt(&mut f, &nested, &epic_);
    let under_nested = f.create("au-under-nested");
    adopt(&mut f, &under_nested, &nested);
    assert_eq!(agree(&f.state()), ["au-epic", "au-nested-epic"]);
    apply(&mut f, "close", &child, json!({}));
    assert_eq!(agree(&f.state()), ["au-epic", "au-nested-epic"]);
    apply(&mut f, "close", &under_nested, json!({}));
    assert_eq!(
        agree(&f.state()),
        ["au-epic"],
        "the nested epic is still open"
    );
    apply(&mut f, "delete", &nested, json!({}));
    assert!(agree(&f.state()).is_empty());
    status(&mut f, &child, "deferred");
    assert_eq!(agree(&f.state()), ["au-epic"]);
}

#[test]
fn claims_and_a_scope_restrict_what_is_listed_and_never_what_holds() {
    let mut f = Fixture::new();
    let gate = f.issue.clone();
    let root = f.create("au-root");
    let inside = f.create("au-inside");
    adopt(&mut f, &inside, &root);
    let deeper = f.create("au-deeper");
    adopt(&mut f, &deeper, &inside);
    let urgent = f.create("au-urgent");
    adopt(&mut f, &urgent, &root);
    apply(&mut f, "set", &urgent, fields(Field::Priority, json!(0)));
    let outsider = f.create("au-outsider");
    let twice = f.create("au-twice");
    adopt(&mut f, &twice, &root);
    adopt(&mut f, &twice, &outsider);
    let st = f.state();
    assert!(agree(&st).is_empty());
    assert_eq!(
        agree_beneath(&st, &root),
        ["au-urgent", "au-inside", "au-deeper", "au-twice"],
        "priority first, then creation, the root never among them"
    );
    wait(&mut f, &inside, &gate);
    wait(&mut f, &outsider, &gate);
    apply(
        &mut f,
        "claim",
        &urgent,
        json!({"mode": "online", "generation": 1}),
    );
    let st = f.state();
    assert_eq!(
        agree(&st),
        ["au-inside", "au-deeper", "au-outsider", "au-twice"]
    );
    assert!(issue(&st, &urgent).claim().is_some());
    assert!(agree_beneath(&st, &root).is_empty());
    assert!(agree_beneath(&st, &inside).is_empty());
    apply(&mut f, "close", &gate, json!({}));
    let st = f.state();
    assert_eq!(
        agree_beneath(&st, &root),
        ["au-inside", "au-deeper", "au-twice"]
    );
    assert_eq!(agree_beneath(&st, &inside), ["au-deeper"]);
    apply(
        &mut f,
        "claim",
        &inside,
        json!({"mode": "online", "generation": 1}),
    );
    let st = f.state();
    assert!(agree(&st).is_empty(), "a claim holds nothing");
    assert_eq!(agree_beneath(&st, &root), ["au-deeper", "au-twice"]);
    assert_eq!(agree_beneath(&st, &inside), ["au-deeper"]);
}

struct Dice(u64);

impl Dice {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) as usize) % n
    }
}

#[test]
fn random_graphs_agree_with_the_blocker_lists() {
    let mut ever_held = 0;
    for seed in 0..80_u64 {
        let mut dice = Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(1));
        let mut f = Fixture::new();
        let mut uids = vec![f.issue.clone()];
        for n in 1..30 {
            let key = format!("au-{n}");
            uids.push(if dice.below(4) == 0 {
                epic(&mut f, &key)
            } else {
                f.create(&key)
            });
        }
        let pick = |dice: &mut Dice, uids: &[String]| uids[dice.below(uids.len())].clone();
        for from in uids.clone() {
            for _ in 0..dice.below(3) {
                let to = pick(&mut dice, &uids);
                adopt(&mut f, &from, &to);
            }
            if dice.below(3) == 0 {
                let to = pick(&mut dice, &uids);
                wait(&mut f, &from, &to);
            }
        }
        for (n, uid_) in uids.clone().iter().enumerate() {
            match dice.below(9) {
                0 => apply(&mut f, "close", uid_, json!({})),
                1 => apply(&mut f, "delete", uid_, json!({})),
                2 => status(&mut f, uid_, "deferred"),
                3 => status(&mut f, uid_, "in_progress"),
                4 => dispute(&mut f, uid_, &n.to_string()),
                5 => apply(
                    &mut f,
                    "claim",
                    uid_,
                    json!({"mode": "online", "generation": 1}),
                ),
                _ => {}
            }
        }
        let st = f.state();
        ever_held += agree(&st).len();
        let root = pick(&mut dice, &uids);
        agree_beneath(&st, &root);
    }
    assert!(ever_held > 200, "the graphs hold something: {ever_held}");
}

#[test]
fn second_parent_blockers_hold_child() {
    let mut f = Fixture::new();
    let uid = f.issue.clone();
    let first = f.create("au-free-parent");
    let second = f.create("au-blocked-parent");
    let gate = f.create("au-gate");
    for (from, to, kind) in [
        (&uid, &first, "parent-child"),
        (&uid, &second, "parent-child"),
        (&second, &gate, "blocks"),
    ] {
        let last = f.last();
        f.event(
            "dep_add",
            Some(from),
            "seed",
            &[&last],
            json!({"to": (to.as_str()), "type": kind}),
        );
    }
    let st = f.state();
    let blockers: Vec<&str> = st
        .open_blockers(issue(&st, &uid))
        .iter()
        .map(|i| i.key())
        .collect();
    assert_eq!(blockers, ["au-gate"]);
}

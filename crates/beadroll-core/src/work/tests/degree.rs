use crate::json::{Object, Value};
use crate::projection::{Projection, Record};
use crate::replay::replay;
use crate::state::State;

use super::super::{Work, counted};
use super::{History, SMALL, applied, grows_linearly, id, key, one_at_a_time};

fn has_many(issues: usize) -> History {
    let mut history = History::new();
    for n in 1..issues {
        history.create(&key(n), &[], &[]);
    }
    let named: Vec<(String, &str)> = (1..issues).map(|n| (key(n), "blocks")).collect();
    history.create(&key(issues), &named, &[]);
    history
}

fn unbound(issues: usize) -> History {
    let mut history = History::new();
    for n in 1..issues {
        history.create(&key(n), &[], &[]);
    }
    let named: Vec<(String, &str)> = (1..issues).map(|n| (key(n), "blocks")).collect();
    let hub = history.create(&key(issues), &named, &[]);
    for n in 1..issues {
        let mut data = Object::new();
        data.insert("key".into(), Value::from(key(n)));
        data.insert("type".into(), Value::from("blocks"));
        history.add("dep_remove", Some(hub), data);
    }
    history
}

fn awaits_many(issues: usize) -> History {
    let mut history = History::new();
    let named: Vec<(String, &str)> = (2..=issues).map(|n| (key(n), "blocks")).collect();
    history.create(&key(1), &named, &[]);
    for n in 2..=issues {
        history.create(&key(n), &[], &[]);
    }
    history
}

fn edge(to: &str, kind: Option<&str>) -> Object {
    let mut data = Object::new();
    data.insert("to".into(), Value::from(to));
    if let Some(kind) = kind {
        data.insert("type".into(), Value::from(kind));
    }
    data
}

fn kind(n: usize) -> &'static str {
    ["blocks", "related", "parent-child"][n % 3]
}

fn added_removed_and_added_again(edges: usize) -> (History, u64) {
    let mut history = History::new();
    let hub = history.create("ex-hub", &[], &[]);
    let mut targets = Vec::new();
    for n in 0..edges {
        targets.push(if n % 2 == 0 {
            id(history.create(&key(n), &[], &[]))
        } else {
            format!("jira:OPS-{n}")
        });
    }
    for (n, to) in targets.iter().enumerate() {
        history.add("dep_add", Some(hub), edge(to, Some(kind(n))));
    }
    for (n, to) in targets.iter().enumerate() {
        let typed = (n % 4 < 2).then(|| kind(n));
        history.add("dep_remove", Some(hub), edge(to, typed));
    }
    for (n, to) in targets.iter().enumerate() {
        history.add("dep_add", Some(hub), edge(to, Some(kind(n))));
    }
    (history, hub)
}

fn edges_of(state: &State, key: &str) -> (usize, usize) {
    let issue = state.issues().find(|issue| issue.key() == key).unwrap();
    let readded = issue
        .deps()
        .tag_ids()
        .filter(|(_, ids)| ids.iter().len() > 1);
    (issue.deps().len(), readded.count())
}

#[test]
fn an_issue_given_many_edges_by_one_import_looks_at_each_once() {
    let (state, work) = counted(|| replay(has_many(SMALL).journal()).unwrap());
    assert_eq!(edges_of(&state, &key(SMALL)), (SMALL - 1, 0));
    assert!(work.of(Work::Probe) >= SMALL - 1, "{work:?}");
    grows_linearly(
        "replaying an import that names the key of every other issue",
        &[Work::Probe],
        |issues| has_many(issues).journal(),
        |journal| drop(replay(journal).unwrap()),
    );
}

#[test]
fn an_issues_imported_edges_removed_by_key_are_each_looked_at_once() {
    let state = unbound(SMALL).state();
    assert_eq!(
        edges_of(&state, &key(SMALL)),
        (0, 0),
        "every import removed"
    );
    grows_linearly(
        "replaying an import naming every other issue's key, each then removed by its key",
        &[Work::Probe],
        |issues| unbound(issues).journal(),
        |journal| drop(replay(journal).unwrap()),
    );
}

#[test]
fn an_issue_whose_import_awaits_many_keys_binds_each_by_looking_at_it_once() {
    let state = replay(awaits_many(SMALL).journal()).unwrap();
    assert_eq!(edges_of(&state, &key(1)), (SMALL - 1, 0));
    grows_linearly(
        "replaying an import awaiting the key of every other issue, each made later",
        &[Work::Probe],
        |issues| awaits_many(issues).journal(),
        |journal| drop(replay(journal).unwrap()),
    );
}

#[test]
fn edges_added_removed_and_added_again_to_one_issue_are_each_looked_at_once() {
    let (history, _) = added_removed_and_added_again(SMALL);
    let state = history.state();
    assert_eq!(edges_of(&state, "ex-hub"), (SMALL, 0));
    grows_linearly(
        "adding edges on issues and references to one issue, removing each and adding it again",
        &[Work::Probe],
        |edges| added_removed_and_added_again(edges).0.journal(),
        |journal| drop(replay(journal).unwrap()),
    );
}

fn read_back_with_more(edges: usize) -> (Projection, Vec<Record>) {
    let mut history = History::new();
    let hub = history.create("ex-hub", &[], &[]);
    let targets: Vec<String> = (0..2 * edges)
        .map(|n| id(history.create(&key(n), &[], &[])))
        .collect();
    for to in &targets[..edges] {
        history.add("dep_add", Some(hub), edge(to, Some("blocks")));
    }
    let held = history.events.len();
    let (encoded, _) = history.projection().encode(0);
    let texts = encoded.texts.clone();
    let mut projection = Projection::decode(encoded).unwrap();
    for to in &targets[edges..] {
        history.add("dep_add", Some(hub), edge(to, Some("blocks")));
    }
    let records = history.after(held);
    let state = projection.state_mut();
    let uid = crate::id::EventId::parse(&id(hub)).unwrap();
    for (uid, place) in state.wanted_texts([uid]) {
        let at = usize::try_from(place.at).unwrap();
        let bytes = &texts[at..][..place.len as usize];
        state.read_texts(uid, place, bytes).unwrap();
    }
    (projection, records)
}

#[test]
fn a_projection_read_back_gives_one_issue_many_more_edges_looking_at_each_once() {
    let (projection, records) = read_back_with_more(SMALL);
    let extended = applied(projection, records);
    assert_eq!(edges_of(extended.state(), "ex-hub"), (2 * SMALL, 0));
    grows_linearly(
        "a projection read back taking as many edges again for one issue, in one batch",
        &[Work::Probe],
        read_back_with_more,
        |(projection, records)| drop(applied(projection, records)),
    );
    grows_linearly(
        "the same, one edge a batch",
        &[Work::Probe],
        read_back_with_more,
        |(projection, records)| drop(one_at_a_time(projection, records)),
    );
}

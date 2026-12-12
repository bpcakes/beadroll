mod checkouts;
mod claims;
mod compat;
mod crashes;
mod graph;
mod integrity;
mod merges;
mod remotes;
mod renumbered;

use std::collections::BTreeMap;

use super::fixtures::machine_settings;
use beadroll_core::id::EventId;
use beadroll_core::journal::{Journal, JournalOrder, read_segment};
use beadroll_core::json::{Format, Value, write};
use beadroll_core::replay::replay;
use beadroll_store::{
    Workspace, claim_files, ensure_replica_id, load_journal, read_attempt, segment_files,
};
use beadroll_test_support::{Json, Machine, Run, Sandbox, converge, json_ids};

pub(crate) struct TwoMachines {
    pub(crate) a: Machine,
    pub(crate) b: Machine,
    pub(crate) x: String,
    pub(crate) y: String,
}

pub(crate) fn two_machines_with(
    sandbox: &Sandbox,
    make: fn(&Sandbox, &str) -> Machine,
) -> TwoMachines {
    let a = make(sandbox, "a").initialized("ex");
    let x = a.create_with("Issue X", &["-d", "original"]);
    let y = a.create("Issue Y");
    a.bead(["sync"]);
    let b = make(sandbox, "b").synced();
    TwoMachines { a, b, x, y }
}

pub(crate) fn two_machines(sandbox: &Sandbox) -> TwoMachines {
    two_machines_with(sandbox, Machine::new)
}

fn offline_child(machine: &Machine, title: &str, parent: &str) -> String {
    machine.create_with(title, &["--parent", parent, "--offline"])
}

#[track_caller]
fn first_child(machine: &Machine, title: &str, parent: &str) -> String {
    let child = machine.create_with(title, &["--parent", parent]);
    assert_eq!(child, format!("{parent}.1"));
    child
}

fn sync_renames(machine: &Machine) -> Vec<(String, String)> {
    let report = machine.bead(["sync"]).expect("a sync report");
    report["renamed"]
        .as_array()
        .expect("renames")
        .iter()
        .map(|row| {
            let key = |name: &str| row[name].as_str().expect("a key").to_owned();
            (key("from"), key("to"))
        })
        .collect()
}

pub(crate) fn settle(machines: &[&Machine]) {
    converge(machines);
    let views: Vec<String> = machines
        .iter()
        .map(|m| {
            let listed = m.bead(["list", "--all", "--limit", "0"]).unwrap();
            let ids = json_ids(&listed["issues"]);
            let shown = m
                .bead(std::iter::once("show".to_owned()).chain(ids))
                .unwrap();
            write(&shown, Format::SORTED_ASCII).unwrap()
        })
        .collect();
    assert!(
        views.iter().all(|v| *v == views[0]),
        "machines disagree on claims or conflicts"
    );
}

pub(crate) fn owner(issue: &Json) -> &str {
    let owner = issue["claim"]["owner"].as_str();
    owner.unwrap_or_else(|| panic!("no claim owner in {issue:?}"))
}

pub(crate) fn column(rows: &Json, key: &str) -> Vec<Json> {
    let rows = rows
        .as_array()
        .unwrap_or_else(|| panic!("not a list: {rows:?}"));
    rows.iter().map(|row| row[key].clone()).collect()
}

pub(crate) fn length(list: &Json) -> usize {
    let items = list
        .as_array()
        .unwrap_or_else(|| panic!("not a list: {list:?}"));
    items.len()
}

pub(crate) fn sorted_codes(runs: &[Run]) -> Vec<i32> {
    let mut codes: Vec<i32> = runs.iter().map(Run::returncode).collect();
    codes.sort_unstable();
    codes
}

fn view(journal: Journal) -> String {
    let st = replay(journal).unwrap();
    let mut issues: Vec<_> = st.issues().collect();
    issues.sort_by(|a, b| a.key().cmp(b.key()));
    let export = Value::Array(
        st.hydrated()
            .unwrap()
            .export_records()
            .into_iter()
            .map(Value::from)
            .collect(),
    );
    let details = Value::Array(
        issues
            .iter()
            .map(|i| Value::from(st.detail(i.hydrated().unwrap())))
            .collect(),
    );
    write(&Value::Array(vec![export, details]), Format::SORTED_ASCII).unwrap()
}

#[test]
fn replay_does_not_depend_on_delivery_order() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, x, y } = two_machines(&sandbox);
    let c = Machine::new(&sandbox, "c").synced();
    a.bead(["update", &x, "--priority", "0", "--add-label", "one"]);
    b.bead([
        "update",
        &x,
        "--priority",
        "3",
        "--remove-label",
        "one",
        "--notes",
        "from b",
    ]);
    c.bead(["update", &x, "--priority", "4"]);
    c.bead(["create", "child", "--parent", &y]);
    b.bead(["create", "other child", "--parent", &y]);
    a.bead(["claim", &y]);
    b.bead(["claim", &y, "--offline"]);
    settle(&[&a, &b, &c]);
    a.bead(["update", &x, "--notes", "after seeing everything"]);
    a.bead(["sync"]);

    let settings = machine_settings(&a);
    let store = a.store();
    let id = store.file_name().unwrap().to_str().unwrap();
    let ws = Workspace::new(settings.clone(), id, None, None, Default::default()).unwrap();
    let journal = load_journal(&ws).unwrap();
    let expected = view(journal.clone());
    let segments = segment_files(&ws).unwrap().into_iter();
    let mut written: BTreeMap<EventId, Value> = BTreeMap::new();
    for event in segments.flat_map(|path| read_segment(&std::fs::read(path).unwrap(), "", None)) {
        written.insert(
            EventId::parse(event["id"].as_str().unwrap()).unwrap(),
            event,
        );
    }
    let ownership: Vec<Value> = (claim_files(&ws).unwrap().iter())
        .flat_map(|path| read_attempt(path, None))
        .collect();
    let mut replicas: Vec<String> = journal.settled().unwrap().order().keys().cloned().collect();
    let mut orders = Vec::new();
    permutations(&mut replicas, 0, &mut orders);
    assert_eq!(orders.len(), 6);
    for order in orders {
        let mut shuffled = Journal::new();
        for replica in order.iter().chain(&order) {
            for id in &journal.settled().unwrap().order()[replica] {
                shuffled.add(written[id].clone(), replica, "", JournalOrder::Sequenced);
            }
            for event in &ownership {
                if event["replica"].as_str() == Some(replica.as_str()) {
                    shuffled.add(event.clone(), replica, "", JournalOrder::Attempt);
                }
            }
        }
        assert_eq!(view(shuffled), expected);
    }
    let own = ensure_replica_id(&settings).unwrap();
    let mut partial = Journal::new();
    for id in &journal.settled().unwrap().order()[own.as_str()] {
        partial.add(
            written[id].clone(),
            own.as_str(),
            "",
            JournalOrder::Sequenced,
        );
    }
    let st = replay(partial).unwrap();
    assert!(!st.pending().is_empty());
    let waiting: Vec<String> = st
        .pending()
        .iter()
        .map(|id| write(&written[id], Format::SPACED).unwrap())
        .collect();
    assert!(waiting.join(" ").contains("after seeing everything"));
}

fn permutations(items: &mut Vec<String>, at: usize, out: &mut Vec<Vec<String>>) {
    if at == items.len() {
        out.push(items.clone());
        return;
    }
    for next in at..items.len() {
        let chosen = items.remove(next);
        items.insert(at, chosen);
        permutations(items, at + 1, out);
        let chosen = items.remove(at);
        items.insert(next, chosen);
    }
}

use std::collections::{BTreeMap, BTreeSet};

use beadroll_test_support::{Json, Machine, json_id, parse_json};

use crate::stress::{json_file, status_disputed};

pub(super) fn exported_keys(export: &str) -> Vec<String> {
    let mut keys: Vec<String> = (export.lines())
        .map(|line| json_id(&parse_json(line).expect("an exported record")))
        .collect();
    keys.sort();
    keys
}

pub(super) fn check_claims(
    wave: usize,
    details: &Json,
    expected: &BTreeMap<String, Option<String>>,
) {
    for issue in details.as_array().expect("bead show prints a list") {
        if let Some(want) = expected.get(&json_id(issue)) {
            let held = issue
                .get("claim")
                .filter(|claim| claim.truthy())
                .map(json_id);
            assert_eq!(
                held.as_ref(),
                want.as_ref(),
                "ownership model mismatch, wave {wave}: {issue:?}"
            );
        }
    }
}

pub(super) fn expected_ready(wave: usize, details: &Json) -> BTreeSet<String> {
    let issues = details.as_array().expect("bead show prints a list");
    let by_id: BTreeMap<String, &Json> =
        issues.iter().map(|issue| (json_id(issue), issue)).collect();
    let done = |issue: &Json| {
        matches!(issue["status"].as_str(), Some("closed" | "tombstone")) && !status_disputed(issue)
    };
    let blocks = |edge: &Json| {
        let blocker = edge["id"].as_str().and_then(|key| by_id.get(key));
        edge["dependency_type"].as_str() == Some("blocks") && blocker.is_some_and(|b| !done(b))
    };
    let mut ready = BTreeSet::new();
    for (key, issue) in &by_id {
        let edges = issue["dependencies"].as_array().unwrap_or_default();
        let blocked = !done(issue) && edges.iter().any(blocks);
        let shown = issue["blocked"].as_bool();
        let mismatch = format!("wave {wave}: {key} blocker oracle mismatch");
        assert_eq!(shown, Some(blocked), "{mismatch}");
        let open = issue["status"].as_str() == Some("open");
        if open && !blocked && !issue["claim"].truthy() && !status_disputed(issue) {
            ready.insert(key.clone());
        }
    }
    ready
}

pub(super) fn settled(wave: usize, machine: &Machine, ready: &BTreeSet<String>) -> i64 {
    let name = machine.name();
    let offered = machine.ready();
    assert_eq!(&offered, ready, "wave {wave}: {name} ready mismatch");
    let info = machine.bead(["info"]).expect("an info report");
    let quiet = !info["integrity"].truthy() && !info["waiting_events"].truthy();
    assert!(quiet, "wave {wave}: {name} {info:?}");
    let marker = json_file(&machine.store().join("unconfirmed.json"));
    assert!(!marker.is_some_and(|m| m.truthy()), "wave {wave}: {name}");
    info["events"].as_i64().expect("a count of events")
}

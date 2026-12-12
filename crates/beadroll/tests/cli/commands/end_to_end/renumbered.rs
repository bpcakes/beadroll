use beadroll_test_support::{Json, Machine, code, json, json_id, json_line, parse_json};

use super::{TwoMachines, first_child, offline_child, settle, sync_renames, two_machines_with};

fn two_machines(sandbox: &beadroll_test_support::Sandbox) -> TwoMachines {
    two_machines_with(sandbox, crate::rust_only)
}

fn keys(machine: &Machine) -> std::collections::BTreeMap<String, String> {
    let listed = machine.bead(["list", "--all", "--limit", "0"]).unwrap();
    (listed["issues"].as_array().unwrap().iter())
        .map(|issue| (issue["title"].as_str().unwrap().to_owned(), json_id(issue)))
        .collect()
}

#[track_caller]
fn assert_parent(machine: &Machine, key: &str, parent: &str) -> Json {
    let shown = machine.show(key);
    assert_eq!(shown["parent"].as_str(), Some(parent), "{key}: {shown:?}");
    shown
}

fn keys_name_their_parents(machines: &[&Machine]) -> std::collections::BTreeMap<String, String> {
    let first = keys(machines[0]);
    for machine in machines {
        let listed = keys(machine);
        assert_eq!(listed, first, "the machines disagree");
        for key in listed.values() {
            let Some((parent, number)) = key.rsplit_once('.') else {
                continue;
            };
            if !number.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            assert_parent(machine, key, parent);
        }
    }
    first
}

#[test]
fn a_child_follows_its_parents_rename() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, x, .. } = two_machines(&sandbox);
    let first = first_child(&a, "on a", &x);
    let made = offline_child(&b, "on b", &x);
    let grand = offline_child(&b, "under b's", &made);
    assert_eq!(grand, format!("{first}.1"));
    let renamed = sync_renames(&b);
    let second = format!("{x}.2");
    assert_eq!(
        renamed,
        [
            (first.clone(), second.clone()),
            (format!("{first}.1"), format!("{second}.1"))
        ]
    );
    settle(&[&a, &b]);
    for machine in [&a, &b] {
        let shown = assert_parent(machine, &format!("{second}.1"), &second);
        assert_eq!(shown["title"].as_str(), Some("under b's"));
    }
    let next = a.create_with("next on a", &["--parent", &first]);
    assert_eq!(next, format!("{first}.1"), "a's child skipped a number");
}

#[test]
fn a_grandchild_follows_its_parent_that_followed() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, x, .. } = two_machines(&sandbox);
    a.bead(["create", "A", "--parent", &x]);
    let mut parent = x.clone();
    for title in ["B", "C", "G"] {
        parent = offline_child(&b, title, &parent);
    }
    assert_eq!(parent, format!("{x}.1.1.1"));
    settle(&[&a, &b]);
    for machine in [&a, &b] {
        let held = keys(machine);
        let keys = ["B", "C", "G"].map(|title| held[title].clone());
        assert_eq!(
            keys,
            [".2", ".2.1", ".2.1.1"].map(|tail| format!("{x}{tail}"))
        );
        assert_parent(machine, &keys[2], &keys[1]);
    }
}

#[test]
fn a_child_follows_the_parent_its_writer_meant_among_renames() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, x, .. } = two_machines(&sandbox);
    let c = crate::rust_only(&sandbox, "c").synced();
    offline_child(&a, "on a", &x);
    offline_child(&b, "on b", &x);
    b.bead(["sync"]);
    offline_child(&c, "on c", &x);
    c.bead(["sync"]);
    assert_eq!(c.show(&format!("{x}.1"))["title"].as_str(), Some("on b"));
    first_child(&c, "under b's", &format!("{x}.1"));
    settle(&[&a, &b, &c]);
    let held = keys(&a);
    let (parent, child) = (held["on b"].clone(), held["under b's"].clone());
    assert_eq!(
        child,
        format!("{parent}.1"),
        "the child follows another sibling"
    );
    for machine in [&a, &b, &c] {
        assert_parent(machine, &child, &parent);
    }
}

#[test]
fn a_child_does_not_follow_a_rename_its_writer_saw_made() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, x, .. } = two_machines(&sandbox);
    let (c, d) = (
        crate::rust_only(&sandbox, "c"),
        crate::rust_only(&sandbox, "d"),
    );
    let titled = |machine: &Machine, title: &str| keys(machine)[title].clone();
    a.bead(["create", "A", "--parent", &x]);
    let on_b = offline_child(&b, "B", &x);
    offline_child(&b, "R", &on_b);
    c.bead(["sync"]);
    d.bead(["sync"]);
    let a_key = format!("{x}.1");
    offline_child(&c, "H", &a_key);
    offline_child(&d, "S", &a_key);
    b.bead(["sync"]);
    d.bead(["sync"]);
    assert_eq!(titled(&d, "R"), format!("{x}.2.1"));
    assert_eq!(titled(&d, "S"), format!("{x}.1.1"));
    offline_child(&d, "W", &format!("{x}.1.1"));
    c.bead(["sync"]);
    d.bead(["sync"]);
    settle(&[&a, &b, &c, &d]);
    for machine in [&a, &b, &c, &d] {
        let (s_key, w_key) = (titled(machine, "S"), titled(machine, "W"));
        assert_eq!(
            w_key,
            format!("{s_key}.1"),
            "W follows another issue than S"
        );
        assert_parent(machine, &w_key, &s_key);
    }
}

#[test]
fn a_grandchild_follows_its_parent_past_a_key_its_writer_saw_held_otherwise() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b: c, x, .. } = two_machines(&sandbox);
    offline_child(&c, "C", &x);
    offline_child(&a, "A1", &x);
    let second = offline_child(&a, "A2", &x);
    offline_child(&a, "G", &second);
    settle(&[&a, &c]);
    let keys = keys_name_their_parents(&[&a, &c]);
    assert_eq!(keys["G"], format!("{}.1", keys["A2"]));
}

#[test]
fn a_child_follows_a_parent_renamed_twice() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, x, .. } = two_machines(&sandbox);
    let c = crate::rust_only(&sandbox, "c").synced();
    offline_child(&c, "Z", &x);
    a.bead(["create", "H", "--parent", &x]);
    offline_child(&b, "B", &x);
    b.bead(["sync"]);
    let renamed = keys(&b)["B"].clone();
    assert_eq!(renamed, format!("{x}.2"));
    offline_child(&b, "G", &renamed);
    settle(&[&a, &b, &c]);
    let keys = keys_name_their_parents(&[&a, &b, &c]);
    assert_eq!(keys["G"], format!("{}.1", keys["B"]));
}

#[test]
fn a_grandchild_follows_its_own_subtree_among_renames_of_its_key() {
    let sandbox = crate::sandbox();
    let TwoMachines { a: b, b: c, x, .. } = two_machines(&sandbox);
    let d = crate::rust_only(&sandbox, "d").synced();
    offline_child(&b, "H0", &x);
    offline_child(&c, "H1", &x);
    c.bead(["sync"]);
    let s = offline_child(&d, "S", &x);
    offline_child(&d, "S1", &s);
    d.bead(["sync"]);
    let seen = keys(&d);
    let child = offline_child(&d, "C", &seen["H1"]);
    offline_child(&d, "G", &child);
    b.bead(["sync"]);
    settle(&[&b, &c, &d]);
    let keys = keys_name_their_parents(&[&b, &c, &d]);
    assert_eq!(keys["C"], format!("{}.1", keys["H1"]));
    assert_eq!(keys["G"], format!("{}.1", keys["C"]));
}

fn stage_rename(a: &Machine, b: &Machine, c: &Machine, parent: &str) {
    offline_child(a, "A1", parent);
    c.create_with("H", &["--parent", parent]);
    let made = offline_child(b, "B", parent);
    offline_child(b, "C", &made);
}

#[test]
fn a_sync_reports_a_key_renamed_again() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, x, .. } = two_machines(&sandbox);
    let c = crate::rust_only(&sandbox, "c").synced();
    stage_rename(&a, &b, &c, &x);
    b.bead(["sync"]);
    let had = keys(&b);
    assert_eq!(had["C"], format!("{x}.2.1"));
    a.bead(["sync"]);
    let reported = sync_renames(&b);
    let now = keys(&b);
    for title in ["B", "C"] {
        let renamed = (had[title].clone(), now[title].clone());
        assert!(
            reported.contains(&renamed),
            "{title}: {renamed:?} not in {reported:?}"
        );
    }
    assert_eq!(now["C"], format!("{}.1", now["B"]));
}

#[test]
fn a_sync_reports_a_key_held_again() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, x, .. } = two_machines(&sandbox);
    let (c, d) = (
        crate::rust_only(&sandbox, "c"),
        crate::rust_only(&sandbox, "d"),
    );
    c.bead(["sync"]);
    d.bead(["sync"]);
    stage_rename(&a, &b, &c, &x);
    d.bead(["sync"]);
    let imported = format!("{x}.2.1");
    let file = sandbox.root().join("i.jsonl");
    let id = imported.clone();
    let record = json!({
        "id": id, "title": "I", "status": "open", "priority": 2, "issue_type": "task",
        "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
    });
    std::fs::write(&file, json_line(&record)).unwrap();
    d.bead(["import", file.to_str().unwrap(), "--offline"]);
    b.bead(["sync"]);
    d.bead(["sync"]);
    assert_eq!(
        keys(&d)["I"],
        format!("{x}.2.2"),
        "C did not displace the import"
    );
    a.bead(["sync"]);
    let reported = sync_renames(&d);
    assert_eq!(keys(&d)["I"], imported);
    let back = (format!("{x}.2.2"), imported);
    assert!(reported.contains(&back), "{back:?} not in {reported:?}");
}

#[test]
fn a_childs_create_names_its_parent_among_its_causes() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a").initialized("ex");
    let parent = a.create("P");
    let q_key = a.create("Q");
    offline_child(&a, "C", &parent);
    let events: Vec<_> = beadroll_test_support::segments(&a.store())
        .iter()
        .flat_map(|path| crate::fixtures::events(path))
        .collect();
    let create_of = |key: &str| {
        (events.iter())
            .find(|e| e["op"] == Json::from("create") && e["data"]["key"] == Json::from(key))
            .unwrap_or_else(|| panic!("no create of {key}"))
            .clone()
    };
    let parent_id = create_of(&parent)["id"].clone();
    let child = create_of(&format!("{parent}.1"));
    assert_eq!(child["data"]["parent"], parent_id);
    let q = create_of(&q_key);
    assert_eq!(child["deps"], Json::Array(vec![q["id"].clone(), parent_id]));
}

#[test]
fn a_child_follows_its_parent_after_a_peer_relays_it() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, x, .. } = two_machines(&sandbox);
    let older = Machine::new(&sandbox, "older").synced();
    older.bead(["create", "Q", "--parent", &x]);
    let parent = offline_child(&a, "P", &x);
    offline_child(&a, "C", &parent);
    a.bead(["sync"]);
    assert_eq!(keys(&a)["P"], format!("{x}.2"), "P gave way to Q");
    older.bead(["sync"]);
    let relayed = keys(&older)["C"].clone();
    older.bead(["comments", "add", &relayed, "relayed by an older peer"]);
    older.bead(["sync"]);
    b.bead(["sync"]);
    let relay = sandbox.bare("relay.git");
    let relay = relay.to_str().unwrap();
    older.bead(["sync", "--remote", relay]);
    let c = crate::rust_only(&sandbox, "c");
    c.bead(["sync", "--remote", relay]);
    let fresh = keys(&c);
    let shown = assert_parent(&c, &fresh["C"], &fresh["P"]);
    let texts: Vec<&str> = (shown["comments"].as_array().expect("its comments").iter())
        .filter_map(|comment| comment["text"].as_str())
        .collect();
    assert_eq!(texts, ["relayed by an older peer"], "{shown:?}");
    for machine in [&a, &b, &c] {
        machine.bead(["sync"]);
        let now = keys(machine);
        assert_eq!(now["C"], format!("{}.1", now["P"]), "{now:?}");
        assert_parent(machine, &now["C"], &now["P"]);
    }
}

#[test]
fn issue_not_found_reports_unique_rename() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, x, .. } = two_machines(&sandbox);
    first_child(&a, "on a x", &x);
    let b_x1 = offline_child(&b, "on b x", &x);
    let b_x11 = offline_child(&b, "grand b x", &b_x1);
    assert_eq!(b_x11, format!("{x}.1.1"));
    settle(&[&a, &b]);

    let held_x = keys(&b);
    let renamed_x = &held_x["grand b x"];
    let uid_x = b.show(renamed_x)["uid"].as_str().unwrap().to_owned();
    let missing_unique = b.run(["show", &b_x11, "--json"]);
    assert_eq!(missing_unique.returncode(), 1, "{}", missing_unique.stdout);
    assert_eq!(code(&missing_unique), "ISSUE_NOT_FOUND");
    let unique_err = parse_json(&missing_unique.stderr).unwrap();
    assert_eq!(unique_err["error"]["retryable"], Json::Bool(false));
    let details = &unique_err["error"]["details"];
    assert_eq!(details["requested"].as_str(), Some(b_x11.as_str()));
    assert_eq!(details["renamed_to"].as_str(), Some(renamed_x.as_str()));
    assert_eq!(details["uid"].as_str(), Some(uid_x.as_str()));
    assert!(details["replica"].as_str().is_some(), "{unique_err:?}");
    assert!(details.get("candidates").is_none(), "{unique_err:?}");
}

#[test]
fn issue_not_found_reports_ambiguous_rename_candidates() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, y, .. } = two_machines(&sandbox);
    let c = crate::rust_only(&sandbox, "c").synced();

    first_child(&a, "on a y", &y);
    let b_y1 = offline_child(&b, "on b y", &y);
    let b_y11 = offline_child(&b, "grand b y", &b_y1);
    assert_eq!(b_y11, format!("{y}.1.1"));
    let c_y1 = offline_child(&c, "on c y", &y);
    let c_y11 = offline_child(&c, "grand c y", &c_y1);
    assert_eq!(c_y11, format!("{y}.1.1"));
    settle(&[&a, &b, &c]);

    let held_y = keys(&a);
    let mut expected: Vec<(String, String)> = ["grand b y", "grand c y"]
        .into_iter()
        .map(|title| {
            let id = held_y[title].clone();
            let uid = a.show(&id)["uid"].as_str().unwrap().to_owned();
            (id, uid)
        })
        .collect();
    expected.sort();

    let bare = b_y11.strip_prefix("ex-").unwrap();
    for query in [b_y11.as_str(), bare] {
        assert_ambiguous_rename(&a, query, &expected);
    }
}

fn assert_ambiguous_rename(machine: &Machine, query: &str, expected: &[(String, String)]) {
    let missing = machine.run(["show", query, "--json"]);
    assert_eq!(missing.returncode(), 1, "{}", missing.stdout);
    assert_eq!(code(&missing), "ISSUE_NOT_FOUND");
    let err = parse_json(&missing.stderr).unwrap();
    assert_eq!(err["error"]["retryable"], Json::Bool(false));
    let details = &err["error"]["details"];
    assert_eq!(details["requested"].as_str(), Some(query));
    assert!(details.get("renamed_to").is_none(), "{err:?}");
    assert!(details.get("uid").is_none(), "{err:?}");
    let candidates = details["candidates"].as_array().expect("candidates array");
    let got: Vec<(String, String)> = candidates
        .iter()
        .map(|entry| {
            assert!(entry["replica"].as_str().is_some(), "{entry:?}");
            (
                entry["id"].as_str().unwrap().to_owned(),
                entry["uid"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(got, expected, "{err:?}");
    let hint = err["error"]["hint"].as_str().expect("hint present");
    assert!(hint.contains("details.candidates"), "{hint}");
    for (id, _) in expected {
        assert!(hint.contains(id), "{hint}");
    }
}

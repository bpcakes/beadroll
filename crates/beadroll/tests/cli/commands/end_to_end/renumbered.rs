use beadroll_test_support::{Json, Machine, code, json, json_id, json_line, parse_json};

use super::{TwoMachines, settle, two_machines_with};

fn two_machines(sandbox: &beadroll_test_support::Sandbox) -> TwoMachines {
    two_machines_with(sandbox, crate::rust_only)
}

fn keys(machine: &Machine) -> std::collections::BTreeMap<String, String> {
    let listed = machine.bead(["list", "--all", "--limit", "0"]).unwrap();
    (listed["issues"].as_array().unwrap().iter())
        .map(|issue| (issue["title"].as_str().unwrap().to_owned(), json_id(issue)))
        .collect()
}

fn reported_renames(report: &Json) -> Vec<(String, String)> {
    (report["renamed"].as_array().unwrap().iter())
        .map(|row| {
            let key = |name: &str| row[name].as_str().unwrap().to_owned();
            (key("from"), key("to"))
        })
        .collect()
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
            let shown = machine.show(key);
            assert_eq!(shown["parent"].as_str(), Some(parent), "{key}: {shown:?}");
        }
    }
    first
}

fn offline(machine: &Machine, title: &str, parent: &str) -> String {
    json_id(
        &machine
            .bead(["create", title, "--parent", parent, "--offline"])
            .unwrap(),
    )
}

#[test]
fn a_child_follows_its_parents_rename() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, x, .. } = two_machines(&sandbox);
    let first = format!("{x}.1");
    assert_eq!(
        json_id(&a.bead(["create", "on a", "--parent", &x]).unwrap()),
        first
    );
    let made = json_id(
        &b.bead(["create", "on b", "--parent", &x, "--offline"])
            .unwrap(),
    );
    let grand = json_id(
        &b.bead(["create", "under b's", "--parent", &made, "--offline"])
            .unwrap(),
    );
    assert_eq!(grand, format!("{first}.1"));
    let report = b.bead(["sync"]).unwrap();
    let renamed: Vec<(String, String)> = reported_renames(&report);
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
        assert_eq!(
            machine.show(&format!("{second}.1"))["title"].as_str(),
            Some("under b's")
        );
        assert_eq!(
            machine.show(&format!("{second}.1"))["parent"].as_str(),
            Some(second.as_str())
        );
    }
    let next = json_id(&a.bead(["create", "next on a", "--parent", &first]).unwrap());
    assert_eq!(next, format!("{first}.1"), "a's child skipped a number");
}

#[test]
fn a_grandchild_follows_its_parent_that_followed() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, x, .. } = two_machines(&sandbox);
    a.bead(["create", "A", "--parent", &x]);
    let mut parent = x.clone();
    for title in ["B", "C", "G"] {
        let made = b.bead(["create", title, "--parent", &parent, "--offline"]);
        parent = json_id(&made.unwrap());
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
        let shown = machine.show(&keys[2]);
        assert_eq!(
            shown["parent"].as_str(),
            Some(keys[1].as_str()),
            "{shown:?}"
        );
    }
}

#[test]
fn a_child_follows_the_parent_its_writer_meant_among_renames() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, x, .. } = two_machines(&sandbox);
    let c = crate::rust_only(&sandbox, "c");
    c.bead(["sync"]);
    a.bead(["create", "on a", "--parent", &x, "--offline"]);
    b.bead(["create", "on b", "--parent", &x, "--offline"]);
    b.bead(["sync"]);
    c.bead(["create", "on c", "--parent", &x, "--offline"]);
    c.bead(["sync"]);
    assert_eq!(c.show(&format!("{x}.1"))["title"].as_str(), Some("on b"));
    let under = ["create", "under b's", "--parent", &format!("{x}.1")];
    assert_eq!(json_id(&c.bead(under).unwrap()), format!("{x}.1.1"));
    settle(&[&a, &b, &c]);
    let held = keys(&a);
    let (parent, child) = (held["on b"].clone(), held["under b's"].clone());
    assert_eq!(
        child,
        format!("{parent}.1"),
        "the child follows another sibling"
    );
    for machine in [&a, &b, &c] {
        let shown = machine.show(&child);
        assert_eq!(shown["parent"].as_str(), Some(parent.as_str()), "{shown:?}");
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
    let on_b = json_id(
        &b.bead(["create", "B", "--parent", &x, "--offline"])
            .unwrap(),
    );
    b.bead(["create", "R", "--parent", &on_b, "--offline"]);
    c.bead(["sync"]);
    d.bead(["sync"]);
    let a_key = format!("{x}.1");
    c.bead(["create", "H", "--parent", &a_key, "--offline"]);
    d.bead(["create", "S", "--parent", &a_key, "--offline"]);
    b.bead(["sync"]);
    d.bead(["sync"]);
    assert_eq!(titled(&d, "R"), format!("{x}.2.1"));
    assert_eq!(titled(&d, "S"), format!("{x}.1.1"));
    let under = ["create", "W", "--parent", &format!("{x}.1.1"), "--offline"];
    d.bead(under);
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
        let shown = machine.show(&w_key);
        assert_eq!(shown["parent"].as_str(), Some(s_key.as_str()), "{shown:?}");
    }
}

#[test]
fn a_grandchild_follows_its_parent_past_a_key_its_writer_saw_held_otherwise() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b: c, x, .. } = two_machines(&sandbox);
    offline(&c, "C", &x);
    offline(&a, "A1", &x);
    let second = offline(&a, "A2", &x);
    offline(&a, "G", &second);
    settle(&[&a, &c]);
    let keys = keys_name_their_parents(&[&a, &c]);
    assert_eq!(keys["G"], format!("{}.1", keys["A2"]));
}

#[test]
fn a_child_follows_a_parent_renamed_twice() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, x, .. } = two_machines(&sandbox);
    let c = crate::rust_only(&sandbox, "c");
    c.bead(["sync"]);
    offline(&c, "Z", &x);
    a.bead(["create", "H", "--parent", &x]);
    offline(&b, "B", &x);
    b.bead(["sync"]);
    let renamed = keys(&b)["B"].clone();
    assert_eq!(renamed, format!("{x}.2"));
    offline(&b, "G", &renamed);
    settle(&[&a, &b, &c]);
    let keys = keys_name_their_parents(&[&a, &b, &c]);
    assert_eq!(keys["G"], format!("{}.1", keys["B"]));
}

#[test]
fn a_grandchild_follows_its_own_subtree_among_renames_of_its_key() {
    let sandbox = crate::sandbox();
    let TwoMachines { a: b, b: c, x, .. } = two_machines(&sandbox);
    let d = crate::rust_only(&sandbox, "d");
    d.bead(["sync"]);
    offline(&b, "H0", &x);
    offline(&c, "H1", &x);
    c.bead(["sync"]);
    let s = offline(&d, "S", &x);
    offline(&d, "S1", &s);
    d.bead(["sync"]);
    let seen = keys(&d);
    let child = offline(&d, "C", &seen["H1"]);
    offline(&d, "G", &child);
    b.bead(["sync"]);
    settle(&[&b, &c, &d]);
    let keys = keys_name_their_parents(&[&b, &c, &d]);
    assert_eq!(keys["C"], format!("{}.1", keys["H1"]));
    assert_eq!(keys["G"], format!("{}.1", keys["C"]));
}

#[test]
fn a_sync_reports_a_key_renamed_again() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, x, .. } = two_machines(&sandbox);
    let c = crate::rust_only(&sandbox, "c");
    c.bead(["sync"]);
    offline(&a, "A1", &x);
    c.bead(["create", "H", "--parent", &x]);
    let made = offline(&b, "B", &x);
    offline(&b, "C", &made);
    b.bead(["sync"]);
    let had = keys(&b);
    assert_eq!(had["C"], format!("{x}.2.1"));
    a.bead(["sync"]);
    let report = b.bead(["sync"]).unwrap();
    let reported: Vec<(String, String)> = reported_renames(&report);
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
    offline(&a, "A1", &x);
    c.bead(["create", "H", "--parent", &x]);
    let made = offline(&b, "B", &x);
    offline(&b, "C", &made);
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
    let report = d.bead(["sync"]).unwrap();
    assert_eq!(keys(&d)["I"], imported);
    let reported: Vec<(String, String)> = reported_renames(&report);
    let back = (format!("{x}.2.2"), imported);
    assert!(reported.contains(&back), "{back:?} not in {reported:?}");
}

#[test]
fn a_childs_create_names_its_parent_among_its_causes() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let parent = json_id(&a.bead(["create", "P"]).unwrap());
    let q_key = json_id(&a.bead(["create", "Q"]).unwrap());
    a.bead(["create", "C", "--parent", &parent, "--offline"]);
    let mut events = Vec::new();
    for segment in beadroll_test_support::segments(&a.store()) {
        let text = std::fs::read_to_string(&segment).unwrap();
        events.extend(
            text.lines()
                .map(|line| beadroll_test_support::parse_json(line).unwrap()),
        );
    }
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
    let older = Machine::new(&sandbox, "older");
    older.bead(["sync"]);
    older.bead(["create", "Q", "--parent", &x]);
    let parent = offline(&a, "P", &x);
    offline(&a, "C", &parent);
    a.bead(["sync"]);
    assert_eq!(keys(&a)["P"], format!("{x}.2"), "P gave way to Q");
    older.bead(["sync"]);
    let relayed = keys(&older)["C"].clone();
    older.bead(["comments", "add", &relayed, "relayed by an older peer"]);
    older.bead(["sync"]);
    b.bead(["sync"]);
    let relay = sandbox.root().join("relay.git");
    beadroll_test_support::git(["init", "-q", "--bare", relay.to_str().unwrap()], None);
    let relay = relay.to_str().unwrap();
    older.bead(["sync", "--remote", relay]);
    let c = crate::rust_only(&sandbox, "c");
    c.bead(["sync", "--remote", relay]);
    let fresh = keys(&c);
    let shown = c.show(&fresh["C"]);
    assert_eq!(
        shown["parent"].as_str(),
        Some(fresh["P"].as_str()),
        "{shown:?}"
    );
    let texts: Vec<&str> = (shown["comments"].as_array().expect("its comments").iter())
        .filter_map(|comment| comment["text"].as_str())
        .collect();
    assert_eq!(texts, ["relayed by an older peer"], "{shown:?}");
    for machine in [&a, &b, &c] {
        machine.bead(["sync"]);
        let now = keys(machine);
        assert_eq!(now["C"], format!("{}.1", now["P"]), "{now:?}");
        let shown = machine.show(&now["C"]);
        assert_eq!(
            shown["parent"].as_str(),
            Some(now["P"].as_str()),
            "{shown:?}"
        );
    }
}

#[test]
fn issue_not_found_reports_unique_rename() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, x, .. } = two_machines(&sandbox);
    let a_x1 = json_id(&a.bead(["create", "on a x", "--parent", &x]).unwrap());
    assert_eq!(a_x1, format!("{x}.1"));
    let b_x1 = offline(&b, "on b x", &x);
    let b_x11 = offline(&b, "grand b x", &b_x1);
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
    let c = crate::rust_only(&sandbox, "c");
    c.bead(["sync"]);

    let a_y1 = json_id(&a.bead(["create", "on a y", "--parent", &y]).unwrap());
    assert_eq!(a_y1, format!("{y}.1"));
    let b_y1 = offline(&b, "on b y", &y);
    let b_y11 = offline(&b, "grand b y", &b_y1);
    assert_eq!(b_y11, format!("{y}.1.1"));
    let c_y1 = offline(&c, "on c y", &y);
    let c_y11 = offline(&c, "grand c y", &c_y1);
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

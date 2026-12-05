use std::collections::BTreeSet;

use beadroll_test_support::{Json, Machine, code, git, json, json_id, pool_map};

use super::{TwoMachines, column, settle, two_machines};

fn texts(values: &[Json]) -> BTreeSet<String> {
    let text = |value: &Json| {
        value
            .as_str()
            .unwrap_or_else(|| panic!("{value:?}"))
            .to_owned()
    };
    values.iter().map(text).collect()
}

#[test]
fn two_machines_converge_and_flag_what_both_changed() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, x, y } = two_machines(&sandbox);
    assert_eq!(b.show(&x)["description"].as_str(), Some("original"));
    a.bead([
        "update",
        &x,
        "--title",
        "title from a",
        "--priority",
        "0",
        "--add-label",
        "from-a",
    ]);
    a.bead(["comments", "add", &x, "note from a"]);
    b.bead([
        "update",
        &x,
        "--description",
        "body from b",
        "--priority",
        "3",
        "--add-label",
        "from-b",
    ]);
    b.bead(["comments", "add", &x, "note from b"]);
    b.bead(["close", &y, "--reason", "done on b"]);
    a.bead(["comments", "add", &y, "late note from a"]);
    settle(&[&a, &b]);
    for machine in [&a, &b] {
        let issue = machine.show(&x);
        assert_eq!(issue["title"].as_str(), Some("title from a"));
        assert_eq!(issue["description"].as_str(), Some("body from b"));
        assert_eq!(issue["priority"].as_i64(), Some(3));
        let flagged = issue["conflicts"].as_object().unwrap();
        let flagged: BTreeSet<&str> = flagged.keys().map(String::as_str).collect();
        assert_eq!(flagged, BTreeSet::from(["priority"]));
        let values = column(&issue["conflicts"]["priority"], "value");
        assert_eq!(values, [0, 3].map(Json::from));
        assert_eq!(issue["labels"], json!(["from-a", "from-b"]));
        let comments = column(&issue["comments"], "text");
        assert_eq!(comments, ["note from a", "note from b"].map(Json::from));
        let closed = machine.show(&y);
        assert_eq!(closed["status"].as_str(), Some("closed"));
        let comments = column(&closed["comments"], "text");
        assert_eq!(comments, [Json::from("late note from a")]);
        let listed = machine.bead(["list"]).unwrap();
        assert_eq!(listed["issues"][0]["conflicted"], json!(["priority"]));
    }
    a.bead(["update", &x, "--priority", "1"]);
    settle(&[&a, &b]);
    for machine in [&a, &b] {
        assert_eq!(machine.show(&x)["priority"].as_i64(), Some(1));
        assert!(machine.show(&x).get("conflicts").is_none());
    }
    for cwd in [a.checkout(), b.checkout()] {
        assert_eq!(git(["status", "--porcelain"], Some(cwd)), "");
        let branches = git(["branch", "-a"], Some(cwd));
        assert_eq!(branches.matches("beads").count(), 0, "{branches}");
    }
}

#[test]
fn an_edit_made_after_seeing_another_is_not_a_conflict() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, x, .. } = two_machines(&sandbox);
    a.bead(["update", &x, "--priority", "0"]);
    a.bead(["sync"]);
    b.bead(["sync"]);
    b.bead(["update", &x, "--priority", "3"]);
    settle(&[&a, &b]);
    for machine in [&a, &b] {
        assert_eq!(machine.show(&x)["priority"].as_i64(), Some(3));
        assert!(machine.show(&x).get("conflicts").is_none());
    }
}

#[test]
fn removing_a_label_only_removes_what_the_remover_saw() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, x, .. } = two_machines(&sandbox);
    a.bead(["update", &x, "--add-label", "urgent"]);
    settle(&[&a, &b]);
    b.bead(["update", &x, "--add-label", "urgent"]);
    a.bead(["update", &x, "--remove-label", "urgent"]);
    settle(&[&a, &b]);
    assert_eq!(a.show(&x)["labels"], json!(["urgent"]));
    a.bead(["update", &x, "--remove-label", "urgent"]);
    settle(&[&a, &b]);
    assert!(b.show(&x).get("labels").is_none());
}

#[test]
fn status_disagreement_holds_dependents_until_settled() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, x, y } = two_machines(&sandbox);
    a.bead(["dep", "add", &y, &x]);
    settle(&[&a, &b]);
    a.bead(["close", &x, "--reason", "done"]);
    b.bead(["update", &x, "--status", "deferred"]);
    settle(&[&a, &b]);
    for machine in [&a, &b] {
        let values = column(&machine.show(&x)["conflicts"]["status"], "value");
        let expected = BTreeSet::from(["closed", "deferred"].map(String::from));
        assert_eq!(texts(&values), expected);
        assert_eq!(machine.ready(), BTreeSet::new());
    }
    assert_eq!(code(&a.run(["claim", &x, "--json"])), "STATUS_CONFLICT");
    a.bead(["close", &x, "--reason", "confirmed done"]);
    settle(&[&a, &b]);
    for machine in [&a, &b] {
        assert!(machine.show(&x).get("conflicts").is_none());
        assert_eq!(machine.ready(), BTreeSet::from([y.clone()]));
    }
}

#[test]
fn same_child_number_on_two_machines_is_renumbered_identically() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, x, .. } = two_machines(&sandbox);
    let (first, second) = (format!("{x}.1"), format!("{x}.2"));
    let on_a = ["create", "child made on a", "--parent", &x, "--offline"];
    assert_eq!(json_id(&a.bead(on_a).unwrap()), first);
    let on_b = ["create", "child made on b", "--parent", &x, "--offline"];
    assert_eq!(json_id(&b.bead(on_b).unwrap()), first);
    a.bead(["sync"]);
    let report = b.bead(["sync"]).unwrap();
    let renamed: Vec<(Json, Json)> = report["renamed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["from"].clone(), r["to"].clone()))
        .collect();
    let expected = (Json::from(first.as_str()), Json::from(second.as_str()));
    assert_eq!(renamed, [expected]);
    settle(&[&a, &b]);
    for machine in [&a, &b] {
        let made_on_a = machine.show(&first);
        assert_eq!(made_on_a["title"].as_str(), Some("child made on a"));
        let made_on_b = machine.show(&second);
        assert_eq!(made_on_b["title"].as_str(), Some("child made on b"));
        assert_eq!(machine.show(&second)["parent"].as_str(), Some(x.as_str()));
    }
}

#[test]
fn an_online_child_answers_the_key_its_publish_settled() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, x, .. } = two_machines(&sandbox);
    let first = format!("{x}.1");
    assert_eq!(
        json_id(&a.bead(["create", "on a", "--parent", &x]).unwrap()),
        first
    );
    let made = b.bead(["create", "on b", "--parent", &x]).unwrap();
    let key = json_id(&made);
    assert_ne!(
        key, first,
        "b's create answered the key of a's child: {made:?}"
    );
    assert_eq!(b.show(&key)["title"].as_str(), Some("on b"));
    let silent = b.run(["create", "also on b", "--parent", &x, "--silent"]);
    assert_eq!(
        b.show(silent.stdout.trim())["title"].as_str(),
        Some("also on b")
    );
}

#[test]
fn closes_with_different_reasons_are_a_conflict_a_new_close_settles() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, x, .. } = two_machines(&sandbox);
    let after = json_id(&a.bead(["create", "after x"]).unwrap());
    a.bead(["dep", "add", &after, &x]);
    b.bead(["sync"]);
    a.bead(["close", &x, "-r", "fixed in abc", "--offline"]);
    b.bead(["close", &x, "-r", "duplicate of another"]);
    settle(&[&a, &b]);
    let shown = a.show(&x);
    let reasons: Vec<&str> = (shown["conflicts"]["status"].as_array())
        .unwrap_or_else(|| panic!("no status conflict: {shown:?}"))
        .iter()
        .map(|alternative| alternative["close_reason"].as_str().unwrap())
        .collect();
    assert_eq!(reasons.len(), 2, "{shown:?}");
    assert!(reasons.contains(&"fixed in abc") && reasons.contains(&"duplicate of another"));
    let ready = a.bead(["ready"]).unwrap();
    let ready: Vec<String> = ready.as_array().unwrap().iter().map(json_id).collect();
    assert!(!ready.contains(&after), "{after} is ready: {ready:?}");
    a.bead(["close", &x, "-r", "fixed in abc; the other is a duplicate"]);
    settle(&[&a, &b]);
    for machine in [&a, &b] {
        let shown = machine.show(&x);
        assert!(shown.get("conflicts").is_none(), "{shown:?}");
        assert_eq!(
            shown["close_reason"],
            json!("fixed in abc; the other is a duplicate")
        );
    }
}

#[test]
fn deletes_with_different_reasons_are_one_tombstone() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, x, .. } = two_machines(&sandbox);
    let after = json_id(&a.bead(["create", "after x"]).unwrap());
    a.bead(["dep", "add", &after, &x]);
    b.bead(["sync"]);
    a.bead(["delete", &x, "-r", "a duplicate", "--offline"]);
    b.bead(["delete", &x, "-r", "obsolete"]);
    settle(&[&a, &b]);
    assert!(a.show(&x).get("conflicts").is_none(), "{:?}", a.show(&x));
    assert!(
        a.ready().contains(&after),
        "{after} is held behind a deleted issue"
    );
}

#[test]
fn closes_with_the_same_reason_agree() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, x, .. } = two_machines(&sandbox);
    a.bead(["close", &x, "-r", "done", "--offline"]);
    b.bead(["close", &x, "-r", "done"]);
    settle(&[&a, &b]);
    let shown = a.show(&x);
    assert!(shown.get("conflicts").is_none(), "{shown:?}");
}

#[test]
fn concurrent_sync_from_three_machines_all_succeed() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, .. } = two_machines(&sandbox);
    let c = Machine::new(&sandbox, "c");
    c.bead(["sync"]);
    for machine in [&a, &b, &c] {
        for n in 0..3 {
            let title = format!("{} item {n}", machine.name());
            machine.bead(["create", &title]);
        }
    }
    let codes = pool_map(3, &[&a, &b, &c], |m| m.run(["sync", "--json"]).returncode());
    assert_eq!(codes, [0, 0, 0]);
    settle(&[&a, &b, &c]);
    let listed = a.bead(["list", "--limit", "0"]).unwrap();
    assert_eq!(listed["total"].as_i64(), Some(11));
}

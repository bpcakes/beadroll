use std::collections::BTreeSet;

use beadroll_test_support::{Json, Machine, code, json_id};

use super::{TwoMachines, settle, two_machines};

#[test]
fn readiness_follows_the_rule_br_uses() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let create = |args: &[&str]| json_id(&a.bead(args).unwrap());
    let gate = create(&["create", "prerequisite"]);
    let epic = create(&["create", "epic", "-t", "epic"]);
    let feature = create(&[
        "create",
        "feature with a subtask",
        "-t",
        "feature",
        "--parent",
        &epic,
        "--deps",
        &gate,
    ]);
    let subtask = create(&["create", "subtask", "--parent", &feature]);
    let plain = create(&["create", "plain parent", "-t", "feature"]);
    a.bead(["create", "its child", "--parent", &plain]);
    assert!(!a.ready().contains(&epic));
    assert!(a.ready().contains(&plain));
    assert!(!a.ready().contains(&feature));
    assert!(!a.ready().contains(&subtask));
    a.bead(["close", &gate, "--reason", "done"]);
    let ready = a.ready();
    assert!(
        BTreeSet::from([feature, subtask.clone()]).is_subset(&ready),
        "{ready:?}"
    );
    let cycle = a.run(["dep", "add", &subtask, &epic, "--json"]);
    assert_eq!(code(&cycle), "CYCLE");
}

#[test]
fn cycle_formed_by_a_merge_is_reported_and_never_ready() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, x, y } = two_machines(&sandbox);
    a.bead(["dep", "add", &x, &y]);
    assert_eq!(code(&a.run(["dep", "add", &y, &x, "--json"])), "CYCLE");
    b.bead(["dep", "add", &y, &x]);
    settle(&[&a, &b]);
    for machine in [&a, &b] {
        let cycles = machine.bead(["dep", "cycles"]).unwrap();
        assert_eq!(cycles["count"].as_i64(), Some(1));
        assert_eq!(machine.bead(["ready"]), Some(Json::Array(Vec::new())));
    }
}

#[test]
fn a_parent_change_cannot_form_a_loop() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, x, y, .. } = two_machines(&sandbox);
    let own = a.run(["update", &x, "--parent", &x, "--json"]);
    assert_eq!(code(&own), "CYCLE");
    a.bead(["update", &y, "--parent", &x]);
    let around = a.run(["update", &x, "--parent", &y, "--json"]);
    assert_eq!(code(&around), "CYCLE");
    let cycles = a.bead(["dep", "cycles"]).unwrap();
    assert_eq!(cycles["count"].as_i64(), Some(0));
}

#[test]
fn a_new_issue_cannot_close_a_loop_through_its_parent() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let x = json_id(&a.bead(["create", "x"]).expect("x"));
    let y = json_id(&a.bead(["create", "y"]).expect("y"));
    a.bead(["dep", "add", &y, &x]);
    let as_dependency = format!("parent-child:{x},blocks:{y}");
    let blocking = format!("blocks:{y}");
    let ways: [&[&str]; 2] = [
        &["create", "new", "--deps", &as_dependency, "--json"],
        &[
            "create", "new", "--parent", &x, "--deps", &blocking, "--json",
        ],
    ];
    for args in ways {
        let looped = a.run(args);
        assert_eq!(code(&looped), "CYCLE", "{args:?}: {}", looped.stdout);
        let cycles = a.bead(["dep", "cycles"]).expect("the cycles");
        assert_eq!(cycles["count"].as_i64(), Some(0), "{args:?}: {cycles:?}");
    }
}

#[test]
fn dep_answers_with_the_action_word_it_was_given() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let x = json_id(&a.bead(["create", "x"]).unwrap());
    let y = json_id(&a.bead(["create", "y"]).unwrap());
    for (word, removing) in [
        ("add", false),
        ("remove", true),
        ("add", false),
        ("rm", true),
    ] {
        let answer = a.bead(["dep", word, &x, &y]).expect("an answer");
        assert_eq!(answer["action"], Json::from(word), "{answer:?}");
        assert_eq!(
            answer["depends_on_id"],
            Json::from(y.as_str()),
            "{answer:?}"
        );
        let listed = a.bead(["dep", "list", &x]).expect("a list");
        let depends = listed["dependencies"]
            .as_array()
            .map_or(0, |rows| rows.len());
        assert_eq!(depends, usize::from(!removing), "{word}: {listed:?}");
    }
}

#[test]
fn an_empty_dependency_type_is_no_type_given() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let x = json_id(&a.bead(["create", "x"]).unwrap());
    let y = json_id(&a.bead(["create", "y"]).unwrap());
    let depends = |a: &Machine| -> Vec<String> {
        let listed = a.bead(["dep", "list", &x]).expect("a list");
        let rows = listed["dependencies"].as_array().unwrap_or_default();
        (rows.iter())
            .map(|row| {
                row["dependency_type"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect()
    };
    a.bead(["dep", "add", &x, &y, "--type", ""]);
    assert_eq!(depends(&a), ["blocks"]);
    a.bead(["dep", "remove", &x, &y, "--type", ""]);
    assert_eq!(
        depends(&a),
        Vec::<String>::new(),
        "the edge was not taken back"
    );
}

#[test]
fn removing_a_dependency_that_is_not_there_is_refused() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let x = json_id(&a.bead(["create", "x"]).unwrap());
    let y = json_id(&a.bead(["create", "y"]).unwrap());
    let events = |a: &Machine| a.bead(["info"]).unwrap()["events"].clone();
    let before = events(&a);
    let none = a.run(["dep", "remove", &x, &y, "--json"]);
    assert_eq!(code(&none), "VALIDATION", "{}", none.stderr);
    assert!(
        none.stderr.contains("does not depend on"),
        "{}",
        none.stderr
    );
    a.bead(["dep", "add", &x, &y]);
    let wrong = a.run(["dep", "remove", &x, &y, "--type", "related", "--json"]);
    assert_eq!(code(&wrong), "VALIDATION", "{}", wrong.stderr);
    let listed = a.bead(["dep", "list", &x]).expect("a list");
    assert_eq!(
        listed["dependencies"].as_array().map(<[_]>::len),
        Some(1),
        "the edge was lost"
    );
    a.bead(["dep", "remove", &x, &y]);
    let removed = a.run(["dep", "remove", &x, &y, "--json"]);
    assert_eq!(
        code(&removed),
        "VALIDATION",
        "a second removal: {}",
        removed.stderr
    );
    assert_eq!(events(&a).as_i64(), before.as_i64().map(|n| n + 2));
}

#[test]
fn blocked_lists_an_issue_whose_ending_is_disputed() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, x, y: gate } = super::two_machines(&sandbox);
    a.bead(["dep", "add", &x, &gate]);
    super::settle(&[&a, &b]);
    a.bead(["close", &x, "--reason", "done here", "--offline"]);
    b.bead(["delete", &x, "--reason", "not needed", "--offline"]);
    super::settle(&[&a, &b]);
    for machine in [&a, &b] {
        let shown = machine.show(&x);
        assert!(shown.get("conflicts").is_some(), "not disputed: {shown:?}");
        let status = shown["status"].as_str().unwrap_or_default();
        assert!(["closed", "tombstone"].contains(&status), "{shown:?}");
        assert_eq!(shown["blocked"], Json::Bool(true), "{shown:?}");
        let blocked = machine
            .bead(["blocked"])
            .expect("bead blocked prints a list");
        let listed: Vec<&str> = (blocked.as_array().expect("a list").iter())
            .filter_map(|row| row["id"].as_str())
            .collect();
        assert_eq!(listed, [x.as_str()], "{shown:?} {blocked:?}");
    }
}

#[test]
fn a_loop_through_an_inherited_prerequisite_is_refused() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let made = |title: &str| json_id(&a.bead(["create", title]).unwrap());
    let (x, y) = (made("x"), made("y"));
    a.bead(["dep", "add", &x, &y]);
    let refused = [
        a.run(["update", &y, "--parent", &x, "--json"]),
        a.run(["dep", "add", &y, &x, "--type", "parent-child", "--json"]),
    ];
    for run in &refused {
        assert_eq!(code(run), "CYCLE", "{}", run.stderr);
    }
    let parent = made("parent");
    let child = json_id(&a.bead(["create", "child", "--parent", &parent]).unwrap());
    let grandchild = json_id(
        &a.bead(["create", "grandchild", "--parent", &child])
            .unwrap(),
    );
    for target in [&child, &grandchild] {
        let run = a.run(["dep", "add", &parent, target, "--json"]);
        assert_eq!(code(&run), "CYCLE", "{target}: {}", run.stderr);
    }
    let other = made("other");
    let moved = a.run(["update", &other, "--parent", &parent, "--json"]);
    assert_eq!(moved.returncode(), 0, "{}", moved.stderr);
    let blocked = a.bead(["blocked"]).unwrap();
    for row in blocked.as_array().unwrap() {
        let id = json_id(row);
        assert!(
            !row["blocked_by"]
                .as_array()
                .unwrap()
                .contains(&Json::from(id.as_str())),
            "{id} waits for itself"
        );
    }
}

#[test]
fn dep_tree_json_gives_each_row_as_data() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let made = |title: &str| json_id(&a.bead(["create", title]).unwrap());
    let (top, left, right, shared) = (made("top"), made("left"), made("right"), made("shared"));
    for (from, to) in [
        (&top, &left),
        (&top, &right),
        (&left, &shared),
        (&right, &shared),
    ] {
        a.bead(["dep", "add", from, to]);
    }
    let tree = a.bead(["dep", "tree", &top]).unwrap();
    let nodes = tree["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), tree["tree"].as_array().unwrap().len());
    let rows: Vec<(String, i64, bool)> = (nodes.iter())
        .map(|node| {
            (
                json_id(node),
                node["depth"].as_i64().unwrap(),
                node.get("again").is_some(),
            )
        })
        .collect();
    assert_eq!(rows[0], (top, 0, false));
    assert_eq!(
        rows.iter().filter(|(id, _, _)| *id == shared).count(),
        2,
        "{rows:?}"
    );
    assert!(
        rows.iter()
            .any(|(id, depth, again)| *id == shared && *depth == 2 && *again),
        "{rows:?}"
    );
    assert!(
        nodes.iter().all(|node| node["status"].as_str().is_some()),
        "{nodes:?}"
    );
}

#[test]
fn a_loop_is_judged_on_the_graph_as_it_will_be() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let made = |title: &str, parent: Option<&str>| {
        let mut args = vec!["create", title];
        if let Some(parent) = parent {
            args.extend(["--parent", parent]);
        }
        json_id(&a.bead(args).unwrap())
    };
    let c = made("c", None);
    let d = made("d", Some(&c));
    let p = made("p", None);
    a.bead(["dep", "add", &p, &d]);
    let moved = a.run(["update", &c, "--parent", &p, "--json"]);
    assert_eq!(
        code(&moved),
        "CYCLE",
        "c would wait on its own child d: {}",
        moved.stderr
    );
    let g = made("g", None);
    let h = made("h", Some(&g));
    let i = made("i", None);
    a.bead(["dep", "add", &g, &i]);
    let looped = a.run(["dep", "add", &i, &h, "--json"]);
    assert_eq!(
        code(&looped),
        "CYCLE",
        "h inherits i from g: {}",
        looped.stderr
    );
    let p1 = made("p1", None);
    let k = made("k", Some(&p1));
    let p2 = made("p2", None);
    a.bead(["dep", "add", &p2, &p1]);
    let moved = a.run(["update", &k, "--parent", &p2, "--json"]);
    assert_eq!(
        moved.returncode(),
        0,
        "k leaves p1 for p2: {}",
        moved.stderr
    );
    let blocked = a.bead(["blocked"]).unwrap();
    for row in blocked.as_array().unwrap() {
        let id = json_id(row);
        let held = row["blocked_by"].as_array().unwrap();
        assert!(
            !held.contains(&Json::from(id.as_str())),
            "{id} waits for itself"
        );
    }
}

#[test]
fn a_new_issue_under_two_parents_that_close_a_loop_is_refused() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let made = |title: &str| json_id(&a.bead(["create", title]).unwrap());
    let (p1, p2, x) = (made("p1"), made("p2"), made("x"));
    a.bead(["dep", "add", &p2, &x]);
    a.bead(["dep", "add", &x, &p1]);
    let deps = format!("parent-child:{p2}");
    let under = a.run(["create", "n", "--parent", &p1, "--deps", &deps, "--json"]);
    assert_eq!(code(&under), "CYCLE", "{}", under.stderr);
    let both = format!("parent-child:{p1},parent-child:{p2}");
    let named = a.run(["create", "n3", "--deps", &both, "--json"]);
    assert_eq!(code(&named), "CYCLE", "{}", named.stderr);
    let (q1, q2) = (made("q1"), made("q2"));
    let fine = format!("parent-child:{q2}");
    let ok = a.run(["create", "m", "--parent", &q1, "--deps", &fine, "--json"]);
    assert_eq!(
        ok.returncode(),
        0,
        "two parents with no loop: {}",
        ok.stderr
    );
}

#[test]
fn only_dep_cycles_takes_blocking_only() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let x = json_id(&a.bead(["create", "x"]).unwrap());
    let y = json_id(&a.bead(["create", "y"]).unwrap());
    let z = json_id(&a.bead(["create", "z"]).unwrap());
    a.bead(["dep", "add", &x, &y]);
    let events = || a.bead(["info"]).unwrap()["events"].clone();
    let before = events();
    let forms: [&[&str]; 7] = [
        &["dep", &x],
        &["dep", "list", &x],
        &["dep", "tree", &x],
        &["dep", "add", &x, &z],
        &["dep", "add", &x, &z, "--type", "related"],
        &["dep", "remove", &x, &y],
        &["dep", "rm", &x, &y],
    ];
    for form in forms {
        let args = || form.iter().copied().chain(["--blocking-only"]);
        let refused = a.run(args().chain(["--json"]));
        assert_eq!(code(&refused), "VALIDATION", "{form:?}: {}", refused.stderr);
        assert!(refused.stdout.is_empty(), "{form:?}: {}", refused.stdout);
        let human = a.run(args());
        assert_eq!(human.returncode(), 1, "{form:?}: {}", human.stdout);
        assert!(
            human
                .stderr
                .contains("--blocking-only requires bead dep cycles"),
            "{form:?}: {}",
            human.stderr
        );
    }
    assert_eq!(events(), before, "a refused form wrote");
    let listed = a.bead(["dep", "list", &x]).expect("a list");
    assert_eq!(listed["dependencies"].as_array().map(<[_]>::len), Some(1));
    let cycles = a
        .bead(["dep", "cycles", "--blocking-only"])
        .expect("cycles");
    assert_eq!(cycles["count"], Json::from(0), "{cycles:?}");
}

use beadroll_test_support::{Json, Machine, Sandbox, json};

use super::fixtures::{create, linked_record as issue, machine, ok};

const PLAIN: &str = "Nothing is ready";

fn tracker(sandbox: &Sandbox, rows: &[Json]) -> Machine {
    let a = Machine::new(sandbox, "a");
    let rows = sandbox.records("issues.jsonl", rows);
    a.bead(["init", "--prefix", "ex", "--import", rows.to_str().unwrap()]);
    a
}

fn ready(machine: &Machine, args: &[&str]) -> String {
    let args: Vec<&str> = [&["ready"][..], args].concat();
    let said = ok(machine, &args);
    said.lines().next().unwrap_or_default().to_owned()
}

fn rows(machine: &Machine, command: &str, member: Option<&str>) -> usize {
    let listed = machine.bead([command]).expect("a list");
    let listed = member.map_or(&listed, |member| &listed[member]);
    listed.as_array().expect("a list").len()
}

fn assert_json_is_the_empty_array(machine: &Machine, args: &[&str]) {
    let args: Vec<&str> = [&["ready"][..], args].concat();
    assert_eq!(machine.bead(&args), Some(json!([])), "{args:?}");
}

#[test]
fn ready_with_only_blocked_work_says_how_many_issues_are_blocked() {
    let sandbox = crate::sandbox();
    let a = tracker(
        &sandbox,
        &[
            issue("ex-1", json!({}), &[], &["ex-2"]),
            issue("ex-2", json!({}), &[], &["ex-1"]),
            issue("ex-3", json!({}), &[], &["ex-4"]),
            issue("ex-4", json!({"status": "deferred"}), &[], &[]),
        ],
    );
    assert_eq!(ready(&a, &[]), "Nothing is ready: 3 blocked (bead blocked)");
    assert_eq!(rows(&a, "blocked", None), 3);
    assert_eq!(rows(&a, "claims", Some("claims")), 0);
    assert_json_is_the_empty_array(&a, &[]);
}

#[test]
fn ready_with_only_held_work_says_how_many_issues_are_held() {
    let sandbox = crate::sandbox();
    let rows_of = ["ex-1", "ex-2", "ex-3"].map(|key| issue(key, json!({}), &[], &[]));
    let a = tracker(&sandbox, &rows_of);
    let other = a.cmd(["claim", "ex-1"]).thread("another-thread").run();
    assert_eq!(other.returncode(), 0, "{}", other.stderr);
    a.bead(["claim", "ex-2"]);
    assert_eq!(a.ready().len(), 1);
    a.bead(["claim", "ex-3", "--offline"]);
    assert_eq!(ready(&a, &[]), "Nothing is ready: 3 held (bead claims)");
    assert_eq!(rows(&a, "claims", Some("claims")), 3);
    assert_eq!(rows(&a, "blocked", None), 0);
    assert_json_is_the_empty_array(&a, &[]);
}

#[test]
fn an_issue_both_blocked_and_held_is_counted_as_blocked_and_as_held() {
    let sandbox = crate::sandbox();
    let a = tracker(
        &sandbox,
        &[
            issue("ex-1", json!({}), &[], &[]),
            issue("ex-2", json!({}), &[], &["ex-1"]),
            issue("ex-3", json!({}), &[], &["ex-1"]),
        ],
    );
    let other = a.cmd(["claim", "ex-1"]).thread("another-thread").run();
    assert_eq!(other.returncode(), 0, "{}", other.stderr);
    assert_eq!(
        ready(&a, &[]),
        "Nothing is ready: 2 blocked (bead blocked), 1 held (bead claims)"
    );
    a.bead(["claim", "ex-2"]);
    assert_eq!(
        ready(&a, &[]),
        "Nothing is ready: 2 blocked (bead blocked), 2 held (bead claims)"
    );
    assert_eq!(rows(&a, "blocked", None), 2);
    assert_eq!(rows(&a, "claims", Some("claims")), 2);
    assert_json_is_the_empty_array(&a, &[]);
}

#[test]
fn an_epic_waiting_for_its_children_is_counted_as_blocked() {
    let sandbox = crate::sandbox();
    let a = tracker(
        &sandbox,
        &[
            issue("ex-e", json!({"issue_type": "epic"}), &[], &[]),
            issue("ex-c", json!({}), &["ex-e"], &[]),
        ],
    );
    assert_eq!(a.ready().len(), 1);
    a.bead(["claim", "ex-c"]);
    assert_eq!(
        ready(&a, &[]),
        "Nothing is ready: 1 blocked (bead blocked), 1 held (bead claims)"
    );
    assert_eq!(rows(&a, "blocked", None), 1);
}

#[test]
fn an_issue_kept_back_by_its_status_alone_is_counted_apart() {
    let sandbox = crate::sandbox();
    let a = tracker(
        &sandbox,
        &[
            issue("ex-1", json!({"status": "in_progress"}), &[], &[]),
            issue("ex-2", json!({"status": "blocked"}), &[], &[]),
            issue("ex-3", json!({}), &[], &[]),
        ],
    );
    let b = Machine::new(&sandbox, "b");
    b.bead(["sync"]);
    a.bead(["update", "ex-3", "--status", "deferred", "--offline"]);
    b.bead(["update", "ex-3", "--status", "open", "--offline"]);
    for machine in [&a, &b, &a] {
        machine.bead(["sync"]);
    }
    let shown = a.show("ex-3");
    assert_eq!(shown["status"].as_str(), Some("open"));
    assert!(shown["conflicts"].get("status").is_some(), "{shown:?}");
    assert_eq!(
        ready(&a, &[]),
        "Nothing is ready: 3 not open or disputed (bead list)"
    );
    assert_eq!(rows(&a, "blocked", None), 0);
    assert_eq!(rows(&a, "claims", Some("claims")), 0);
    assert_eq!(rows(&a, "list", Some("issues")), 3);
}

#[test]
fn ready_with_no_open_work_says_only_that_nothing_is_ready() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    assert_eq!(ok(&a, &["ready"]).trim_end(), PLAIN);
    assert_json_is_the_empty_array(&a, &[]);
    let done = json!({"status": "closed", "closed_at": "2026-01-02T00:00:00Z"});
    let rows_of = [
        issue("ex-1", done, &[], &[]),
        issue("ex-2", json!({"status": "deferred"}), &[], &[]),
        issue("ex-3", json!({"status": "deferred"}), &[], &["ex-2"]),
    ];
    let more = sandbox.records("more.jsonl", &rows_of);
    a.bead(["import", more.to_str().unwrap()]);
    assert_eq!(rows(&a, "list", Some("issues")), 0);
    assert_eq!(ok(&a, &["ready"]).trim_end(), PLAIN);
    assert_json_is_the_empty_array(&a, &[]);
}

#[test]
fn the_counts_are_of_the_scope_and_under_the_filters_given() {
    let sandbox = crate::sandbox();
    let a = tracker(
        &sandbox,
        &[
            issue("ex-g", json!({}), &[], &[]),
            issue("ex-a", json!({"issue_type": "epic"}), &[], &[]),
            issue("ex-a1", json!({"issue_type": "bug"}), &["ex-a"], &["ex-g"]),
            issue("ex-a2", json!({"labels": ["front"]}), &["ex-a"], &[]),
            issue("ex-a3", json!({"priority": 0}), &["ex-a2"], &["ex-g"]),
            issue("ex-b", json!({}), &[], &[]),
            issue(
                "ex-b1",
                json!({"status": "closed", "closed_at": "2026-01-02T00:00:00Z"}),
                &["ex-b"],
                &[],
            ),
        ],
    );
    let other = a.cmd(["claim", "ex-a2"]).thread("another-thread").run();
    assert_eq!(other.returncode(), 0, "{}", other.stderr);
    let everywhere = ok(&a, &["ready"]);
    assert_eq!(everywhere.lines().count(), 2, "{everywhere}");
    assert!(!everywhere.contains("Nothing is ready"), "{everywhere}");
    let beneath = "Nothing is ready: 2 blocked (bead blocked), 1 held (bead claims)";
    let children = "Nothing is ready: 1 blocked (bead blocked), 1 held (bead claims)";
    let blocked = "Nothing is ready: 1 blocked (bead blocked)";
    let held = "Nothing is ready: 1 held (bead claims)";
    let asked: [(&[&str], &str); 11] = [
        (&["ex-a"], beneath),
        (&["--epic", "ex-a"], beneath),
        (&["--parent", "ex-a"], children),
        (&["--parent", "ex-a2"], blocked),
        (&["-t", "bug"], blocked),
        (&["ex-a", "-t", "bug"], blocked),
        (&["-l", "front"], held),
        (&["-p", "0"], blocked),
        (&["ex-b"], PLAIN),
        (&["ex-a3"], PLAIN),
        (&["ex-a", "-t", "chore"], PLAIN),
    ];
    for (args, said) in asked {
        assert_eq!(ready(&a, args), said, "ready {args:?}");
        assert_json_is_the_empty_array(&a, args);
    }
}

#[test]
fn a_limit_that_leaves_every_ready_issue_out_is_not_answered_with_why_nothing_is_ready() {
    let sandbox = crate::sandbox();
    let a = tracker(
        &sandbox,
        &[
            issue("ex-1", json!({}), &[], &[]),
            issue("ex-2", json!({}), &[], &[]),
            issue("ex-3", json!({}), &[], &["ex-1"]),
        ],
    );
    assert_eq!(
        ok(&a, &["ready", "--limit", "-2"]).trim_end(),
        "2 issues not shown (--limit 0 shows them)"
    );
    let page = ok(&a, &["ready", "--limit", "1"]);
    let page: Vec<&str> = page.lines().collect();
    assert_eq!(page.len(), 2, "{page:#?}");
    assert_eq!(page[1], "1 issue not shown (--limit 0 shows it)");
    a.bead(["claim", "ex-1", "ex-2"]);
    let why = "Nothing is ready: 1 blocked (bead blocked), 2 held (bead claims)";
    for limit in ["0", "1", "-1"] {
        assert_eq!(
            ok(&a, &["ready", "--limit", limit]).trim_end(),
            why,
            "{limit}"
        );
    }
}

#[test]
fn uncontested_explains_contested_epic_exclusion_for_ready_and_claim_next() {
    let sandbox = crate::sandbox();
    let b = machine(&sandbox, "b");
    let epic = create(&b, &["Contested epic", "--type", "epic"]);
    let peer_task = create(&b, &["Peer task", "--parent", &epic]);
    let sib_task = create(&b, &["Sibling task", "--parent", &epic]);
    let _grand = create(&b, &["Grandchild task", "--parent", &sib_task]);
    b.bead(["claim", &peer_task]);

    let c = Machine::new(&sandbox, "c");
    c.bead(["sync"]);
    let uncontested_json = c.bead(["ready", &epic, "--uncontested"]).unwrap();
    assert!(
        uncontested_json.as_array().unwrap().is_empty(),
        "epic, sibling, and grandchild must all be excluded under --uncontested: {uncontested_json:?}"
    );

    let ready_human = c.run(["ready", &epic, "--uncontested"]);
    ready_human.assert_ok();
    assert!(
        ready_human
            .stdout
            .contains("in contested epics (--uncontested)"),
        "ready --uncontested must explain contested exclusion: {}",
        ready_human.stdout
    );
    assert!(
        !ready_human.stdout.contains("not open or disputed"),
        "contested open tasks must not be labeled not open or disputed: {}",
        ready_human.stdout
    );

    let next_human = c.run(["claim", "--next", &epic, "--uncontested"]);
    next_human.assert_ok();
    assert!(
        next_human
            .stdout
            .contains("in contested epics (--uncontested)"),
        "claim --next --uncontested must explain contested exclusion: {}",
        next_human.stdout
    );
}

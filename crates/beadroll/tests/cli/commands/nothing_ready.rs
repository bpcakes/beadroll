//! `bead ready` with nothing to list says why in its text: how many of the issues in its scope and
//! under its filters are blocked and how many are held, each beside the command that lists them,
//! where it used to say "Nothing is ready" whether the tracker was empty, all of it waited or
//! others held it (roll-yc9c). With no open work it says that alone, as before, and `--json` is
//! the empty array either way.

use beadroll_test_support::{Json, Machine, Sandbox, json};

use super::fixtures::{linked_record as issue, machine, ok};

/// What `ready` says when it has nothing to list and no open work to say anything of.
const PLAIN: &str = "Nothing is ready";

/// Machine `a`, its tracker `ex` made by importing `rows`.
fn tracker(sandbox: &Sandbox, rows: &[Json]) -> Machine {
    let a = Machine::new(sandbox, "a");
    let rows = sandbox.records("issues.jsonl", rows);
    a.bead(["init", "--prefix", "ex", "--import", rows.to_str().unwrap()]);
    a
}

/// The first line `bead ready ARGS` prints on `machine`: its answer, before any note that a write
/// is not yet published.
fn ready(machine: &Machine, args: &[&str]) -> String {
    let args: Vec<&str> = [&["ready"][..], args].concat();
    let said = ok(machine, &args);
    said.lines().next().unwrap_or_default().to_owned()
}

/// How many rows `bead COMMAND --json` lists on `machine`, under `member` when the list is one.
fn rows(machine: &Machine, command: &str, member: Option<&str>) -> usize {
    let listed = machine.bead([command]).expect("a list");
    let listed = member.map_or(&listed, |member| &listed[member]);
    listed.as_array().expect("a list").len()
}

/// `bead ready --json` on `machine` is the empty array.
fn assert_json_is_the_empty_array(machine: &Machine, args: &[&str]) {
    let args: Vec<&str> = [&["ready"][..], args].concat();
    assert_eq!(machine.bead(&args), Some(json!([])), "{args:?}");
}

/// Issues that wait for each other and one that waits for a deferred issue are counted as blocked,
/// as many as `bead blocked` lists, and nothing is said of holders, there being none; the deferred
/// issue itself, put off rather than waiting, is not counted.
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

/// Issues someone holds are counted as held, as many as `bead claims` lists: another thread's
/// claim, the reader's own, and an offline claim not yet settled.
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

/// With blocked and held work both are counted, and an issue that is blocked and held is in both
/// counts, as it is in both `bead blocked` and `bead claims`.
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

/// An epic whose child is not done is blocked, as readiness and `bead blocked` judge it: with its
/// only child held, the epic is the blocked issue and the child the held one.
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

/// An issue that nothing blocks and nobody holds, and that is still not ready, is kept back by its
/// status alone and counted apart, beside `bead list`, which shows it: a status other than open
/// that no claim gave it, and an open one two machines dispute.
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
    // the later write, so open is the value shown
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

/// With no open work there is nothing to count: a tracker with no issue, and one whose issues are
/// closed or deferred, a deferred one that waits for another included, say only that nothing is
/// ready.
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

/// The counts are of the issues in the scope and under the filters given, never of the tracker's:
/// a subtree, a parent's children, a type, a label and a priority each count only their own, and a
/// scope or filter with no open work in it says only that nothing is ready, while the tracker as a
/// whole has work that is.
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
    // the tracker has ready work, and says nothing of what waits
    let everywhere = ok(&a, &["ready"]);
    assert_eq!(everywhere.lines().count(), 2, "{everywhere}");
    assert!(!everywhere.contains("Nothing is ready"), "{everywhere}");
    let beneath = "Nothing is ready: 2 blocked (bead blocked), 1 held (bead claims)";
    let children = "Nothing is ready: 1 blocked (bead blocked), 1 held (bead claims)";
    let blocked = "Nothing is ready: 1 blocked (bead blocked)";
    let held = "Nothing is ready: 1 held (bead claims)";
    let asked: [(&[&str], &str); 11] = [
        // everything beneath the epic, at any depth
        (&["ex-a"], beneath),
        (&["--epic", "ex-a"], beneath),
        // its children only
        (&["--parent", "ex-a"], children),
        (&["--parent", "ex-a2"], blocked),
        (&["-t", "bug"], blocked),
        (&["ex-a", "-t", "bug"], blocked),
        (&["-l", "front"], held),
        (&["-p", "0"], blocked),
        // no open work there: a closed child, a leaf, a type nothing has
        (&["ex-b"], PLAIN),
        (&["ex-a3"], PLAIN),
        (&["ex-a", "-t", "chore"], PLAIN),
    ];
    for (args, said) in asked {
        assert_eq!(ready(&a, args), said, "ready {args:?}");
        assert_json_is_the_empty_array(&a, args);
    }
}

/// A limit that leaves every ready issue out still says that alone, never that nothing is ready
/// nor why; and where nothing is ready a limit has nothing to leave out, so the answer is the
/// same with it.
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

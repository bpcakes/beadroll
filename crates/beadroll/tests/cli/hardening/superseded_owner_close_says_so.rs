use beadroll_test_support::{Machine, git, parse_json};

use crate::fixtures::{last_event, plant_comment_cycle};

#[test]
fn close_superseded_by_a_takeover_does_not_answer_closed() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a").initialized("so");
    let b = Machine::new(&sandbox, "b");
    let key = a.create("x");
    a.bead(["sync"]);
    b.bead(["sync"]);
    a.bead(["claim", &key]);
    b.bead(["sync"]);
    b.bead(["takeover", &key, "--reason", "a looked dead"]);
    let closed = a.run(["close", &key, "--reason", "done", "--json"]);
    let shown = a.show(&key);
    let stale: Vec<String> = shown.get("stale").map_or_else(Vec::new, |stale| {
        let entries = stale.as_array().expect("stale is a list");
        let op =
            |entry: &beadroll_test_support::Json| entry["op"].as_str().expect("an op").to_owned();
        entries.iter().map(op).collect()
    });
    let status = shown["status"].as_str().expect("a status");
    assert_eq!((status, stale), ("in_progress", vec!["close".to_owned()]));
    assert_eq!(closed.returncode(), 0, "{}", closed.stderr);
    let result = parse_json(&closed.stdout).expect("close printed JSON");
    assert_ne!(
        result[0]["status"].as_str(),
        Some("closed"),
        "the close answered closed, yet it was superseded and ignored: {}",
        closed.stdout
    );
    let said = result[0]["superseded"].as_str().unwrap_or_default();
    assert!(
        said.contains("another owner took over"),
        "{}",
        closed.stdout
    );
}

#[test]
fn a_close_replay_ignores_is_superseded_with_nothing_published() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    git(["remote", "remove", "origin"], Some(a.checkout()));
    a.bead(["init", "--prefix", "so"]);
    let key = a.create("x");
    a.bead(["claim", &key]);
    let shown = a.show(&key);
    let claim = shown["claim"]["id"].as_str().expect("a claim");
    let event = last_event(&a);
    let issue = event["issue"].as_str().expect("an issue");
    plant_comment_cycle(&a, issue, claim);
    let closed = (a.cmd(["close", &key, "--json"]))
        .env("BEAD_FAILPOINTS", "clock=offset(-1d)")
        .run();
    assert_eq!(closed.returncode(), 0, "{}", closed.stderr);
    assert_eq!(a.show(&key)["status"].as_str(), Some("in_progress"));
    let result = parse_json(&closed.stdout).expect("close printed JSON");
    assert!(
        result[0]["superseded"].as_str().is_some(),
        "{}",
        closed.stdout
    );
    assert_eq!(
        result[0]["status"].as_str(),
        Some("in_progress"),
        "{}",
        closed.stdout
    );
}

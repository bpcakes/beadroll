use beadroll_test_support::{Json, Machine, Sandbox};

use super::json;
use super::receipts::{CRASH_AFTER, call, receipts, tracker};
use crate::fixtures::{error_document, error_message};

const INPUT: &str = "from stdin\n";
const RETRIED: [&str; 7] = [
    "update",
    "ex-a",
    "--claim",
    "--title",
    "accepted title",
    "--description-file",
    "-",
];

fn crash_after_push(sandbox: &Sandbox, a: &Machine, args: &[&str], input: &str) {
    tracker(sandbox, a);
    let stopped = call(a, args, input, &[CRASH_AFTER]);
    assert_eq!(stopped.returncode(), 99, "{}", stopped.stderr);
}

fn retry_update(a: &Machine, input: &str) {
    call(a, &RETRIED, input, &[]).assert_ok();
}

fn assert_retired(a: &Machine, expected_ops: &[&str]) {
    assert_eq!(ops_by_a(a), expected_ops);
    assert!(
        receipts(a).is_empty(),
        "a recognised retry retires its receipt"
    );
}

fn ops_by_a(a: &Machine) -> Vec<String> {
    let log = json(a, &["log", "ex-a", "--limit", "0"]);
    log.as_array()
        .expect("a list")
        .iter()
        .filter(|row| row["thread"].as_str() == Some("a-thread-0001"))
        .map(|row| row["op"].as_str().expect("an op").to_owned())
        .collect()
}

#[derive(Clone, Copy, Debug)]
enum Switch {
    AfterSync,
    Outstanding,
}

fn retried(switch: Switch) {
    let sandbox = crate::sandbox();
    let (a, b) = (Machine::new(&sandbox, "a"), Machine::new(&sandbox, "b"));
    crash_after_push(&sandbox, &a, &RETRIED, INPUT);
    json(&b, &["sync"]);
    json(&b, &["update", "ex-a", "--title", "newer title"]);
    json(&b, &["sync"]);
    if let Switch::AfterSync = switch {
        json(&a, &["sync"]);
    }
    let info = json(&a, &["info"]);
    let left = info["pending_ownership"].as_array().map(<[Json]>::len);
    match switch {
        Switch::AfterSync => assert_eq!(left, Some(0), "{switch:?}: sync settles the attempt"),
        Switch::Outstanding => assert!(
            left.is_some_and(|n| n > 0),
            "{switch:?}: the attempt is still pending"
        ),
    }
    let kept = "the accepted attempt's receipt is kept";
    assert_eq!(receipts(&a).len(), 1, "{switch:?}: {kept}");

    let mut other = RETRIED.to_vec();
    other.push("--json");
    let elsewhere = [("BEAD_THREAD", "other-thread")];
    let refused = call(&a, &other, INPUT, &elsewhere);
    error_document(&refused, "ALREADY_CLAIMED");
    let failed = call(&a, &["claim", "ex-zzz", "--json"], "", &[]);
    error_document(&failed, "ISSUE_NOT_FOUND");
    assert_eq!(receipts(&a).len(), 1);

    retry_update(&a, INPUT);
    let shown = &json(&a, &["show", "ex-a"])[0];
    assert_eq!(shown["title"].as_str(), Some("newer title"));
    assert_eq!(shown["description"].as_str(), Some(INPUT));
    assert_eq!(shown["claim"]["thread"].as_str(), Some("a-thread-0001"));
    assert_retired(&a, &["create", "claim", "set"]);
    let info = json(&a, &["info"]);
    let none = Json::Array(Vec::new());
    assert_eq!(info["pending_ownership"], none, "{switch:?}");
    assert_eq!(info["integrity"], none, "{switch:?}");
}

#[test]
fn an_accepted_request_is_recognised_after_a_sync() {
    retried(Switch::AfterSync);
}

#[test]
fn an_outstanding_request_is_settled_and_recognised() {
    retried(Switch::Outstanding);
}

#[test]
fn changed_content_is_a_new_request() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    crash_after_push(&sandbox, &a, &RETRIED, INPUT);
    assert_eq!(receipts(&a).len(), 1);
    retry_update(&a, "changed\n");
    let shown = &json(&a, &["show", "ex-a"])[0];
    assert_eq!(shown["description"].as_str(), Some("changed\n"));
    assert_retired(&a, &["create", "claim", "set", "set"]);
}

#[test]
fn a_retry_answers_for_a_claim_that_moved_on() {
    let sandbox = crate::sandbox();
    let (a, b) = (Machine::new(&sandbox, "a"), Machine::new(&sandbox, "b"));
    crash_after_push(&sandbox, &a, &["claim", "ex-a"], "");
    json(&b, &["sync"]);
    json(&b, &["takeover", "ex-a", "-r", "a went quiet"]);
    let retry = call(&a, &["claim", "ex-a", "--json"], "", &[]);
    let message = error_message(&retry, "ALREADY_CLAIMED");
    let moved = "ex-a: your claim was accepted but is now held by ";
    assert!(message.starts_with(moved), "{message}");
    assert_retired(&a, &["create", "claim"]);
}

#[test]
fn a_request_confirmed_before_a_stop_is_recognised() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    tracker(&sandbox, &a);
    let stop = ("BEAD_FAILPOINTS", "ownership.after-confirm=exit(97)");
    let stopped = call(&a, &RETRIED, INPUT, &[stop]);
    assert_eq!(stopped.returncode(), 97, "{}", stopped.stderr);
    let pending = json(&a, &["info"])["pending_ownership"]
        .as_array()
        .map(<[Json]>::len);
    assert_eq!(pending, Some(2));
    retry_update(&a, INPUT);
    assert_retired(&a, &["create", "claim", "set"]);
    let none = Json::Array(Vec::new());
    assert_eq!(json(&a, &["info"])["pending_ownership"], none);
}

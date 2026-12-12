use beadroll_test_support::{Json, Machine};

use crate::fixtures::{crash_after_push, published_issue};

fn claim(issue: &Json) -> Option<&Json> {
    issue.get("claim").filter(|claim| **claim != Json::Null)
}

fn succeeds(machine: &Machine, args: &[&str]) {
    let run = machine.run(args);
    assert_eq!(run.returncode(), 0, "bead {args:?}: {}", run.stderr);
}

fn assert_claimed(a: &Machine, x: &str) {
    let claimed = a.run(["claim", x]);
    assert_eq!(claimed.returncode(), 0, "{}", claimed.stderr);
    assert!(
        claim(&a.show(x)).is_some(),
        "'{}' but nobody holds {x}",
        claimed.stdout.trim()
    );
}

#[test]
fn new_claim_after_close_and_reopen_claims() {
    let sandbox = crate::sandbox();
    let (a, x) = published_issue(&sandbox, Machine::new, "again", "ex", "X");
    crash_after_push(&a, &["claim", &x]);
    succeeds(&a, &["sync"]);
    succeeds(&a, &["close", &x]);
    succeeds(&a, &["reopen", &x]);
    succeeds(&a, &["update", &x, "--title", "X again"]);
    assert_claimed(&a, &x);
}

#[test]
fn new_claiming_close_after_reopen_closes() {
    let sandbox = crate::sandbox();
    let (a, x) = published_issue(&sandbox, Machine::new, "again-close", "ex", "X");
    crash_after_push(&a, &["update", &x, "--claim", "--status", "closed"]);
    succeeds(&a, &["sync"]);
    succeeds(&a, &["reopen", &x]);
    let again = a.run(["update", &x, "--claim", "--status", "closed"]);
    assert_eq!(again.returncode(), 0, "{}", again.stderr);
    assert_eq!(
        a.show(&x).get("status"),
        Some(&Json::from("closed")),
        "'{}' but {x} is still open",
        again.stdout.trim()
    );
}

#[test]
fn write_made_while_the_attempt_was_pending_also_moves_the_actor_on() {
    let sandbox = crate::sandbox();
    let (a, x) = published_issue(&sandbox, Machine::new, "pending-write", "ex", "X");
    crash_after_push(&a, &["claim", &x]);
    succeeds(&a, &["comments", "add", &x, "work continues"]);
    succeeds(&a, &["sync"]);
    let b = Machine::new(&sandbox, "pending-write-b").synced();
    succeeds(&b, &["takeover", &x, "--reason", "a went quiet"]);
    succeeds(&b, &["release", &x]);
    succeeds(&a, &["sync"]);
    let shown = a.show(&x);
    assert!(claim(&shown).is_none(), "{shown:?}");
    assert_claimed(&a, &x);
}

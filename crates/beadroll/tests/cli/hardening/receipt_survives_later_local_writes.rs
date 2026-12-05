use beadroll_test_support::{Json, Machine, printed_id};

use crate::hardening::{TrackerSetup, tracker_machine};

fn claim(issue: &Json) -> Option<&Json> {
    issue.get("claim").filter(|claim| **claim != Json::Null)
}

fn succeeds(machine: &Machine, args: &[&str]) {
    let run = machine.run(args);
    assert_eq!(run.returncode(), 0, "bead {args:?}: {}", run.stderr);
}

#[test]
fn new_claim_after_close_and_reopen_claims() {
    let sandbox = crate::sandbox();
    let a = tracker_machine(&sandbox, "g07-again", TrackerSetup::Init);
    let x = printed_id(a.bead(["create", "X"]));
    a.bead(["sync"]);
    let crashed = a
        .cmd(["claim", &x])
        .env("BEAD_TEST_CRASH_AFTER_PUSH", "1")
        .run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
    succeeds(&a, &["sync"]);
    succeeds(&a, &["close", &x]);
    succeeds(&a, &["reopen", &x]);
    succeeds(&a, &["update", &x, "--title", "X again"]);
    let claimed = a.run(["claim", &x]);
    assert_eq!(claimed.returncode(), 0, "{}", claimed.stderr);
    assert!(
        claim(&a.show(&x)).is_some(),
        "'{}' but nobody holds {x}",
        claimed.stdout.trim()
    );
}

#[test]
fn new_claiming_close_after_reopen_closes() {
    let sandbox = crate::sandbox();
    let a = tracker_machine(&sandbox, "g07-again-close", TrackerSetup::Init);
    let x = printed_id(a.bead(["create", "X"]));
    a.bead(["sync"]);
    let crashed = a
        .cmd(["update", &x, "--claim", "--status", "closed"])
        .env("BEAD_TEST_CRASH_AFTER_PUSH", "1")
        .run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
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
    let a = tracker_machine(&sandbox, "g07-pending-write", TrackerSetup::Init);
    let x = printed_id(a.bead(["create", "X"]));
    a.bead(["sync"]);
    let crashed = a
        .cmd(["claim", &x])
        .env("BEAD_TEST_CRASH_AFTER_PUSH", "1")
        .run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
    succeeds(&a, &["comments", "add", &x, "work continues"]);
    succeeds(&a, &["sync"]);
    let b = tracker_machine(&sandbox, "g07-pending-write-b", TrackerSetup::Sync);
    succeeds(&b, &["takeover", &x, "--reason", "a went quiet"]);
    succeeds(&b, &["release", &x]);
    succeeds(&a, &["sync"]);
    let shown = a.show(&x);
    assert!(claim(&shown).is_none(), "{shown:?}");
    let claimed = a.run(["claim", &x]);
    assert_eq!(claimed.returncode(), 0, "{}", claimed.stderr);
    assert!(
        claim(&a.show(&x)).is_some(),
        "'{}' but nobody holds {x}",
        claimed.stdout.trim()
    );
}

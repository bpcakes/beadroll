use beadroll_test_support::{Invocation, Json, Machine, printed_id, reported_code};

use crate::hardening::{TrackerSetup, tracker_machine};

fn crashing_after_push<'m>(machine: &'m Machine, args: &[&str]) -> Invocation<'m> {
    machine.cmd(args).env("BEAD_TEST_CRASH_AFTER_PUSH", "1")
}

fn owner(issue: &Json) -> String {
    let claim = issue
        .get("claim")
        .unwrap_or_else(|| panic!("no claim in {issue:?}"));
    let owner = claim
        .get("owner")
        .unwrap_or_else(|| panic!("no owner in {claim:?}"));
    owner.as_str().expect("an owner").to_owned()
}

#[test]
fn claim_retry_after_a_takeover_does_not_say_claimed() {
    let sandbox = crate::sandbox();
    let a = tracker_machine(&sandbox, "g10-moved", TrackerSetup::Init);
    let x = printed_id(a.bead(["create", "X"]));
    a.bead(["sync"]);
    let b = tracker_machine(&sandbox, "g10-moved-b", TrackerSetup::Sync);
    let crashed = crashing_after_push(&a, &["claim", &x]).run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
    let taken = b.run(["takeover", &x, "--reason", "a looked dead"]);
    assert_eq!(taken.returncode(), 0, "{}", taken.stderr);
    let retry = a.run(["claim", &x]);
    let owner = owner(&a.show(&x));
    assert!(owner.starts_with("codex:g10-moved-b-thread"), "{owner}");
    let said: String = retry.stdout.trim().chars().take(7).collect();
    assert_ne!(
        (retry.returncode(), said.as_str()),
        (0, "Claimed"),
        "told the agent it holds {x}, which {owner} holds: {}",
        retry.stdout.trim()
    );
}

#[test]
fn claiming_update_retry_after_a_takeover_does_not_succeed() {
    let sandbox = crate::sandbox();
    let a = tracker_machine(&sandbox, "g10-update", TrackerSetup::Init);
    let x = printed_id(a.bead(["create", "X"]));
    a.bead(["sync"]);
    let b = tracker_machine(&sandbox, "g10-update-b", TrackerSetup::Sync);
    let label = ["update", &x, "--claim", "--add-label", "mine"];
    let crashed = crashing_after_push(&a, &label).run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
    let taken = b.run(["takeover", &x, "--reason", "a looked dead"]);
    assert_eq!(taken.returncode(), 0, "{}", taken.stderr);
    let retry = a.run(label);
    let owner = owner(&a.show(&x));
    assert!(owner.starts_with("codex:g10-update-b-thread"), "{owner}");
    assert_ne!(
        retry.returncode(),
        0,
        "claiming update exited 0 while {owner} holds {x}: {}",
        retry.stdout.trim()
    );
}

#[test]
fn takeover_retry_after_the_claim_ended_is_not_a_traceback() {
    let sandbox = crate::sandbox();
    let a = tracker_machine(&sandbox, "g10-ended", TrackerSetup::Init);
    let x = printed_id(a.bead(["create", "X"]));
    a.bead(["sync"]);
    let b = tracker_machine(&sandbox, "g10-ended-b", TrackerSetup::Sync);
    b.bead(["claim", &x]);
    a.bead(["sync"]);
    let crashed = crashing_after_push(&a, &["takeover", &x, "--reason", "idle"]).run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
    b.bead(["sync"]);
    let closed = b.run(["close", &x, "--force"]);
    assert_eq!(closed.returncode(), 0, "{}", closed.stderr);
    let retry = a.run(["takeover", &x, "--reason", "idle", "--json"]);
    assert!(!retry.crashed(), "{}", retry.stderr);
    assert_ne!(retry.returncode(), 0, "{}", retry.stdout);
    assert!(reported_code(&retry).is_some(), "{}", retry.stderr);
}

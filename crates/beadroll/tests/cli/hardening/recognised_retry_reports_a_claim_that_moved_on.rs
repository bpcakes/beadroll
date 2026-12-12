use beadroll_test_support::{PublishedPair, Run, json_member, reported_code};

use crate::fixtures::crash_after_push;

fn retry_after_takeover(pair: &PublishedPair, args: &[&str]) -> (Run, String) {
    crash_after_push(&pair.a, args);
    pair.b
        .run(["takeover", &pair.key, "--reason", "a looked dead"])
        .assert_ok();
    let retry = pair.a.run(args);
    let issue = pair.a.show(&pair.key);
    let owner = json_member(json_member(&issue, "claim"), "owner")
        .as_str()
        .expect("an owner");
    (retry, owner.to_owned())
}

#[test]
fn claim_retry_after_a_takeover_does_not_say_claimed() {
    let pair = PublishedPair::new(crate::sandbox(), ["moved", "moved-b"], "X");
    let (retry, owner) = retry_after_takeover(&pair, &["claim", &pair.key]);
    assert!(owner.starts_with("codex:moved-b-thread"), "{owner}");
    let said: String = retry.stdout.trim().chars().take(7).collect();
    assert_ne!(
        (retry.returncode(), said.as_str()),
        (0, "Claimed"),
        "told the agent it holds {x}, which {owner} holds: {}",
        retry.stdout.trim(),
        x = pair.key
    );
}

#[test]
fn claiming_update_retry_after_a_takeover_does_not_succeed() {
    let pair = PublishedPair::new(crate::sandbox(), ["update", "update-b"], "X");
    let (retry, owner) = retry_after_takeover(
        &pair,
        &["update", &pair.key, "--claim", "--add-label", "mine"],
    );
    assert!(owner.starts_with("codex:update-b-thread"), "{owner}");
    assert_ne!(
        retry.returncode(),
        0,
        "claiming update exited 0 while {owner} holds {x}: {}",
        retry.stdout.trim(),
        x = pair.key
    );
}

#[test]
fn takeover_retry_after_the_claim_ended_does_not_crash() {
    let pair = PublishedPair::new(crate::sandbox(), ["ended", "ended-b"], "X");
    let (a, b, x) = (&pair.a, &pair.b, pair.key.as_str());
    b.bead(["claim", x]);
    a.bead(["sync"]);
    crash_after_push(a, &["takeover", x, "--reason", "idle"]);
    b.bead(["sync"]);
    let closed = b.run(["close", x, "--force"]);
    assert_eq!(closed.returncode(), 0, "{}", closed.stderr);
    let retry = a.run(["takeover", x, "--reason", "idle", "--json"]);
    assert!(!retry.crashed(), "{}", retry.stderr);
    assert_ne!(retry.returncode(), 0, "{}", retry.stdout);
    assert!(reported_code(&retry).is_some(), "{}", retry.stderr);
}

use std::path::PathBuf;
use std::time::Duration;

use beadroll_test_support::{
    Gate, Machine, PublishedPair, REMOTE_SETTLES, Run, Sandbox, beside, sync_in_order, wait_until,
    within,
};

use crate::fixtures::{
    crash_after_confirm, crash_after_push, pending_attempts as pending, pending_receipts,
    remote_kinds,
};

fn claimed_target(name: &str, make: fn(&Sandbox, &str) -> Machine) -> PublishedPair {
    let names: [&str; 2] = [&format!("{name}-a"), &format!("{name}-b")];
    let pair = PublishedPair::with_machines(crate::sandbox(), names, "release target", make);
    pair.a.bead(["claim", &pair.key]);
    pair
}

fn release(a: &Machine, key: &str, between: &Gate) -> Run {
    let failpoints = format!("backoff@always={}", between.action());
    let release = a.cmd(["release", key, "--json"]);
    let release = release.env("BEAD_NET_TIMEOUT", crate::GIVE_UP_ON_A_HELD_PUSH);
    release.env("BEAD_FAILPOINTS", &failpoints).run()
}

#[track_caller]
fn assert_released(a: &Machine, b: &Machine, key: &str) {
    b.sync();
    assert!(a.show(key).get("claim").is_none());
    assert!(b.show(key).get("claim").is_none());
    assert_eq!(pending(a), Vec::<PathBuf>::new());
}

enum FirstPush {
    Accepted,
    Fenced,
}

fn check_timeout(first: FirstPush, expected: &[&str]) {
    let PublishedPair { sandbox, a, b, key } = claimed_target("timeout", crate::this_build);
    let held = sandbox.hold_first_push();
    let before = remote_kinds(&sandbox).len();
    let between = Gate::new(&sandbox, "timeout-between-rounds");
    let (result, met) = beside(
        || release(&a, &key, &between),
        |finished| {
            between.meet(finished, || match first {
                FirstPush::Accepted => {
                    held.release();
                    within(Duration::from_secs(60), || {
                        remote_kinds(&sandbox).len() > before
                    })
                }
                FirstPush::Fenced => held.stalled(),
            })
        },
    );
    held.release();
    assert_eq!(
        met,
        Some(true),
        "bead did not wait between rounds, or the held push never landed: {}",
        result.stderr
    );
    result.assert_ok();
    assert_eq!(&remote_kinds(&sandbox)[before..], expected);
    assert_released(&a, &b, &key);
}

#[test]
fn timed_out_accepted_release_returns_success() {
    check_timeout(FirstPush::Accepted, &["claim"]);
}

#[test]
fn timed_out_release_fenced_by_its_own_next_round_is_built_again() {
    check_timeout(FirstPush::Fenced, &["fence", "claim"]);
}

#[test]
fn crash_after_accepted_release_can_be_retried_idempotently() {
    let pair = claimed_target("crash", Machine::new);
    let PublishedPair { a, b, key, .. } = pair;

    crash_after_push(&a, &["release", &key, "--json"]);
    let retry = a.run_json(["release", &key]);
    assert_released(&a, &b, &key);
    assert_eq!(
        retry.returncode(),
        0,
        "accepted release was confirmed, but a command retry reports: {}",
        retry.stderr
    );
}

#[test]
fn a_claim_that_is_repeated_and_recognized_outlives_a_release_still_on_its_way() {
    let names = ["late-release-a", "late-release-b"];
    let PublishedPair { sandbox, a, b, key } =
        PublishedPair::with_machines(crate::sandbox(), names, "claim target", crate::this_build);
    crash_after_confirm(a.cmd(["claim", &key]));
    let held = sandbox.hold_first_push();
    let release = a.cmd(["release", &key]);
    let release = release.env("BEAD_NET_TIMEOUT", crate::GIVE_UP_ON_A_HELD_PUSH);
    let stopped = release.env("BEAD_FAILPOINTS", "backoff=exit(97)").run();
    stopped.assert_exit(97);
    assert!(held.stalled(), "the release is still on its way");

    a.bead(["claim", &key]);
    held.release();
    wait_until("the release to arrive", REMOTE_SETTLES, || {
        held.finished.exists()
    });
    sandbox.await_remote_settled();

    sync_in_order(&[&b, &a, &b]);
    assert!(a.show(&key).get("claim").is_some(), "it said Claimed");
    assert!(b.show(&key).get("claim").is_some());
    assert_eq!(pending(&a), Vec::<PathBuf>::new());
}

#[test]
fn a_command_that_dies_after_its_acceptance_is_answered_for_when_it_is_repeated() {
    let pair = claimed_target("untold", crate::this_build);
    let PublishedPair { a, b, key, .. } = pair;
    let closed = a.create("to be claimed and closed at once");
    let release = ["release", key.as_str()];
    let close = ["update", &closed, "--claim", "--status", "closed"];
    for command in [&release[..], &close] {
        // The last that a command writes before it answers.
        let noting = a.cmd(command).failpoints("atomic-write:meta.json=exit(97)");
        noting.run().assert_exit(97);
        a.run_json(command).assert_ok();
        assert_eq!(pending_receipts(&a), Vec::<PathBuf>::new(), "{command:?}");
    }
    assert_released(&a, &b, &key);
    assert_eq!(b.show(&closed)["status"].as_str(), Some("closed"));
}

#[test]
fn a_repeated_claim_leaves_what_was_sent_to_another_remote_to_be_answered_for() {
    let PublishedPair {
        sandbox, a, key, ..
    } = claimed_target("elsewhere", crate::this_build);
    let mirror = sandbox.bare("mirror.git");
    let mirror = mirror.to_str().unwrap();
    let other = a.create("claimed by another thread");
    crash_after_confirm(a.cmd(["claim", &other]).thread("t-2"));
    a.sync();
    assert_eq!(pending(&a), Vec::<PathBuf>::new());
    let release = ["release", &key, "--remote", mirror];
    crash_after_push(&a, &release);

    let claimed = a.cmd(["claim", &other]).thread("t-2").run();
    claimed.assert_ok();
    a.run_json(release).assert_ok();
}

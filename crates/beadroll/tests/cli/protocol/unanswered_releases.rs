use std::path::PathBuf;
use std::time::Duration;

use beadroll_test_support::{Gate, Machine, PublishedPair, Run, Sandbox, beside, within};

use crate::fixtures::{crash_after_push, pending_attempts as pending, remote_kinds};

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
    b.bead(["sync"]);
    assert!(a.show(key).get("claim").is_none());
    assert!(b.show(key).get("claim").is_none());
    assert_eq!(pending(a), Vec::<PathBuf>::new());
}

enum FirstPush {
    Accepted,
    Fenced,
}

fn check_timeout(first: FirstPush, expected: &[&str]) {
    let PublishedPair { sandbox, a, b, key } = claimed_target("timeout", crate::rust_only);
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
                FirstPush::Fenced => held.started.exists() && !held.finished.exists(),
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
    let retry = a.run(["release", &key, "--json"]);
    assert_released(&a, &b, &key);
    assert_eq!(
        retry.returncode(),
        0,
        "accepted release was confirmed, but a command retry reports: {}",
        retry.stderr
    );
}

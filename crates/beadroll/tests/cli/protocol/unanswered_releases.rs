use std::path::PathBuf;
use std::time::Duration;

use beadroll_test_support::{
    Gate, Invocation, Machine, PublishedPair, REMOTE_SETTLES, Run, Sandbox, beside, files_ending,
    sync_in_order, wait_until, within,
};

use crate::fixtures::{
    crash_after_confirm, crash_after_push, crash_before_push, pending_attempts as pending,
    pending_receipts, remote_kinds,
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

/// The release is by the thread of the claim, or by another one for the same owner.
fn check_repeated_claim_outlives_a_release_on_its_way(owner: &[&str], releases: Option<&str>) {
    let names = ["late-release-a", "late-release-b"];
    let PublishedPair { sandbox, a, b, key } =
        PublishedPair::with_machines(crate::sandbox(), names, "claim target", crate::this_build);
    let named = |command: &'static str| [&[command, key.as_str()], owner].concat();
    crash_after_confirm(a.cmd(named("claim")));
    let held = sandbox.hold_first_push();
    let release = by_thread(a.cmd(named("release")), releases);
    let release = release.env("BEAD_NET_TIMEOUT", crate::GIVE_UP_ON_A_HELD_PUSH);
    let stopped = release.env("BEAD_FAILPOINTS", "backoff=exit(97)").run();
    stopped.assert_exit(97);
    assert!(held.stalled(), "the release is still on its way");

    a.bead(named("claim"));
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
fn a_claim_that_is_repeated_and_recognized_outlives_a_release_still_on_its_way() {
    check_repeated_claim_outlives_a_release_on_its_way(&[], None);
}

#[test]
fn a_repeated_claim_outlives_a_release_that_another_thread_sent_for_its_owner() {
    check_repeated_claim_outlives_a_release_on_its_way(&["--actor", "alice"], Some("t-2"));
}

#[test]
fn an_accepted_release_is_known_again_though_the_clock_went_back_since_the_claim() {
    let pair = claimed_target("clock", crate::this_build);
    let PublishedPair { a, b, key, .. } = pair;
    a.bead(["release", &key]);
    // It dies once it is accepted, and so does the release after it.
    let claim = a.cmd(["claim", &key]);
    claim
        .failpoints("atomic-write:meta.json=exit(97)")
        .run()
        .assert_exit(97);
    let release = a.cmd(["release", &key]);
    release
        .failpoints("clock=offset(-1d);ownership.after-confirm=exit(97)")
        .run()
        .assert_exit(97);

    a.run_json(["release", &key]).assert_ok();
    assert_released(&a, &b, &key);
    assert_eq!(pending_receipts(&a), Vec::<PathBuf>::new());
}

#[test]
fn a_release_is_not_known_again_while_a_claim_made_since_cannot_be_read() {
    let pair = claimed_target("unread", crate::this_build);
    let PublishedPair { sandbox, a, b, key } = pair;
    let release = ["release", key.as_str(), "--json"];
    crash_after_confirm(a.cmd(release));
    crash_after_confirm(a.cmd(["claim", &key]));
    let attempts = a.store().join("events").join(a.id()).join("claims");
    let attempts = files_ending(&attempts, ".json").unwrap();
    let [_first_claim, _release, second_claim] = &attempts[..] else {
        panic!("{attempts:?}");
    };

    for unread in 1..=attempts.len() {
        let fault = format!("journal.read-attempt@nth({unread})=errno(EIO)");
        let repeated = a.cmd(release).failpoints(&fault).run();
        repeated.assert_exit(1).assert_error_code("IO");
        assert!(a.show(&key).get("claim").is_some(), "{unread}");
    }

    let merged = Gate::new(&sandbox, "garbled-once-merged");
    let garble = || std::fs::write(second_claim, "{").unwrap();
    let (repeated, ()) = merged.run_at("journal.after-enumerate", a.cmd(release), garble);
    repeated.assert_exit(1).assert_error_code("UNRESOLVED");
    assert!(repeated.stderr.contains("runs anew"), "{}", repeated.stderr);
    assert_eq!(pending_receipts(&a).len(), 2);

    // It gets the file back from the remote first.
    a.cmd(release).run().assert_ok();
    assert_released(&a, &b, &key);
    assert_eq!(pending_receipts(&a), Vec::<PathBuf>::new());
}

#[test]
fn a_release_is_not_known_again_if_a_claim_made_since_could_not_read_it() {
    let pair = claimed_target("overlooked", crate::this_build);
    let PublishedPair { a, b, key, .. } = pair;
    let release = ["release", key.as_str(), "--json"];
    crash_after_confirm(a.cmd(release));
    let overlooks = "journal.read-attempt@always=errno(EIO);ownership.after-confirm=exit(97)";
    let claim = a.cmd(["claim", &key]).failpoints(overlooks).run();
    claim.assert_exit(97);

    let repeated = a.cmd(release).run();
    repeated.assert_exit(1).assert_error_code("UNRESOLVED");
    assert!(repeated.stderr.contains("runs anew"), "{}", repeated.stderr);
    assert!(a.show(&key).get("claim").is_some());
    assert_eq!(pending_receipts(&a).len(), 2);

    a.bead(["comments", "add", &key, "whichever came last"]);
    a.cmd(release).run().assert_ok();
    assert_released(&a, &b, &key);
    assert_eq!(pending_receipts(&a), Vec::<PathBuf>::new());
}

#[test]
fn a_new_command_succeeds_though_the_order_of_unanswered_ones_cannot_be_read() {
    let pair = claimed_target("unasked", crate::this_build);
    let PublishedPair { a, b, key, .. } = pair;
    crash_after_confirm(a.cmd(["release", &key]));
    crash_after_confirm(a.cmd(["claim", &key]));
    a.show(&key);

    let unread = "journal.read-attempt@nth(1)=errno(EIO)";
    let release = a.cmd(["release", &key, "--reason", "another command"]);
    release.failpoints(unread).run().assert_ok();
    assert_released(&a, &b, &key);
    assert_eq!(pending_receipts(&a), Vec::<PathBuf>::new());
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingFile {
    Whole,
    Truncated,
}

fn by_thread<'m>(command: Invocation<'m>, thread: Option<&str>) -> Invocation<'m> {
    match thread {
        Some(thread) => command.thread(thread),
        None => command,
    }
}

fn claim_by<'m>(a: &'m Machine, key: &str, thread: Option<&str>) -> Invocation<'m> {
    by_thread(a.cmd(["claim", key]), thread)
}

#[test]
fn a_repeated_claim_leaves_what_was_sent_to_another_remote_to_be_answered_for() {
    for (thread, file) in [
        (Some("t-2"), PendingFile::Whole),
        (Some("t-2"), PendingFile::Truncated),
        (None, PendingFile::Whole),
        (None, PendingFile::Truncated),
    ] {
        let pair = claimed_target("elsewhere", crate::this_build);
        let PublishedPair {
            sandbox, a, key, ..
        } = &pair;
        let mirror = sandbox.bare("mirror.git");
        let other = a.create("claimed, but not answered for");
        crash_after_confirm(claim_by(a, &other, thread));
        a.sync();
        assert_eq!(pending(a), Vec::<PathBuf>::new());
        let release = ["release", key, "--remote", mirror.to_str().unwrap()];
        crash_after_confirm(a.cmd(release));
        if file == PendingFile::Truncated {
            std::fs::write(&pending(a)[0], "{").unwrap();
        }

        claim_by(a, &other, thread).run().assert_ok();
        let repeated = a.run_json(release);
        assert_eq!(
            repeated.returncode(),
            0,
            "{thread:?}, {file:?}: {}",
            repeated.stderr
        );
    }
}

#[test]
fn a_repeated_release_publishes_no_offline_write_whatever_is_still_pending() {
    for thread in [Some("t-2"), None] {
        let pair = claimed_target("offline", crate::this_build);
        let PublishedPair { sandbox, a, b, key } = &pair;
        let other = a.create("claimed, but never published");
        crash_after_confirm(a.cmd(["release", key]));
        crash_before_push(claim_by(a, &other, thread));
        let offline = a.create_with("written offline", &["--offline", "--actor", "other"]);
        let before = remote_kinds(sandbox);

        a.run_json(["release", key]).assert_ok();
        let fence = vec!["fence".to_owned()];
        assert_eq!(
            remote_kinds(sandbox),
            [before, fence].concat(),
            "{thread:?}"
        );
        assert_eq!(a.info()["unpublished"].as_i64(), Some(1), "{thread:?}");
        b.sync();
        assert_ne!(b.run_json(["show", &offline]).returncode(), 0, "{thread:?}");
        sync_in_order(&[a, b]);
        b.run_json(["show", &offline]).assert_ok();
    }
}

#[test]
fn a_closing_update_whose_answer_was_lost_publishes_nothing_written_meanwhile() {
    let (sandbox, a) = crate::this_build_tracker("a");
    let [key, other] =
        ["to be closed", "claimed, but never published"].map(|title| a.create(title));
    let before = remote_kinds(&sandbox);
    let between = Gate::new(&sandbox, "lost-answer");
    let faults = format!("push.reply=fail-reply;{}", between.at("backoff"));
    let update = a.cmd(["update", &key, "--claim", "--status", "closed", "--json"]);
    let (updated, ()) = between.run_paused(update.failpoints(&faults), || {
        crash_before_push(claim_by(&a, &other, Some("t-2")));
        a.create_with("written offline", &["--offline", "--actor", "other"]);
    });

    updated.assert_ok();
    let sent = ["claim", "fence"].map(str::to_owned);
    assert_eq!(remote_kinds(&sandbox), [&before[..], &sent].concat());
    assert_eq!(a.info()["unpublished"].as_i64(), Some(1));
    assert_eq!(pending(&a).len(), 1, "the other thread's attempt");
    assert_eq!(a.show(&key)["status"].as_str(), Some("closed"));
}

#[test]
fn a_claim_that_finds_nothing_to_do_outlives_a_release_whose_pending_file_is_damaged() {
    let names = ["damaged-a", "damaged-b"];
    let PublishedPair { sandbox, a, b, key } =
        PublishedPair::with_machines(crate::sandbox(), names, "claim target", crate::this_build);
    a.bead(["claim", &key]);
    let held = sandbox.hold_first_push();
    let release = a.cmd(["release", &key]);
    let release = release.env("BEAD_NET_TIMEOUT", crate::GIVE_UP_ON_A_HELD_PUSH);
    release.failpoints("backoff=exit(97)").run().assert_exit(97);
    assert!(held.stalled(), "the release is still on its way");
    std::fs::write(&pending(&a)[0], "{").unwrap();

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
fn a_lost_release_reply_cannot_be_confirmed_after_its_event_is_quarantined() {
    let PublishedPair { sandbox, a, b, key } = claimed_target("disputed", crate::this_build);
    let uid = a.show(&key)["uid"].as_str().unwrap().to_owned();
    let between = Gate::new(&sandbox, "quarantine");
    let faults = format!("push.reply=fail-reply;{}", between.at("backoff"));
    let release = a.cmd(["release", &key, "--json"]).failpoints(&faults);
    let (answer, receipt) = between.run_paused(release, || {
        let [file]: [_; 1] = pending(&a).try_into().unwrap();
        let id = file.file_stem().unwrap().to_str().unwrap();
        crate::fixtures::plant_foreign_comments(&b, &uid, &[(id, &[], "same id")]);
        b.sync();
        file.with_extension("command")
    });
    answer.assert_error_code("UNRESOLVED");
    assert!(receipt.exists());
    assert!(a.show(&key).get("claim").is_some());
    a.run_json(["release", &key])
        .assert_error_code("UNRESOLVED");
    assert!(receipt.exists());
}

#[test]
fn a_misplaced_release_cannot_answer_for_an_uncertain_push() {
    let PublishedPair { sandbox, a, b, key } = claimed_target("misplaced", crate::this_build);
    let between = Gate::new(&sandbox, "before-fetch");
    let faults = format!(
        "publish.result=error(REMOTE_UNREACHABLE);{}",
        between.at("backoff")
    );
    let release = a.cmd(["release", &key, "--json"]).failpoints(&faults);
    let (answer, receipt) = between.run_paused(release, || {
        let [file]: [_; 1] = pending(&a).try_into().unwrap();
        let ours = a.replica_id();
        let bytes = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, "{").unwrap();
        let folder = b.store().join("events").join(&ours).join("claims");
        std::fs::create_dir_all(&folder).unwrap();
        let other = if ours == "aaaa0000" {
            "aaaa0001"
        } else {
            "aaaa0000"
        };
        let foreign = bytes.replace(&ours, other);
        assert_ne!(foreign, bytes);
        std::fs::write(folder.join(file.file_name().unwrap()), foreign).unwrap();
        b.sync();
        file.with_extension("command")
    });

    answer.assert_error_code("UNRESOLVED");
    assert!(receipt.exists());
    assert!(receipt.with_extension("json").exists());
    assert!(a.show(&key).get("claim").is_some());
}

#[test]
fn an_accepted_release_is_known_again_though_its_pending_file_is_damaged() {
    let pair = claimed_target("damaged-accepted", crate::this_build);
    let PublishedPair { a, b, key, .. } = pair;
    for syncs_first in [false, true] {
        crash_after_push(&a, &["release", &key, "--json"]);
        std::fs::write(&pending(&a)[0], "{").unwrap();
        if syncs_first {
            a.sync();
        }
        let before = pending_receipts(&a).len();
        a.run_json(["release", &key]).assert_ok();
        assert_eq!(before, 1, "synced first: {syncs_first}");
        assert_released(&a, &b, &key);
        assert_eq!(pending_receipts(&a), Vec::<PathBuf>::new());
        a.bead(["claim", &key]);
    }
}

/// What becomes of the receipts of a release and of the claim after it.
#[derive(Clone, Copy, Debug)]
enum Receipts {
    /// The one of the claim is lost, as when a command dies while it removes both.
    ClaimLost,
    ClaimTruncated,
    /// The one of the release cannot be read while the thread writes something else.
    ReleaseUnreadable,
}

#[test]
fn a_release_is_not_known_again_after_a_claim_whatever_became_of_their_receipts() {
    let pair = claimed_target("receipts", crate::this_build);
    let PublishedPair { a, b, key, .. } = pair;
    for receipts in [
        Receipts::ClaimLost,
        Receipts::ClaimTruncated,
        Receipts::ReleaseUnreadable,
    ] {
        crash_after_confirm(a.cmd(["release", &key]));
        let [release] = &pending_receipts(&a)[..] else {
            panic!("{receipts:?}: not the receipt of the release alone");
        };
        let claim = a.cmd(["claim", &key]);
        let claim = claim.failpoints("clock=offset(-1d);ownership.after-confirm=exit(97)");
        claim.run().assert_exit(97);
        let both = pending_receipts(&a);
        let claim = both.iter().find(|receipt| *receipt != release).unwrap();
        match receipts {
            Receipts::ClaimLost => std::fs::remove_file(claim).unwrap(),
            Receipts::ClaimTruncated => std::fs::write(claim, "{").unwrap(),
            Receipts::ReleaseUnreadable => {
                let kept = std::fs::read(release).unwrap();
                std::fs::remove_file(release).unwrap();
                std::fs::create_dir(release).unwrap();
                a.create_with("written since", &["--offline"]);
                std::fs::remove_dir(release).unwrap();
                std::fs::write(release, kept).unwrap();
                assert!(!claim.exists());
            }
        }

        a.bead(["release", &key]);
        assert_released(&a, &b, &key);
        assert_eq!(pending_receipts(&a), Vec::<PathBuf>::new(), "{receipts:?}");
        a.bead(["claim", &key]);
    }
}

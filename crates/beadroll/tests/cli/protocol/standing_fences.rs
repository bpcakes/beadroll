use beadroll_test_support::{Gate, Invocation, Machine, Run, Sandbox, beside, executable};

use crate::fixtures::{crash_after_confirm, crash_before_push, pending_receipts};

const ACCEPTED: &str = "the remote has accepted this command";

/// A claim that was accepted but not answered for, beside an attempt of another thread.
struct Unsettled {
    sandbox: Sandbox,
    a: Machine,
    key: String,
    other: String,
}

impl Unsettled {
    fn new(name: &str) -> Self {
        let (sandbox, a) = crate::this_build_tracker(name);
        let [key, other] = ["claimed before crash", "other pending"].map(|title| a.create(title));
        crash_after_confirm(a.cmd(["claim", &key]));
        let unsettled = Self {
            sandbox,
            a,
            key,
            other,
        };
        unsettled.leave_pending();
        unsettled
    }

    fn leave_pending(&self) {
        crash_before_push(self.a.cmd(["claim", &self.other]).thread("t-2"));
    }

    fn again(&self) -> Invocation<'_> {
        self.a.cmd(["claim", &self.key, "--json"])
    }

    fn refused(&self) -> Run {
        let hook = self.sandbox.origin().join("hooks").join("pre-receive");
        executable(&hook, "#!/bin/sh\nexit 1\n");
        let refused = self.again().run();
        std::fs::remove_file(&hook).unwrap();
        refused
    }
}

#[track_caller]
fn assert_accepted_before(run: &Run, code: &str) {
    run.assert_exit(1).assert_error_code(code);
    assert!(run.stderr.contains(ACCEPTED), "{}", run.stderr);
    let hint = "see with `bead claims` or `bead show` what stands now";
    assert!(run.stderr.contains(hint), "{}", run.stderr);
    let unfounded = ["so it stands", "counts for nothing", "will not help"];
    for unfounded in unfounded
        .into_iter()
        .chain(["try again", "run the command"])
    {
        assert!(!run.stderr.contains(unfounded), "{}", run.stderr);
    }
}

#[test]
fn a_damaged_pending_file_cannot_publish_an_uninitialized_tracker() {
    let (sandbox, machine) = crate::fresh_this_build_machine("empty");
    machine
        .run_json(["sync"])
        .assert_error_code("NOT_INITIALIZED");
    let pending = machine.store().join("pending");
    std::fs::create_dir_all(&pending).unwrap();
    let file = pending.join("01900000-0000-7000-8000-0000000000aa.json");
    std::fs::write(&file, "{").unwrap();

    machine
        .run_json(["claim", "--next"])
        .assert_error_code("NOT_INITIALIZED");
    assert_eq!(sandbox.remote_journal(), None);
    assert!(file.exists());
    machine
        .run_json(["sync"])
        .assert_error_code("NOT_INITIALIZED");
}

#[test]
fn a_failed_receipt_removal_reports_the_release_that_was_delivered() {
    let (sandbox, a) = crate::this_build_tracker("cleanup");
    let key = a.create("to release");
    a.bead(["claim", &key]);
    let gate = Gate::new(&sandbox, "before-delivery");
    let release = a.cmd(["release", &key, "--json"]);
    let (run, receipt) = gate.run_at("atomic-write:meta.json", release, || {
        let [receipt]: [_; 1] = pending_receipts(&a).try_into().unwrap();
        std::fs::remove_file(&receipt).unwrap();
        std::fs::create_dir(&receipt).unwrap();
        receipt
    });

    assert_accepted_before(&run, "IO");
    assert!(
        run.stderr.contains(receipt.to_str().unwrap()),
        "{}",
        run.stderr
    );
    assert!(!run.stderr.contains("before retrying"), "{}", run.stderr);
    assert!(!run.stdout.is_empty(), "the answer was already delivered");
    assert!(a.show(&key).get("claim").is_none());
}

#[test]
fn a_repeated_claim_whose_fence_fails_says_that_it_was_accepted() {
    let tracker = Unsettled::new("fence-fails");
    let a = &tracker.a;
    let unheard = tracker.again().failpoints("push.reply=fail-reply").run();
    assert_accepted_before(&unheard, "UNRESOLVED");
    let lost = "publish.result=error(REMOTE_UNREACHABLE)";
    let lost = tracker.again().failpoints(lost).run();
    assert_accepted_before(&lost, "UNRESOLVED");
    assert!(lost.stderr.contains("publish.result"), "{}", lost.stderr);
    assert_accepted_before(&tracker.refused(), "REMOTE_REFUSED");
    let never_sent = "publish.result=error(IO)";
    let never_sent = tracker.again().failpoints(never_sent).run();
    assert_accepted_before(&never_sent, "IO");
    assert!(
        !never_sent.stderr.contains("before retrying"),
        "{}",
        never_sent.stderr
    );
    for says in [
        "publish.result",
        "check path permissions",
        "should be done again",
    ] {
        assert!(never_sent.stderr.contains(says), "{}", never_sent.stderr);
    }
    let counter = tracker.sandbox.root().join("competing-pushes");
    let path = tracker.sandbox.advance_before_push(&counter);
    let contended = tracker.again().env("PATH", &path);
    let contended = contended.failpoints("backoff@always=skip").run();
    assert_accepted_before(&contended, "SYNC_CONFLICT");
    assert!(
        contended.stderr.contains("\"retryable\": false"),
        "{}",
        contended.stderr
    );
    assert_eq!(pending_receipts(a).len(), 2);

    tracker.again().run().assert_ok();
    assert!(a.show(&tracker.key).get("claim").is_some());
    assert_eq!(pending_receipts(a).len(), 1, "only the other thread's");
}

#[test]
fn a_repeated_claim_whose_fence_fails_does_not_say_that_it_stands_after_a_takeover() {
    let tracker = Unsettled::new("fence-fails-taken");
    let a = &tracker.a;
    let takeover = a.cmd(["takeover", &tracker.key, "-r", "now mine"]);
    takeover.thread("t-3").run().assert_ok();
    tracker.leave_pending();

    let unheard = tracker.again().failpoints("push.reply=fail-reply").run();
    assert_accepted_before(&unheard, "UNRESOLVED");
    assert_accepted_before(&tracker.refused(), "REMOTE_REFUSED");
    tracker.again().run().assert_error_code("ALREADY_CLAIMED");
}

#[test]
fn a_rejected_fence_cannot_turn_a_known_claim_into_a_second_claim_when_its_receipt_is_lost() {
    let (sandbox, a) = crate::this_build_tracker("claim-next");
    let first = a.create("only ready issue");
    crash_after_confirm(a.cmd(["claim", "--next"]));
    let [receipt]: [_; 1] = pending_receipts(&a).try_into().unwrap();
    let b = crate::this_build(&sandbox, "other").synced();
    let second = b.create("ready after the first claim");
    crash_before_push(a.cmd(["claim", &second]).thread("t-2"));
    let push = Gate::new(&sandbox, "before-fence");
    let backoff = Gate::new(&sandbox, "after-rejection");
    let faults = format!("{};{}", push.at("publish.before"), backoff.at("backoff"));
    let retry = a.cmd(["claim", "--next", "--json"]).failpoints(&faults);
    let (run, stopped) = beside(
        || retry.run(),
        |finished| {
            push.meet(finished, || b.create("competing publication"))?;
            backoff.meet(finished, || std::fs::write(&receipt, "{").unwrap())
        },
    );
    assert!(stopped.is_some(), "{run:?}");
    assert_accepted_before(&run, "UNRESOLVED");
    assert!(a.show(&first).get("claim").is_some());
    assert!(a.show(&second).get("claim").is_none());
    assert_eq!(pending_receipts(&a).len(), 2);
}

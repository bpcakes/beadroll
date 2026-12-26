use beadroll_test_support::{Invocation, Machine, Run, Sandbox, executable};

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

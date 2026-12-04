//! `bead claim --next` against a remote that moves while it runs (roll-o388). It chooses its issue
//! in each round of the claim's transaction, on the state that round's fetch merged: a push that
//! loses to another machine's claim of the chosen issue is followed by a round that takes the
//! issue after it, as many times as its bound allows and no more; a push that loses to anything
//! else chooses the same issue again. A run stopped once the remote had accepted its claim, and
//! before its answer was written, is answered for by the next run, which claims nothing more,
//! whether the claim was confirmed at once, after a lost push reply or by recognising it. The
//! losing pushes are made with gates between a round's fetch and its push, never with timing, so
//! machine a runs this build.

use beadroll_store::glob_ending;
use beadroll_test_support::{
    Gate, Json, Machine, Run, Sandbox, beside, code, json_ids, parse_json,
};

use crate::commands::claim_next::{holder, issue, joined, next, published, ready};
use crate::commands::fixtures::{count, ops};

/// The failpoints between a round's fetch and its push, one for each round a test stops: no point
/// takes two specs, and each is reached once a round, so the n-th round stops at the n-th point's
/// n-th hit. As many as `claim --next` goes for issues before it stops.
const BETWEEN_FETCH_AND_PUSH: [&str; 5] = [
    "ownership.before-transaction",
    "ownership.before-publish",
    "claim.before-push",
    "publish.before",
    "push.before",
];

/// Machine a, running this build, with a published tracker of `count` issues nothing blocks,
/// `ex-1` the most urgent, and machine b synced with it.
fn two_machines(sandbox: &Sandbox, count: i64) -> (Machine, Machine) {
    let rows: Vec<Json> = (1..=count)
        .map(|n| issue(&format!("ex-{n}"), n.min(4), None))
        .collect();
    let a = published(sandbox, crate::rust_only(sandbox, "a"), &rows);
    (a, joined(sandbox, "b"))
}

/// `bead claim --next --json` on `a`, its first `rounds` rounds each stopped between fetch and
/// push while `meanwhile` runs with the round's number, from 0, and none waiting between rounds.
fn contended(
    sandbox: &Sandbox,
    a: &Machine,
    rounds: usize,
    mut meanwhile: impl FnMut(usize),
) -> Run {
    let points = &BETWEEN_FETCH_AND_PUSH[..rounds];
    let gates: Vec<Gate> = (0..rounds)
        .map(|round| Gate::new(sandbox, &format!("round-{round}")))
        .collect();
    let mut specs = vec!["backoff@always=skip".to_owned()];
    for (round, (point, gate)) in points.iter().zip(&gates).enumerate() {
        specs.push(gate.at(&format!("{point}@nth({})", round + 1)));
    }
    let failpoints = specs.join(";");
    let (run, stopped) = beside(
        || {
            let claim = a.cmd(["claim", "--next", "--json"]);
            claim.env("BEAD_FAILPOINTS", &failpoints).run()
        },
        |finished| {
            let met = |(round, gate): (usize, &Gate)| gate.meet(finished, || meanwhile(round));
            gates.iter().enumerate().filter_map(met).count()
        },
    );
    assert_eq!(stopped, rounds, "a round was not stopped: {}", run.stderr);
    run
}

/// Machine b claims the issue a has chosen, between a's fetch and its push: a's push is rejected,
/// and its next round, on the state that brought b's claim back, takes the issue after it. The
/// attempt that lost leaves nothing in a's journal.
#[test]
fn claim_next_that_loses_its_push_to_another_claim_takes_the_issue_after_it() {
    let sandbox = crate::sandbox();
    let (a, b) = two_machines(&sandbox, 3);
    let taken = contended(&sandbox, &a, 1, |_| {
        b.bead(["claim", "ex-1"]);
    });
    assert_eq!(taken.returncode(), 0, "{}", taken.stderr);
    let taken = parse_json(&taken.stdout).expect("a list");
    assert_eq!(json_ids(&taken), ["ex-2"]);
    assert_eq!(holder(&a, "ex-1").as_deref(), Some("b-thread-0001"));
    assert_eq!(holder(&a, "ex-2").as_deref(), Some("a-thread-0001"));
    assert_eq!(
        count(&ops(&a, "ex-1"), "claim"),
        1,
        "a's lost claim was kept"
    );
    let info = a.bead(["info"]).expect("info prints a document");
    assert_eq!(info["pending_ownership"], Json::Array(Vec::new()));
    assert_eq!(info["integrity"], Json::Array(Vec::new()));
}

/// A push that loses to something other than a claim of the chosen issue, here b's new issue, is
/// no issue passed over: the next round chooses the same one, however often that happens within
/// the rounds a coordinated command has.
#[test]
fn claim_next_keeps_its_choice_when_the_remote_moved_for_another_reason() {
    let sandbox = crate::sandbox();
    let (a, b) = two_machines(&sandbox, 2);
    let rounds = BETWEEN_FETCH_AND_PUSH.len();
    let taken = contended(&sandbox, &a, rounds, |round| {
        b.bead(["create", &format!("unrelated {round}"), "-p", "4"]);
    });
    assert_eq!(taken.returncode(), 0, "{}", taken.stderr);
    let taken = parse_json(&taken.stdout).expect("a list");
    assert_eq!(json_ids(&taken), ["ex-1"]);
    assert_eq!(holder(&a, "ex-2"), None);
}

/// Each of a's first five rounds loses its push to b's claim of the issue it chose. Having gone
/// for five issues, a stops with `ALREADY_CLAIMED`, naming them and the bound, and holds nothing:
/// the sixth issue is still free, and the next run takes it.
#[test]
fn claim_next_stops_once_it_has_lost_as_many_issues_as_it_goes_for() {
    let sandbox = crate::sandbox();
    let (a, b) = two_machines(&sandbox, 6);
    let bound = BETWEEN_FETCH_AND_PUSH.len();
    let stopped = contended(&sandbox, &a, bound, |round| {
        b.bead(["claim", &format!("ex-{}", round + 1)]);
    });
    assert_eq!(stopped.returncode(), 1, "{}", stopped.stdout);
    assert_eq!(code(&stopped), "ALREADY_CLAIMED");
    let error = parse_json(&stopped.stderr).expect("a JSON error");
    let message = error["error"]["message"].as_str().expect("a message");
    let said = "claim --next stopped after 5 attempts: each issue it went for was claimed by \
                someone else first (ex-1, ex-2, ex-3, ex-4, ex-5); run it again";
    assert_eq!(message, said);
    for n in 1..=bound {
        let key = format!("ex-{n}");
        assert_eq!(holder(&a, &key).as_deref(), Some("b-thread-0001"), "{key}");
    }
    assert_eq!(holder(&a, "ex-6"), None);
    let info = a.bead(["info"]).expect("info prints a document");
    assert_eq!(info["pending_ownership"], Json::Array(Vec::new()));
    assert_eq!(ready(&a, &[]), ["ex-6"]);
    assert_eq!(next(&a, &[]), ["ex-6"]);
}

/// The receipts in `machine`'s store.
fn receipts(machine: &Machine) -> Vec<std::path::PathBuf> {
    glob_ending(&machine.store().join("pending"), ".command")
}

/// `bead claim --next` on `machine`, stopped by the crash hook once the remote has taken its claim
/// and before it counts here or is answered: the receipt it left.
fn stopped_after_the_push(machine: &Machine) -> String {
    let crashed = machine.cmd(["claim", "--next"]);
    let crashed = crashed.env("BEAD_TEST_CRASH_AFTER_PUSH", "1").run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
    let left = receipts(machine);
    assert_eq!(left.len(), 1, "{left:?}");
    std::fs::read_to_string(&left[0]).expect("a receipt")
}

/// A `claim --next` whose claim the remote accepted before the run could answer is recognised by
/// the next run of the same command line, by a receipt that signs `--next`: that run
/// answers with the issue the first took, as any `claim --next` answers, and takes no second one.
#[test]
fn claim_next_run_again_after_the_remote_accepted_it_answers_with_the_issue_it_took() {
    let sandbox = crate::sandbox();
    let (a, _b) = two_machines(&sandbox, 3);
    let signed = stopped_after_the_push(&a);
    assert_eq!(
        signed,
        r#"{"actor": {"agent": "codex", "thread": "a-thread-0001"}, "args": {"command": "claim", "ids": null, "next": true, "offline": false, "remote": null}, "request": null}"#
    );
    let again = a.run(["claim", "--next"]);
    assert_eq!(again.returncode(), 0, "{}", again.stderr);
    let shown = a.run(["show", "ex-1"]).stdout;
    let line = "Claimed ex-1: Issue ex-1 (confirmed)\n";
    assert_eq!(again.stdout, format!("{line}{shown}"));
    assert_eq!(holder(&a, "ex-1").as_deref(), Some("a-thread-0001"));
    assert_eq!(ready(&a, &[]), ["ex-2", "ex-3"]);
    assert_eq!(count(&ops(&a, "ex-1"), "claim"), 1, "claimed again");
    assert!(receipts(&a).is_empty(), "the recognised receipt was kept");
}

/// The failpoint spec that stops `claim --next` once its claim counts here, as it reads the state
/// it answers from: after the point where `claim ID` retires its receipt, before anything is
/// written.
const BEFORE_THE_ANSWER: &str = "view.before-load-pending=exit(97)";

/// `bead claim --next` on `machine` with the failpoint specs `faults`, stopped by
/// [`BEFORE_THE_ANSWER`]: it printed nothing.
fn stopped_before_the_answer(machine: &Machine, faults: &[&str]) {
    let specs = [faults, &[BEFORE_THE_ANSWER]].concat().join(";");
    let stopped = machine.cmd(["claim", "--next"]);
    let stopped = stopped.env("BEAD_FAILPOINTS", &specs).run();
    assert_eq!(stopped.returncode(), 97, "{}", stopped.stderr);
    assert_eq!(stopped.stdout, "");
}

/// A `claim --next` whose claim the remote accepted and that counts here, stopped before its answer
/// was written, keeps its receipt, where `claim ID` would have retired it: the next run answers
/// with the issue the first took and claims nothing more, and the receipt goes once that answer is
/// written.
#[test]
fn claim_next_stopped_before_it_answers_is_answered_for_by_the_next_run() {
    let sandbox = crate::sandbox();
    let (a, _b) = two_machines(&sandbox, 3);
    stopped_before_the_answer(&a, &[]);
    assert_eq!(holder(&a, "ex-1").as_deref(), Some("a-thread-0001"));
    assert_eq!(receipts(&a).len(), 1, "the receipt went before the answer");
    let again = a.run(["claim", "--next", "--json"]);
    assert_eq!(again.returncode(), 0, "{}", again.stderr);
    let again = parse_json(&again.stdout).expect("a list");
    assert_eq!(json_ids(&again), ["ex-1"]);
    assert_eq!(count(&ops(&a, "ex-1"), "claim"), 1, "claimed again");
    assert_eq!(holder(&a, "ex-2"), None);
    assert!(receipts(&a).is_empty(), "the answered receipt was kept");
    assert_eq!(next(&a, &[]), ["ex-2"]);
}

/// A `claim --next` whose push the remote took but whose reply was lost, so that its next round
/// found the claim on the remote and confirmed it, keeps its receipt as a confirmed claim does:
/// stopped before its answer was written, it is answered for by the next run, which claims nothing
/// more.
#[test]
fn claim_next_recovered_after_a_lost_push_reply_and_stopped_before_it_answers_is_answered_for() {
    let sandbox = crate::sandbox();
    let (a, _b) = two_machines(&sandbox, 3);
    stopped_before_the_answer(&a, &["push.reply=fail-reply", "backoff@always=skip"]);
    let info = a.bead(["info"]).expect("info prints a document");
    let recovered = "the lost reply was not recovered in that run";
    assert_eq!(
        info["pending_ownership"],
        Json::Array(Vec::new()),
        "{recovered}"
    );
    assert_eq!(holder(&a, "ex-1").as_deref(), Some("a-thread-0001"));
    assert_eq!(receipts(&a).len(), 1, "the receipt went before the answer");
    let again = a.run(["claim", "--next", "--json"]);
    assert_eq!(again.returncode(), 0, "{}", again.stderr);
    let again = parse_json(&again.stdout).expect("a list");
    assert_eq!(json_ids(&again), ["ex-1"]);
    assert_eq!(count(&ops(&a, "ex-1"), "claim"), 1, "claimed again");
    assert_eq!(holder(&a, "ex-2"), None);
    assert!(receipts(&a).is_empty(), "the answered receipt was kept");
}

/// A run that recognised an earlier run's accepted claim, stopped in its turn before its answer was
/// written, leaves the receipt as it found it: the run after it still answers with that issue.
#[test]
fn claim_next_retry_stopped_before_it_answers_leaves_the_receipt_for_the_next() {
    let sandbox = crate::sandbox();
    let (a, _b) = two_machines(&sandbox, 3);
    let signed = stopped_after_the_push(&a);
    stopped_before_the_answer(&a, &[]);
    let left = receipts(&a);
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(
        std::fs::read_to_string(&left[0]).expect("a receipt"),
        signed
    );
    let again = a.run(["claim", "--next"]);
    assert_eq!(again.returncode(), 0, "{}", again.stderr);
    assert!(
        again.stdout.starts_with("Claimed ex-1: "),
        "{}",
        again.stdout
    );
    assert_eq!(count(&ops(&a, "ex-1"), "claim"), 1, "claimed again");
    assert_eq!(ready(&a, &[]), ["ex-2", "ex-3"]);
    assert!(receipts(&a).is_empty(), "the answered receipt was kept");
}

/// The claim an earlier run left accepted has ended, taken over and released, before the run was
/// repeated: the retry claims nothing in its place and says the claim ended, `NOT_OWNER` as a
/// repeated `claim ID` says, and the run after it chooses afresh.
#[test]
fn claim_next_run_again_after_its_claim_ended_says_so_and_claims_nothing() {
    let sandbox = crate::sandbox();
    let (a, b) = two_machines(&sandbox, 3);
    stopped_after_the_push(&a);
    b.bead(["sync"]);
    b.bead(["takeover", "ex-1", "-r", "a went quiet"]);
    b.bead(["release", "ex-1"]);
    let again = a.run(["claim", "--next", "--json"]);
    assert_eq!(code(&again), "NOT_OWNER");
    assert!(again.stderr.contains("has since ended"), "{}", again.stderr);
    assert_eq!(holder(&a, "ex-1"), None);
    assert_eq!(holder(&a, "ex-2"), None);
    assert!(receipts(&a).is_empty(), "the recognised receipt was kept");
    assert_eq!(next(&a, &[]), ["ex-1"]);
}

/// The claim an earlier run left accepted was taken over before the run was repeated: the retry
/// claims nothing in its place and says the issue is held by another, as a repeated `claim ID`
/// does, and the run after it takes the next issue.
#[test]
fn claim_next_run_again_after_its_issue_changed_hands_says_so_and_claims_nothing() {
    let sandbox = crate::sandbox();
    let (a, b) = two_machines(&sandbox, 3);
    stopped_after_the_push(&a);
    b.bead(["sync"]);
    b.bead(["takeover", "ex-1", "-r", "a went quiet"]);
    let again = a.run(["claim", "--next", "--json"]);
    assert_eq!(code(&again), "ALREADY_CLAIMED");
    assert!(again.stderr.contains("is now held by"), "{}", again.stderr);
    assert_eq!(holder(&a, "ex-1").as_deref(), Some("b-thread-0001"));
    assert_eq!(holder(&a, "ex-2"), None);
    assert!(receipts(&a).is_empty(), "the recognised receipt was kept");
    assert_eq!(next(&a, &[]), ["ex-2"]);
}

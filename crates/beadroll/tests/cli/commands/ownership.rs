//! What bead prints of who held each issue (roll-lqjj.40): two machines that claim, release, take
//! over and close, an offline claim that loses to the owner of the time and one settled later, a
//! close and a release that come too late, and a claim that lost, each write's answer and then the
//! reading commands on both machines, human and `--json`, as this build printed them at 9cbd60a,
//! before an issue's ownership history was kept with its texts; and last, writes that answer with
//! issues whose description, comments and history they read in (a repeated claim, an update of an
//! issue already held, a takeover, updates that close). Ids, keys, machines, commits,
//! times and paths are normalised as the goldens' are (`golden/normal.rs`); a change of output
//! edits `ownership/transcript.txt` by hand in the same change. Beside it, a takeover run again
//! after its first run died once the remote had accepted it answers with the issue whole, a
//! takeover records its reason in every claim it writes, and one of an issue already the actor's
//! says so rather than echo a reason no claim records, also when it answers for an earlier run's
//! attempt recognised by its receipt after a round of its own the remote rejected, or for a run
//! stopped before it answered.

use std::path::Path;

use beadroll_core::json::{Format, write};
use beadroll_store::glob_ending;
use beadroll_test_support::events::{Event, id_at};
use beadroll_test_support::{Gate, Json, Machine, beside, git, json, json_id};

use crate::golden::Transcript;

/// The issues, imported with keys of their own so that what lists them by key lists them alike on
/// every run.
const ISSUES: &str = r#"{"id":"ow-1","title":"Released","description":"A long text","notes":"kept with the texts","status":"open","priority":1,"issue_type":"task","created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z","created_by":"seed"}
{"id":"ow-2","title":"Taken over, closed too late","description":"Its own text","status":"open","priority":2,"issue_type":"task","created_at":"2026-01-01T01:00:00Z","updated_at":"2026-01-01T01:00:00Z","created_by":"seed","comments":[{"id":21,"issue_id":"ow-2","author":"seed","text":"a comment of its own","created_at":"2026-01-01T01:30:00Z"}]}
{"id":"ow-3","title":"Closed by its owner","status":"open","priority":2,"issue_type":"bug","created_at":"2026-01-01T02:00:00Z","updated_at":"2026-01-01T02:00:00Z","created_by":"seed"}
{"id":"ow-4","title":"Offline claim lost","status":"open","priority":2,"issue_type":"task","created_at":"2026-01-01T03:00:00Z","updated_at":"2026-01-01T03:00:00Z","created_by":"seed"}
{"id":"ow-5","title":"Offline claim settled","status":"open","priority":2,"issue_type":"task","created_at":"2026-01-01T04:00:00Z","updated_at":"2026-01-01T04:00:00Z","created_by":"seed"}
{"id":"ow-6","title":"Taken over, released too late","status":"open","priority":3,"issue_type":"task","created_at":"2026-01-01T05:00:00Z","updated_at":"2026-01-01T05:00:00Z","created_by":"seed"}
{"id":"ow-7","title":"Reopened, claimed, lost to","description":"Text of its own","status":"open","priority":2,"issue_type":"feature","created_at":"2026-01-01T06:00:00Z","updated_at":"2026-01-01T06:00:00Z","created_by":"seed","comments":[{"id":22,"issue_id":"ow-7","author":"seed","text":"another comment","created_at":"2026-01-01T06:30:00Z"}]}
{"id":"ow-8","title":"Closed through update","status":"open","priority":2,"issue_type":"task","created_at":"2026-01-01T07:00:00Z","updated_at":"2026-01-01T07:00:00Z","created_by":"seed"}
"#;

/// The keys of [`ISSUES`].
const KEYS: [&str; 8] = [
    "ow-1", "ow-2", "ow-3", "ow-4", "ow-5", "ow-6", "ow-7", "ow-8",
];

/// What both machines are asked once the work is done (not `info` or `machines`, which list
/// machines by their ids).
const READINGS: &[&[&str]] = &[
    &["export"],
    &["claims"],
    &["claims", "--json"],
    &["prime"],
    &["list", "--all"],
    &["list", "--all", "--json"],
    &["ready"],
    &["ready", "--json"],
    &["blocked"],
    &["blocked", "--json"],
];

fn transcript_path() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/cli/commands/ownership/transcript.txt")
}

/// Two machines' work, recorded on `t`: every ending of a claim there is, and a claim that lost.
fn work(t: &mut Transcript, sandbox: &beadroll_test_support::Sandbox, a: &Machine, b: &Machine) {
    let issues = sandbox.root().join("issues.jsonl");
    std::fs::write(&issues, ISSUES).expect("the export");
    let import = issues.display().to_string();
    t.record(a, &["init", "--prefix", "ow", "--import", &import]);
    t.record(a, &["machines", "--name", &format!("{}=own-a", a.id())]);
    // texts written here, beside the imported ones (a comment would export a number its id makes)
    t.record(a, &["update", "ow-1", "--design", "drawn here"]);
    t.record(a, &["sync"]);
    t.record(b, &["sync"]);
    // ended by a release, with a reason
    t.record(a, &["claim", "ow-1"]);
    t.record(a, &["release", "ow-1", "-r", "handing back", "--json"]);
    // taken over with a reason, and the old owner's close comes too late: superseded
    t.record(a, &["claim", "ow-2", "--json"]);
    t.record(b, &["sync"]);
    t.record(b, &["takeover", "ow-2", "-r", "a looked dead", "--json"]);
    // a machine has an id once it has written; named, unrecorded: `machines` lists both machines
    // by their ids, which each run mints anew, so their order is the run's
    let named = b.run(["machines", "--name", &format!("{}=own-b", b.id()), "--json"]);
    assert_eq!(named.returncode(), 0, "{}", named.stderr);
    t.record(a, &["close", "ow-2", "-r", "done"]);
    // ended by its owner's close
    t.record(b, &["claim", "ow-3"]);
    t.record(b, &["close", "ow-3", "-r", "finished", "--json"]);
    // an offline claim while another holds the issue, then that owner's close, which saw it
    t.record(a, &["sync"]);
    t.record(a, &["claim", "ow-4"]);
    t.record(b, &["claim", "ow-4", "--offline", "--json"]);
    t.record(b, &["sync"]);
    t.record(a, &["sync"]);
    t.record(a, &["show", "ow-4"]);
    t.record(a, &["close", "ow-4", "-r", "closed over it"]);
    // an offline claim settled later: claimed online by its owner, then released
    t.record(b, &["claim", "ow-5", "--offline"]);
    t.record(b, &["claim", "ow-5"]);
    t.record(b, &["release", "ow-5"]);
    // taken over while its owner was away, whose release then comes too late
    t.record(a, &["sync"]);
    t.record(a, &["claim", "ow-6"]);
    t.record(b, &["sync"]);
    t.record(b, &["takeover", "ow-6", "-r", "stale"]);
    t.record(a, &["release", "ow-6", "--offline"]);
    t.record(a, &["sync"]);
    // a claim ended by a reopen, and one by a close through update
    t.record(b, &["claim", "ow-7"]);
    t.record(b, &["reopen", "ow-7"]);
    t.record(b, &["claim", "ow-8"]);
    t.record(b, &["update", "ow-8", "--status", "closed", "--json"]);
    t.record(a, &["sync"]);
    t.record(b, &["sync"]);
    t.record(a, &["sync"]);
    t.record(a, &["claim", "ow-7"]);
    plant_lost_claim(a, "ow-7");
    t.note("a third machine's online claim of ow-7, which had not seen a's, planted in a's store");
    t.record(a, &["show", "ow-7"]);
    t.record(a, &["show", "ow-7", "--json"]);
    // an offline claim nobody settles
    t.record(a, &["claim", "ow-1", "--offline"]);
}

/// What a write that reads in the issue's texts to answer prints of issues with a description,
/// comments and a history (ow-7's lost claim, ow-2's close that came too late): a claim and an
/// update of an issue its machine already holds, a takeover, and updates that close, each ending
/// a published claim.
fn again(t: &mut Transcript, a: &Machine) {
    t.note("writes that answer with issues whose texts and histories they read in");
    t.record(a, &["claim", "ow-7", "--json"]);
    t.record(a, &["update", "ow-7", "--claim", "--json"]);
    t.record(a, &["sync"]);
    t.record(a, &["takeover", "ow-2", "-r", "b moved on", "--json"]);
    t.record(a, &["update", "ow-2", "--status", "closed", "--json"]);
    t.record(a, &["update", "ow-7", "--status", "closed", "--json"]);
}

/// Plants in `machine`'s store a third machine's journal holding an online claim of `key` that
/// saw only its create, placed after the claim `machine` holds: no remote accepts two claims of
/// one issue, so a journal holds a claim that lost only when one was planted.
pub(crate) fn plant_lost_claim(machine: &Machine, key: &str) {
    let shown = machine.show(key);
    let held = shown["claim"]["id"].as_str().expect("a claim").to_owned();
    let log = machine.bead(["log", key]).expect("its log");
    let created = (log.as_array().expect("a log").iter())
        .find(|entry| entry["op"].as_str() == Some("create"))
        .and_then(|entry| entry["event"].as_str())
        .expect("its create")
        .to_owned();
    let millis = u64::from_str_radix(&held.replace('-', "")[..12], 16).expect("a time");
    let claim = Event::new(&id_at(millis + 5, 1), "claim")
        .replica("fffffff1")
        .deps(&[&created])
        .issue(&created)
        .data(json!({"mode": "online"}));
    let line = write(&Json::from(claim), Format::COMPACT).expect("a record");
    let journal = machine.store().join("events/fffffff1");
    std::fs::create_dir_all(&journal).expect("a journal's folder");
    std::fs::write(journal.join("000001.jsonl"), format!("{line}\n")).expect("its record");
}

#[test]
fn every_end_of_a_claim_prints_as_it_did() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "own-a");
    let b = crate::rust_only(&sandbox, "own-b");
    let mut t = Transcript::new("ownership", &sandbox);
    work(&mut t, &sandbox, &a, &b);
    for machine in [&a, &b] {
        t.note(&format!("what {} reads", machine.name()));
        for key in KEYS {
            t.record(machine, &["show", key]);
            t.record(machine, &["show", key, "--json"]);
        }
        t.record(machine, &["show", "ow-1", "ow-2", "ow-7", "--json"]);
        for args in READINGS {
            t.record(machine, args);
        }
    }
    again(&mut t, &a);
    t.finish_at(&transcript_path());
}

/// A takeover whose first run died once the remote had accepted it, run again, finds its takeover
/// accepted and answers with the issue whole, its description and comment read in from the texts:
/// the projection the retry's merge saved already holds the takeover, so nothing replays it.
#[test]
fn a_retried_takeover_answers_with_the_issue_whole() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "own-a");
    let b = crate::rust_only(&sandbox, "own-b");
    let issues = sandbox.root().join("issues.jsonl");
    std::fs::write(&issues, ISSUES).expect("the export");
    let import = issues.display().to_string();
    a.bead(["init", "--prefix", "ow", "--import", &import]);
    b.bead(["sync"]);
    // b has a journal of its own before the takeover, as a's projection knows
    b.bead(["comments", "add", "ow-1", "b was here"]);
    a.bead(["sync"]);
    a.bead(["claim", "ow-2"]);
    b.bead(["sync"]);
    b.bead(["list"]);
    let first = (b.cmd(["takeover", "ow-2", "-r", "a looked dead", "--json"]))
        .env("BEAD_FAILPOINTS", "ownership.after-publish-ok=exit(99)")
        .run();
    assert_eq!(first.returncode(), 99, "{}", first.stderr);
    let answer = b
        .bead(["takeover", "ow-2", "-r", "a looked dead"])
        .expect("an answer");
    let item = &answer[0];
    assert_eq!(
        item["description"].as_str(),
        Some("Its own text"),
        "{item:?}"
    );
    let comments = item["comments"].as_array().map(|comments| comments.len());
    assert_eq!(comments, Some(1), "{item:?}");
}

/// What `recap --all` sums up of each claim of `key` on `machine`, oldest first.
fn claim_summaries(machine: &Machine, key: &str) -> Vec<String> {
    let recap = machine.bead(["recap", "--all"]).expect("a recap");
    let workspaces = recap["workspaces"].as_array().expect("its trackers");
    (workspaces.iter())
        .flat_map(|workspace| workspace["events"].as_array().expect("its events"))
        .filter(|event| event["issue"] == json!(key) && event["op"] == json!("claim"))
        .map(|event| event["summary"].as_str().expect("a summary").to_owned())
        .collect()
}

/// A takeover records its reason in every claim it writes, which is where `recap` reads it: of an
/// issue another owner holds, its claim names theirs; of one nobody holds, it names none and keeps
/// the reason all the same (it kept none, so the reason its answer echoed was nowhere).
#[test]
fn a_takeover_records_its_reason_in_every_claim_it_writes() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "own-a");
    a.bead(["init", "--prefix", "ex"]);
    let create = |title: &str| json_id(&a.bead(["create", title]).expect("an issue"));
    let (theirs, free) = (create("theirs"), create("free"));
    let claimed = a.cmd(["claim", &theirs]).thread("other-thread").run();
    assert_eq!(claimed.returncode(), 0, "{}", claimed.stderr);
    let reason = "same task, new session";
    let took = a.run(["takeover", &theirs, &free, "-r", reason]);
    assert_eq!(took.returncode(), 0, "{}", took.stderr);
    let lines: Vec<&str> = took.stdout.lines().collect();
    assert_eq!(
        lines,
        [
            format!("Took over {theirs} (generation 2): {reason}"),
            format!("Took over {free} (generation 1): {reason}"),
        ],
        "{}",
        took.stdout
    );
    assert_eq!(
        claim_summaries(&a, &theirs),
        ["claim".to_owned(), format!("takeover: {reason}")]
    );
    assert_eq!(claim_summaries(&a, &free), [format!("claim: {reason}")]);
}

/// A takeover of an issue the actor already holds writes no claim of it, so no reason is recorded
/// for it: the answer says the issue was already the actor's and that the reason given is not
/// recorded, rather than echo it, and `--json` marks it `unchanged`, as `close -r` answers for an
/// issue already closed. The issues it did claim, another thread's and one nobody held, are
/// answered as taken over, with the reason their claims record. So with a remote and with none.
#[test]
fn a_takeover_of_an_issue_already_yours_says_so_rather_than_echo_its_reason() {
    let (sandbox, alone) = (crate::sandbox(), crate::sandbox());
    let online = crate::rust_only(&sandbox, "own-a");
    let local = crate::rust_only(&alone, "own-l");
    git(["remote", "remove", "origin"], Some(local.checkout()));
    for a in [&online, &local] {
        a.bead(["init", "--prefix", "ex"]);
        let create = |title: &str| json_id(&a.bead(["create", title]).expect("an issue"));
        let (mine, theirs, free) = (create("mine"), create("theirs"), create("free"));
        a.bead(["claim", &mine]);
        let claimed = a.cmd(["claim", &theirs]).thread("other-thread").run();
        assert_eq!(claimed.returncode(), 0, "{}", claimed.stderr);
        let reason = "same task, new session";
        let took = a.run(["takeover", &mine, &theirs, &free, "-r", reason]);
        assert_eq!(took.returncode(), 0, "{}", took.stderr);
        assert_eq!(
            took.stdout.lines().collect::<Vec<_>>(),
            [
                format!("Already yours: {mine} (generation 1)"),
                format!("Took over {theirs} (generation 2): {reason}"),
                format!("Took over {free} (generation 1): {reason}"),
                format!("{mine} was already yours: the reason given is not recorded"),
            ],
            "{}",
            a.name()
        );
        assert_eq!(claim_summaries(a, &mine), ["claim"], "{}", a.name());
        // answered, before any other command could retire it as stale
        assert!(
            receipts(a).is_empty(),
            "{}: the answered receipt was kept",
            a.name()
        );
        // all three are the actor's now: a takeover of two of them writes nothing and marks each
        let again = a.bead(["takeover", &free, &theirs, "-r", "again"]);
        let again = again.expect("an answer");
        let marked: Vec<_> = (again.as_array().expect("a list").iter())
            .map(|item| item["unchanged"].as_str())
            .collect();
        assert_eq!(marked, [Some("already yours"); 2], "{}", a.name());
        assert_eq!(
            claim_summaries(a, &theirs),
            ["claim".to_owned(), format!("takeover: {reason}")],
            "{}",
            a.name()
        );
    }
}

/// A takeover whose first round's push the remote rejected, and whose next round recognised by its
/// receipt the attempt a run of the same command line made in between, answers for the claims that
/// attempt wrote, not for what its own rejected round found. That round found both issues held by
/// b; by the time the other run decided, one was already a's, taken over with another reason, so
/// its attempt claimed only the other. The answer says so: the first taken over with the reason
/// given, the second already a's, with that reason not recorded for it.
#[test]
fn a_takeover_recognised_after_a_rejected_round_answers_for_the_attempt_it_recognised() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "own-a");
    let b = crate::rust_only(&sandbox, "own-b");
    a.bead(["init", "--prefix", "ex"]);
    let create = |title: &str| json_id(&a.bead(["create", title]).expect("an issue"));
    let (theirs, mine) = (create("theirs"), create("mine"));
    b.bead(["sync"]);
    b.bead(["claim", &theirs, &mine]);
    let reason = "b went quiet";
    let takeover = ["takeover", theirs.as_str(), mine.as_str(), "-r", reason];
    // the first round stops between its fetch and its push, and again in the unlocked wait after
    let (pushing, waiting) = (
        Gate::new(&sandbox, "pushing"),
        Gate::new(&sandbox, "waiting"),
    );
    let faults = [pushing.at("claim.before-push"), waiting.at("backoff")].join(";");
    let (answered, stopped) = beside(
        || a.cmd(takeover).env("BEAD_FAILPOINTS", &faults).run(),
        |finished| {
            // b publishes after a's fetch, so the remote rejects a's push
            let rejected = pushing.meet(finished, || {
                b.bead(["create", "unrelated"]);
                b.bead(["sync"]);
            });
            // before the next round: mine becomes a's, with another reason, and a run of the same
            // command line has its takeover of theirs accepted and dies before it counts here
            let recognised = waiting.meet(finished, || {
                a.bead(["takeover", &mine, "-r", "another reason"]);
                let died = a.cmd(takeover).env("BEAD_TEST_CRASH_AFTER_PUSH", "1").run();
                assert_eq!(died.returncode(), 99, "{}", died.stderr);
            });
            rejected.is_some() && recognised.is_some()
        },
    );
    assert!(stopped, "a round was not stopped: {}", answered.stderr);
    assert_eq!(answered.returncode(), 0, "{}", answered.stderr);
    assert_eq!(
        answered.stdout.lines().collect::<Vec<_>>(),
        [
            format!("Took over {theirs} (generation 2): {reason}"),
            format!("Already yours: {mine} (generation 2)"),
            format!("{mine} was already yours: the reason given is not recorded"),
        ]
    );
    // the recognised attempt's claim is the only one the takeover's command line wrote
    assert_eq!(
        claim_summaries(&a, &theirs),
        ["claim".to_owned(), format!("takeover: {reason}")]
    );
    assert_eq!(
        claim_summaries(&a, &mine),
        ["claim", "takeover: another reason"]
    );
    assert!(receipts(&a).is_empty(), "the answered receipt was kept");
}

/// The receipts in `machine`'s store.
fn receipts(machine: &Machine) -> Vec<std::path::PathBuf> {
    glob_ending(&machine.store().join("pending"), ".command")
}

/// A takeover stopped once its claim counts here, as it reads the state it answers from and before
/// its answer is written, keeps its receipt: the next run of the same command line recognises the
/// attempt and answers it as taken over, with the reason its claim records, rather than as an
/// issue already the actor's whose reason is not recorded. It writes no second claim, and the
/// receipt goes once that answer is written.
#[test]
fn a_takeover_stopped_before_it_answers_is_answered_for_by_the_next_run() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "own-a");
    a.bead(["init", "--prefix", "ex"]);
    let theirs = json_id(&a.bead(["create", "theirs"]).expect("an issue"));
    let claimed = a.cmd(["claim", &theirs]).thread("other-thread").run();
    assert_eq!(claimed.returncode(), 0, "{}", claimed.stderr);
    let reason = "other-thread went quiet";
    let takeover = ["takeover", theirs.as_str(), "-r", reason];
    let stop = "view.before-load-pending=exit(97)";
    let stopped = a.cmd(takeover).env("BEAD_FAILPOINTS", stop).run();
    assert_eq!(stopped.returncode(), 97, "{}", stopped.stderr);
    assert_eq!(stopped.stdout, "");
    let taken = ["claim".to_owned(), format!("takeover: {reason}")];
    assert_eq!(
        claim_summaries(&a, &theirs),
        taken,
        "stopped before its claim"
    );
    assert_eq!(receipts(&a).len(), 1, "the receipt went before the answer");
    let again = a.run(takeover);
    assert_eq!(again.returncode(), 0, "{}", again.stderr);
    let line = format!("Took over {theirs} (generation 2): {reason}\n");
    assert_eq!(again.stdout, line);
    assert_eq!(claim_summaries(&a, &theirs), taken, "claimed again");
    assert!(receipts(&a).is_empty(), "the answered receipt was kept");
}

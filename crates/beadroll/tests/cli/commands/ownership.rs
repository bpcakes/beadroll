use std::path::Path;
use std::process::Stdio;

use beadroll_core::json::{Format, write};
use beadroll_store::glob_ending;
use beadroll_test_support::events::{Event, id_at};
use beadroll_test_support::{Gate, Json, Machine, beside, git, json, json_id};

use crate::golden::Transcript;

const ISSUES: &str = r#"{"id":"ow-1","title":"Released","description":"A long text","notes":"kept with the texts","status":"open","priority":1,"issue_type":"task","created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z","created_by":"seed"}
{"id":"ow-2","title":"Taken over, closed too late","description":"Its own text","status":"open","priority":2,"issue_type":"task","created_at":"2026-01-01T01:00:00Z","updated_at":"2026-01-01T01:00:00Z","created_by":"seed","comments":[{"id":21,"issue_id":"ow-2","author":"seed","text":"a comment of its own","created_at":"2026-01-01T01:30:00Z"}]}
{"id":"ow-3","title":"Closed by its owner","status":"open","priority":2,"issue_type":"bug","created_at":"2026-01-01T02:00:00Z","updated_at":"2026-01-01T02:00:00Z","created_by":"seed"}
{"id":"ow-4","title":"Offline claim lost","status":"open","priority":2,"issue_type":"task","created_at":"2026-01-01T03:00:00Z","updated_at":"2026-01-01T03:00:00Z","created_by":"seed"}
{"id":"ow-5","title":"Offline claim settled","status":"open","priority":2,"issue_type":"task","created_at":"2026-01-01T04:00:00Z","updated_at":"2026-01-01T04:00:00Z","created_by":"seed"}
{"id":"ow-6","title":"Taken over, released too late","status":"open","priority":3,"issue_type":"task","created_at":"2026-01-01T05:00:00Z","updated_at":"2026-01-01T05:00:00Z","created_by":"seed"}
{"id":"ow-7","title":"Reopened, claimed, lost to","description":"Text of its own","status":"open","priority":2,"issue_type":"feature","created_at":"2026-01-01T06:00:00Z","updated_at":"2026-01-01T06:00:00Z","created_by":"seed","comments":[{"id":22,"issue_id":"ow-7","author":"seed","text":"another comment","created_at":"2026-01-01T06:30:00Z"}]}
{"id":"ow-8","title":"Closed through update","status":"open","priority":2,"issue_type":"task","created_at":"2026-01-01T07:00:00Z","updated_at":"2026-01-01T07:00:00Z","created_by":"seed"}
"#;

const KEYS: [&str; 8] = [
    "ow-1", "ow-2", "ow-3", "ow-4", "ow-5", "ow-6", "ow-7", "ow-8",
];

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

fn work(t: &mut Transcript, sandbox: &beadroll_test_support::Sandbox, a: &Machine, b: &Machine) {
    let issues = sandbox.root().join("issues.jsonl");
    std::fs::write(&issues, ISSUES).expect("the export");
    let import = issues.display().to_string();
    t.record(a, &["init", "--prefix", "ow", "--import", &import]);
    t.record(a, &["machines", "--name", &format!("{}=own-a", a.id())]);
    t.record(a, &["update", "ow-1", "--design", "drawn here"]);
    t.record(a, &["sync"]);
    t.record(b, &["sync"]);
    t.record(a, &["claim", "ow-1"]);
    t.record(a, &["release", "ow-1", "-r", "handing back", "--json"]);
    t.record(a, &["claim", "ow-2", "--json"]);
    t.record(b, &["sync"]);
    t.record(b, &["takeover", "ow-2", "-r", "a looked dead", "--json"]);
    let named = b.run(["machines", "--name", &format!("{}=own-b", b.id()), "--json"]);
    assert_eq!(named.returncode(), 0, "{}", named.stderr);
    t.record(a, &["close", "ow-2", "-r", "done"]);
    t.record(b, &["claim", "ow-3"]);
    t.record(b, &["close", "ow-3", "-r", "finished", "--json"]);
    t.record(a, &["sync"]);
    t.record(a, &["claim", "ow-4"]);
    t.record(b, &["claim", "ow-4", "--offline", "--json"]);
    t.record(b, &["sync"]);
    t.record(a, &["sync"]);
    t.record(a, &["show", "ow-4"]);
    t.record(a, &["close", "ow-4", "-r", "closed over it"]);
    t.record(b, &["claim", "ow-5", "--offline"]);
    t.record(b, &["claim", "ow-5"]);
    t.record(b, &["release", "ow-5"]);
    t.record(a, &["sync"]);
    t.record(a, &["claim", "ow-6"]);
    t.record(b, &["sync"]);
    t.record(b, &["takeover", "ow-6", "-r", "stale"]);
    t.record(a, &["release", "ow-6", "--offline"]);
    t.record(a, &["sync"]);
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
    t.record(a, &["claim", "ow-1", "--offline"]);
}

fn again(t: &mut Transcript, a: &Machine) {
    t.note("writes that answer with issues whose texts and histories they read in");
    t.record(a, &["claim", "ow-7", "--json"]);
    t.record(a, &["update", "ow-7", "--claim", "--json"]);
    t.record(a, &["sync"]);
    t.record(a, &["takeover", "ow-2", "-r", "b moved on", "--json"]);
    t.record(a, &["update", "ow-2", "--status", "closed", "--json"]);
    t.record(a, &["update", "ow-7", "--status", "closed", "--json"]);
}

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

fn claim_summaries(machine: &Machine, key: &str) -> Vec<String> {
    let recap = machine.bead(["recap", "--all"]).expect("a recap");
    let workspaces = recap["workspaces"].as_array().expect("its trackers");
    (workspaces.iter())
        .flat_map(|workspace| workspace["events"].as_array().expect("its events"))
        .filter(|event| event["issue"] == json!(key) && event["op"] == json!("claim"))
        .map(|event| event["summary"].as_str().expect("a summary").to_owned())
        .collect()
}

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
        assert!(
            receipts(a).is_empty(),
            "{}: the answered receipt was kept",
            a.name()
        );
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
    let (pushing, waiting) = (
        Gate::new(&sandbox, "pushing"),
        Gate::new(&sandbox, "waiting"),
    );
    let faults = [pushing.at("claim.before-push"), waiting.at("backoff")].join(";");
    let (answered, stopped) = beside(
        || a.cmd(takeover).env("BEAD_FAILPOINTS", &faults).run(),
        |finished| {
            // b publishes after a's fetch, so a's push is rejected
            let rejected = pushing.meet(finished, || {
                b.bead(["create", "unrelated"]);
                b.bead(["sync"]);
            });
            // before round two: mine becomes a's, and another run's takeover of theirs is accepted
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

fn receipts(machine: &Machine) -> Vec<std::path::PathBuf> {
    glob_ending(&machine.store().join("pending"), ".command")
}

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

#[test]
fn a_takeover_whose_reader_went_away_is_answered_for_by_the_next_run() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "own-a");
    a.bead(["init", "--prefix", "ex"]);
    let theirs = json_id(&a.bead(["create", "theirs"]).expect("an issue"));
    let claimed = a.cmd(["claim", &theirs]).thread("other-thread").run();
    assert_eq!(claimed.returncode(), 0, "{}", claimed.stderr);
    let reason = "other-thread went quiet";
    let takeover = ["takeover", theirs.as_str(), "-r", reason];
    let (reader, writer) = std::io::pipe().expect("a pipe");
    drop(reader);
    let gone = (a.cmd(takeover).command())
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(Stdio::piped())
        .output()
        .expect("a run");
    assert!(gone.status.success(), "{gone:?}");
    assert_eq!(receipts(&a).len(), 1, "the receipt went unanswered");
    let again = a.run(takeover);
    assert_eq!(again.returncode(), 0, "{}", again.stderr);
    let line = format!("Took over {theirs} (generation 2): {reason}\n");
    assert_eq!(again.stdout, line);
    assert!(receipts(&a).is_empty(), "the answered receipt was kept");
}

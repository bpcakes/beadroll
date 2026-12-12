use beadroll_core::json::{Object, Value};
use beadroll_core::op::OpName;
use beadroll_store::{Endpoint, Workspace, replica_id};
use beadroll_sync::{publish_soon, synchronise, writing};
use beadroll_test_support::store::{Arrival, MergeWindow};
use beadroll_test_support::{Machine, json, json_line};

use crate::support::{
    Gate, LocalIssue, actor, alongside, claim_command, local_issue, sandbox, workspace,
};

const COUNTED: (&str, &str) = (
    "BEAD_FAILPOINTS",
    "projection.read@nth(1000000)=sleep(0);sync.keys-before@nth(1000000)=sleep(0)",
);

fn reads(ws: &Workspace) -> u64 {
    ws.settings.failpoints.hits("projection.read")
}

fn keys_kept(ws: &Workspace) -> u64 {
    ws.settings.failpoints.hits("sync.keys-before")
}

#[test]
fn a_sync_that_brings_nothing_reads_the_state_once() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a").initialized("ex");
    a.bead(["create", "x"]);
    a.bead(["create", "y", "--offline"]);
    let ws = workspace(&a, sandbox.origin(), &[COUNTED]);
    let synced = synchronise(&ws, &Endpoint::at(sandbox.origin()).unwrap()).expect("a sync");
    assert_eq!(reads(&ws), 1);
    assert_eq!((synced.pulled, synced.pushed, synced.issues), (0, 1, 2));
    assert!(synced.renamed.is_empty(), "{:?}", synced.renamed);
    assert_eq!(keys_kept(&ws), 0);
    let again = synchronise(&ws, &Endpoint::at(sandbox.origin()).unwrap()).expect("a sync");
    assert_eq!(reads(&ws), 2);
    assert_eq!((again.pulled, again.pushed, again.issues), (0, 0, 2));
}

#[test]
fn a_sync_that_brings_a_rename_reads_the_state_before_and_after_its_merge() {
    let sandbox = sandbox();
    let record = json!({
        "id": "ex-a",
        "title": "A",
        "status": "open",
        "priority": 2,
        "issue_type": "task",
        "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-01T00:00:00Z",
        "created_by": "seed",
    });
    let path = sandbox.root().join("ext.jsonl");
    let line = json_line(&record) + "\n";
    std::fs::write(&path, line).unwrap();
    let path = path.to_str().expect("a UTF-8 path");
    let (m1, m2) = (Machine::new(&sandbox, "m1"), Machine::new(&sandbox, "m2"));
    m1.bead(["init", "--prefix", "ex"]);
    m2.bead(["sync"]);
    m1.bead(["import", path]);
    m2.bead(["import", path, "--offline"]);
    let ws = workspace(&m2, sandbox.origin(), &[COUNTED]);
    let synced = synchronise(&ws, &Endpoint::at(sandbox.origin()).unwrap()).expect("a sync");
    assert_eq!(reads(&ws), 2);
    assert_eq!((synced.pulled, synced.issues), (1, 2));
    assert_eq!(synced.renamed.len(), 1, "{:?}", synced.renamed);
    let renamed = &synced.renamed[0];
    assert_eq!(renamed.from, "ex-a");
    assert_eq!(keys_kept(&ws), 1);
    let again = synchronise(&ws, &Endpoint::at(sandbox.origin()).unwrap()).expect("a sync");
    assert!(again.renamed.is_empty(), "{:?}", again.renamed);
    assert_eq!(reads(&ws), 3);
    assert_eq!(keys_kept(&ws), 1);
}

#[test]
fn a_published_write_reads_the_state_for_its_transaction_and_its_merge() {
    let sandbox = sandbox();
    let LocalIssue { a, key, ws, actor } = local_issue(&sandbox, &[COUNTED]);
    writing(&ws, &actor, |tx| {
        let uid = tx.state()?.resolve(&key).expect("the issue").uid();
        let mut data = Object::new();
        data.insert("text".into(), Value::from("noted"));
        tx.emit(OpName::Comment, Some(uid), data, None)
    })
    .expect("a comment");
    assert_eq!(reads(&ws), 1);
    assert_eq!(
        publish_soon(&ws, beadroll_sync::NetworkMode::Online, None),
        None
    );
    assert_eq!(reads(&ws), 2);
    let shown = a.show(&key);
    assert_eq!(shown["comments"][0]["text"].as_str(), Some("noted"));
}

#[test]
fn a_claim_reads_the_state_once_a_round() {
    let sandbox = sandbox();
    let LocalIssue { a, key, ws, actor } = local_issue(&sandbox, &[COUNTED]);
    claim_command(&ws, &actor, &key).expect("a claim");
    assert_eq!(reads(&ws), 1);
    assert!(a.show(&key).get("claim").is_some());
}

fn window() -> MergeWindow {
    MergeWindow::new(sandbox(), Machine::new, ["x"; 3])
}

fn claim_while(s: &MergeWindow, write: impl FnOnce() + Send) {
    let gate = Gate::new(&s.sandbox, "window");
    let spec = format!(
        "projection.read@nth(1000000)=sleep(0);ownership.before-transaction={}",
        gate.action()
    );
    let ws = workspace(&s.a, s.sandbox.origin(), &[("BEAD_FAILPOINTS", &spec)]);
    let actor = actor(&s.a);
    let (claimed, met) = alongside(
        || claim_command(&ws, &actor, &s.keys[0]),
        |done| gate.meet(done, write),
    );
    claimed.expect("a claim");
    assert!(met.is_some(), "the claim never reached the window");
    assert_eq!(reads(&ws), 2, "the merge's read, and the store read again");
    assert_eq!(
        replica_id(&ws.settings).unwrap().unwrap().as_str(),
        s.a.replica_id()
    );
}

fn check_change(arrival: Arrival) {
    let s = window();
    let (written, write) = s.prepare(arrival);
    claim_while(&s, write);
    s.assert_cause(&written);
    assert!(s.a.show(&s.keys[0]).get("claim").is_some());
}

#[test]
fn a_segment_written_after_the_merge_is_read_by_the_claims_transaction() {
    check_change(Arrival::NewSegment);
}

#[test]
fn an_event_appended_to_a_segment_after_the_merge_is_read_by_the_claims_transaction() {
    check_change(Arrival::AppendedEvent);
}

#[test]
fn an_attempt_file_written_after_the_merge_is_read_by_the_claims_transaction() {
    check_change(Arrival::FirstAttempt);
}

#[test]
fn an_attempt_file_added_to_a_claims_directory_after_the_merge_is_read_by_the_claims_transaction() {
    check_change(Arrival::AdditionalAttempt);
}

#[test]
fn an_attempt_file_replaced_after_the_merge_is_read_by_the_claims_transaction() {
    let s = window();
    claim_while(&s, s.replace_attempt());
}

#[test]
fn a_claim_whose_merge_wrote_files_still_reads_the_state_once() {
    let writes: [&[&str]; 2] = [&["comments", "add", "KEY", "meanwhile"], &["claim", "KEY"]];
    for write in writes {
        let s = window();
        let args = write.iter().map(|arg| arg.replace("KEY", &s.keys[1]));
        s.b.bead(args.collect::<Vec<String>>());
        let ws = workspace(&s.a, s.sandbox.origin(), &[COUNTED]);
        claim_command(&ws, &actor(&s.a), &s.keys[0]).expect("a claim");
        assert_eq!(reads(&ws), 1, "after {write:?}");
        let causes = s.causes();
        assert_eq!(causes.len(), 1, "{causes:?}");
        assert!(s.a.show(&s.keys[0]).get("claim").is_some());
    }
}

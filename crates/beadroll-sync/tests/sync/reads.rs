use std::path::{Path, PathBuf};

use beadroll_core::json::{Object, Value};
use beadroll_core::op::OpName;
use beadroll_store::{Endpoint, Workspace, glob_ending, json_text, read_attempt, replica_id};
use beadroll_sync::{publish_soon, synchronise, writing};
use beadroll_test_support::{Machine, Sandbox, json, json_line};

use crate::support::{Gate, actor, alongside, claim_command, sandbox, text, workspace};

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
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["create", "x"]);
    a.bead(["create", "y", "--offline"]);
    let ws = workspace(&a, sandbox.origin(), &[COUNTED]);
    let synced = synchronise(&ws, &Endpoint::at(sandbox.origin())).expect("a sync");
    assert_eq!(reads(&ws), 1);
    assert_eq!((synced.pulled, synced.pushed, synced.issues), (0, 1, 2));
    assert!(synced.renamed.is_empty(), "{:?}", synced.renamed);
    assert_eq!(keys_kept(&ws), 0);
    let again = synchronise(&ws, &Endpoint::at(sandbox.origin())).expect("a sync");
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
    let synced = synchronise(&ws, &Endpoint::at(sandbox.origin())).expect("a sync");
    assert_eq!(reads(&ws), 2);
    assert_eq!((synced.pulled, synced.issues), (1, 2));
    assert_eq!(synced.renamed.len(), 1, "{:?}", synced.renamed);
    let renamed = &synced.renamed[0];
    assert_eq!(renamed.get("from").and_then(Value::as_str), Some("ex-a"));
    assert_eq!(keys_kept(&ws), 1);
    let again = synchronise(&ws, &Endpoint::at(sandbox.origin())).expect("a sync");
    assert!(again.renamed.is_empty(), "{:?}", again.renamed);
    assert_eq!(reads(&ws), 3);
    assert_eq!(keys_kept(&ws), 1);
}

#[test]
fn a_published_write_reads_the_state_for_its_transaction_and_its_merge() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let key = text(&a.bead(["create", "x"]).expect("an issue")["id"]);
    let ws = workspace(&a, sandbox.origin(), &[COUNTED]);
    let actor = actor(&a);
    writing(&ws, &actor, |tx| {
        let uid = tx.state()?.resolve(&key).expect("the issue").uid();
        let mut data = Object::new();
        data.insert("text".into(), Value::from("noted"));
        tx.emit(OpName::Comment, Some(&uid.to_string()), data, None)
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
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let key = text(&a.bead(["create", "x"]).expect("an issue")["id"]);
    let ws = workspace(&a, sandbox.origin(), &[COUNTED]);
    claim_command(&ws, &actor(&a), &key).expect("a claim");
    assert_eq!(reads(&ws), 1);
    assert!(a.show(&key).get("claim").is_some());
}

struct Window {
    sandbox: Sandbox,
    a: Machine,
    b: Machine,
    keys: [String; 3],
}

impl Window {
    fn new() -> Window {
        let sandbox = sandbox();
        let (a, b) = (Machine::new(&sandbox, "a"), Machine::new(&sandbox, "b"));
        a.bead(["init", "--prefix", "ex"]);
        let key = || text(&a.bead(["create", "x"]).expect("an issue")["id"]);
        let keys = [key(), key(), key()];
        b.bead(["sync"]);
        Window {
            sandbox,
            a,
            b,
            keys,
        }
    }

    fn theirs(&self) -> String {
        let folders = |machine: &Machine| -> Vec<String> {
            let events = machine.store().join("events");
            let names = std::fs::read_dir(events).expect("a store's events");
            names
                .map(|entry| entry.expect("an entry").file_name())
                .map(|name| name.to_string_lossy().into_owned())
                .collect()
        };
        let known = folders(&self.a);
        let own: Vec<String> = (folders(&self.b).into_iter())
            .filter(|folder| !known.contains(folder))
            .collect();
        assert_eq!(own.len(), 1, "the folders b wrote alone: {own:?}");
        own.into_iter().next().unwrap_or_default()
    }

    fn copy_over(&self, path: &str) -> impl FnOnce() + Send + use<> {
        let from = self.b.store().join("events").join(path);
        let to = self.a.store().join("events").join(path);
        move || {
            let folder = to.parent().expect("a folder");
            std::fs::create_dir_all(folder).expect("a folder");
            std::fs::copy(from, &to).expect("a copy");
            aged(folder);
        }
    }

    fn append_rest(&self, path: &str) -> impl FnOnce() + Send + use<> {
        let from = self.b.store().join("events").join(path);
        let to = self.a.store().join("events").join(path);
        move || {
            let (theirs, ours) = (std::fs::read(from).unwrap(), std::fs::read(&to).unwrap());
            let rest = theirs.strip_prefix(ours.as_slice()).expect("a longer copy");
            let mut segment = std::fs::OpenOptions::new().append(true).open(to).unwrap();
            std::io::Write::write_all(&mut segment, rest).expect("an append");
        }
    }

    fn rename_over(&self, path: &str) -> impl FnOnce() + Send + use<> {
        let target = self.a.store().join("events").join(path);
        move || {
            let new = target.with_extension("json.window");
            std::fs::copy(&target, &new).expect("a copy");
            std::fs::rename(&new, &target).expect("a rename");
            aged(target.parent().expect("a folder"));
        }
    }

    fn lacking(&self, folder: &str) -> String {
        let names = |machine: &Machine| -> Vec<String> {
            let claims = machine.store().join("events").join(folder).join("claims");
            let files = glob_ending(&claims, ".json");
            let name = |file: &PathBuf| file.file_name().map(|n| n.to_string_lossy().into_owned());
            files.iter().filter_map(name).collect()
        };
        let known = names(&self.a);
        let own: Vec<String> = (names(&self.b).into_iter())
            .filter(|name| !known.contains(name))
            .collect();
        assert_eq!(own.len(), 1, "the attempt files b wrote alone: {own:?}");
        own.into_iter().next().unwrap_or_default()
    }

    fn claim_while(&self, write: impl FnOnce() + Send) -> (Workspace, u64) {
        let gate = Gate::new(&self.sandbox, "window");
        let spec = format!(
            "projection.read@nth(1000000)=sleep(0);ownership.before-transaction={}",
            gate.action()
        );
        let ws = workspace(
            &self.a,
            self.sandbox.origin(),
            &[("BEAD_FAILPOINTS", &spec)],
        );
        let actor = actor(&self.a);
        let (claimed, met) = alongside(
            || claim_command(&ws, &actor, &self.keys[0]),
            |done| gate.meet(done, write),
        );
        claimed.expect("a claim");
        assert!(met.is_some(), "the claim never reached the window");
        let reads = reads(&ws);
        (ws, reads)
    }

    fn causes(&self, ws: &Workspace) -> Vec<String> {
        let replica = replica_id(&ws.settings).expect("an identity");
        let claims = ws
            .events_dir
            .join(replica.expect("a replica"))
            .join("claims");
        let files = glob_ending(&claims, ".json");
        assert_eq!(files.len(), 1, "the claims accepted: {files:?}");
        let events = read_attempt(&files[0], None);
        assert_eq!(events.len(), 1, "{events:?}");
        let deps = events[0]["deps"].as_array().expect("causes");
        deps.iter().map(text).collect()
    }
}

fn aged(dir: &Path) {
    let earlier = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
    let opened = std::fs::File::open(dir).expect("a directory");
    let times = std::fs::FileTimes::new().set_modified(earlier);
    opened.set_times(times).expect("a time");
}

fn last_id(file: &Path) -> String {
    let data = std::fs::read(file).expect("a journal file");
    let last = data.split(|b| *b == b'\n').rfind(|line| !line.is_empty());
    let event = json_text(last.expect("an event")).expect("an event");
    text(&event["id"])
}

#[test]
fn a_segment_written_after_the_merge_is_read_by_the_claims_transaction() {
    let s = Window::new();
    s.b.bead([
        "comments",
        "add",
        &s.keys[1],
        "written meanwhile",
        "--offline",
    ]);
    let segment = format!("{}/000001.jsonl", s.theirs());
    let written = last_id(&s.b.store().join("events").join(&segment));
    let (ws, reads) = s.claim_while(s.copy_over(&segment));
    assert_eq!(reads, 2, "the merge's read, and the store read again");
    let causes = s.causes(&ws);
    assert!(causes.contains(&written), "{written} among {causes:?}");
    assert!(s.a.show(&s.keys[0]).get("claim").is_some());
}

#[test]
fn an_event_appended_to_a_segment_after_the_merge_is_read_by_the_claims_transaction() {
    let s = Window::new();
    s.b.bead(["comments", "add", &s.keys[1], "published"]);
    let theirs = s.theirs();
    s.a.bead(["sync"]);
    s.b.bead(["comments", "add", &s.keys[1], "kept back", "--offline"]);
    let segment = format!("{theirs}/000001.jsonl");
    let written = last_id(&s.b.store().join("events").join(&segment));
    let (ws, reads) = s.claim_while(s.append_rest(&segment));
    assert_eq!(reads, 2, "the merge's read, and the store read again");
    let causes = s.causes(&ws);
    assert!(causes.contains(&written), "{written} among {causes:?}");
}

#[test]
fn an_attempt_file_written_after_the_merge_is_read_by_the_claims_transaction() {
    let s = Window::new();
    s.b.bead(["claim", &s.keys[1], "--offline"]);
    let theirs = s.theirs();
    let attempts = s.b.store().join("events").join(&theirs).join("claims");
    let files = glob_ending(&attempts, ".json");
    assert_eq!(files.len(), 1, "{files:?}");
    let name = files[0].file_name().expect("a name").to_string_lossy();
    let written = last_id(&files[0]);
    let (ws, reads) = s.claim_while(s.copy_over(&format!("{theirs}/claims/{name}")));
    assert_eq!(reads, 2, "the merge's read, and the store read again");
    let causes = s.causes(&ws);
    assert!(causes.contains(&written), "{written} among {causes:?}");
}

#[test]
fn an_attempt_file_added_to_a_claims_directory_after_the_merge_is_read_by_the_claims_transaction() {
    let s = Window::new();
    s.b.bead(["claim", &s.keys[1]]);
    let theirs = s.theirs();
    s.a.bead(["sync"]);
    s.b.bead(["claim", &s.keys[2], "--offline"]);
    let name = s.lacking(&theirs);
    let written = last_id(
        &s.b.store()
            .join("events")
            .join(&theirs)
            .join("claims")
            .join(&name),
    );
    let (ws, reads) = s.claim_while(s.copy_over(&format!("{theirs}/claims/{name}")));
    assert_eq!(reads, 2, "the merge's read, and the store read again");
    let causes = s.causes(&ws);
    assert!(causes.contains(&written), "{written} among {causes:?}");
}

#[test]
fn an_attempt_file_replaced_after_the_merge_is_read_by_the_claims_transaction() {
    let s = Window::new();
    s.b.bead(["claim", &s.keys[1]]);
    let theirs = s.theirs();
    s.a.bead(["sync"]);
    let claims = s.a.store().join("events").join(&theirs).join("claims");
    let files = glob_ending(&claims, ".json");
    assert_eq!(files.len(), 1, "{files:?}");
    let name = files[0].file_name().expect("a name").to_string_lossy();
    let (_, reads) = s.claim_while(s.rename_over(&format!("{theirs}/claims/{name}")));
    assert_eq!(reads, 2, "the merge's read, and the store read again");
}

#[test]
fn a_claim_whose_merge_wrote_files_still_reads_the_state_once() {
    let writes: [&[&str]; 2] = [&["comments", "add", "KEY", "meanwhile"], &["claim", "KEY"]];
    for write in writes {
        let s = Window::new();
        let args = write.iter().map(|arg| arg.replace("KEY", &s.keys[1]));
        s.b.bead(args.collect::<Vec<String>>());
        let ws = workspace(&s.a, s.sandbox.origin(), &[COUNTED]);
        claim_command(&ws, &actor(&s.a), &s.keys[0]).expect("a claim");
        assert_eq!(reads(&ws), 1, "after {write:?}");
        let causes = s.causes(&ws);
        assert_eq!(causes.len(), 1, "{causes:?}");
        assert!(s.a.show(&s.keys[0]).get("claim").is_some());
    }
}

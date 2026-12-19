pub(crate) mod races;

use std::collections::BTreeSet;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use beadroll_core::json::Object;
use beadroll_store::{Clock, Settings, uuid7};
use beadroll_test_support::events::Event;
use beadroll_test_support::{
    GIT_IDENTITY, Json, Machine, Run, Sandbox, code, compact_json, git, git_command, json,
    json_line, parse_json, path_text, run_within,
};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};

pub(super) fn make_pty_pair() -> (OwnedFd, PathBuf) {
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).expect("openpt");
    grantpt(&master).expect("grantpt");
    unlockpt(&master).expect("unlockpt");
    let name = ptsname(&master, Vec::new()).expect("ptsname");
    let path = PathBuf::from(name.to_str().expect("utf-8 pts path"));
    (master, path)
}

pub(crate) const HELP_COMMANDS: [&str; 44] = [
    "init",
    "import",
    "export",
    "create",
    "update",
    "set-state",
    "claim",
    "release",
    "takeover",
    "reclaim",
    "claims",
    "close",
    "duplicate",
    "supersede",
    "reopen",
    "delete",
    "show",
    "context",
    "list",
    "count",
    "stale",
    "landed",
    "ready",
    "blocked",
    "tree",
    "stats",
    "search",
    "dep",
    "comments",
    "conflicts",
    "resolve",
    "lint",
    "sync",
    "diff",
    "log",
    "info",
    "snapshot",
    "machines",
    "recap",
    "board",
    "help",
    "prime",
    "onboard",
    "schema",
];

pub(crate) fn local_tracker(name: &str) -> (Sandbox, Machine) {
    let (sandbox, machine) = crate::fresh_machine(name);
    machine.git(&["remote", "remove", "origin"]);
    (sandbox, machine.initialized("ex"))
}

pub(crate) fn machine(sandbox: &Sandbox, name: &str) -> Machine {
    Machine::new(sandbox, name).initialized("ex")
}

pub(crate) fn rust_machine(sandbox: &Sandbox, name: &str) -> Machine {
    crate::this_build(sandbox, name).initialized("ex")
}

pub(crate) fn claim_then_comment_on_main(machine: &Machine, key: &str, branch: &str) {
    machine.git(&["checkout", "-b", branch]);
    machine.expect_json(["claim", key, "--actor", "alice"]);
    machine.git(&["checkout", "main"]);
    machine.expect_json(["comments", "add", key, "review note", "--actor", "bob"]);
}

pub(crate) fn event_count(machine: &Machine) -> i64 {
    machine.info()["events"].as_i64().expect("an event count")
}

pub(crate) fn progress_of(node: &Json) -> Option<(i64, i64)> {
    Some((
        node.get("children_done")?.as_i64()?,
        node.get("children_total")?.as_i64()?,
    ))
}

pub(crate) fn workspace_dir(machine: &Machine) -> PathBuf {
    let info = machine.info();
    PathBuf::from(info["path"].as_str().expect("workspace path"))
}

pub(crate) fn attempt_path(machine: &Machine, event_id: &str) -> PathBuf {
    machine
        .store()
        .join("events")
        .join(machine.id())
        .join("claims")
        .join(format!("{event_id}.json"))
}

/// Stops a claim before publication and returns the receipt paired with the substituted attempt.
pub(crate) fn plant_accepted_attempt(
    machine: &Machine,
    claim: &[&str],
    event: impl FnOnce(&str) -> Json,
) -> PathBuf {
    crate::fixtures::crash_before_push(machine.cmd(claim));

    let [receipt]: [PathBuf; 1] = crate::fixtures::pending_receipts(machine)
        .try_into()
        .expect("one pending receipt");
    let id = receipt.file_stem().unwrap().to_str().unwrap();
    std::fs::remove_file(receipt.with_extension("json")).expect("remove pending attempt");
    let attempt = attempt_path(machine, id);
    std::fs::create_dir_all(attempt.parent().unwrap()).expect("claims directory");
    let body = beadroll_store::encode_events([event(id)]).expect("attempt line");
    std::fs::write(attempt, body).expect("write accepted attempt");
    receipt
}

pub(crate) fn first_segment(machine: &Machine) -> PathBuf {
    beadroll_test_support::segments(&machine.store())
        .into_iter()
        .next()
        .expect("a segment in the store")
}

pub(crate) fn write_segment(store: &Path, replica: &str, events: &[Json]) {
    let dir = store.join("events").join(replica);
    std::fs::create_dir_all(&dir).expect("create replica dir");
    let body = beadroll_store::encode_events(events).expect("journal lines");
    std::fs::write(dir.join("000001.jsonl"), body).expect("write segment");
}

pub(crate) fn newer_event(machine: &Machine, op: &str, issue: Option<&str>, data: Json) -> Json {
    let info = machine.info();
    let id = uuid7(&Clock::system()).to_string();
    Event::new(&id, op)
        .replica("feedface")
        .with("deps", info["frontier"].clone())
        .actor(json!({"agent": "newer"}))
        .issue(issue.unwrap_or(&id))
        .data(data)
        .json()
}

pub(crate) fn mirror(sandbox: &Sandbox, path: &Path) {
    git(
        [
            "clone",
            "-q",
            "--mirror",
            path_text(sandbox.origin()),
            path_text(path),
        ],
        None,
    );
}

pub(crate) fn clone_mirror(sandbox: &Sandbox, name: &str) -> PathBuf {
    let moved = sandbox.root().join(name);
    mirror(sandbox, &moved);
    moved
}

pub(crate) fn empty_commit(cwd: &Path, message: &str) {
    commit_at(cwd, message, None);
}

pub(crate) fn commit_at(cwd: &Path, message: &str, date: Option<&str>) {
    let mut command = git_command();
    command
        .args(GIT_IDENTITY)
        .args(["commit", "-q", "--allow-empty", "-m", message])
        .current_dir(cwd);
    if let Some(date) = date {
        command
            .env("GIT_COMMITTER_DATE", date)
            .env("GIT_AUTHOR_DATE", date);
    }
    run_within(command, Duration::from_secs(30)).assert_ok();
}

pub(crate) fn add_coord(sandbox: &Sandbox, machine: &Machine) {
    let coord = sandbox.bare("coord.git");
    machine.git(&["remote", "add", "coord", path_text(&coord)]);
}

pub(crate) fn published_mirror(sandbox: &Sandbox, name: &str, title: &str) -> (PathBuf, String) {
    let (_writer, issue) =
        crate::fixtures::published_issue(sandbox, Machine::new, "a", "ex", title);
    (clone_mirror(sandbox, name), issue)
}

pub(crate) fn moved_reader(
    sandbox: &Sandbox,
    name: &str,
    reader: impl FnOnce() -> Machine,
) -> (Machine, String) {
    let (moved, issue) = published_mirror(sandbox, name, "Published before move");
    let machine = reader();
    machine.set_origin(&moved);
    (machine, issue)
}

pub(crate) fn fallback_after_move(machine: &Machine, command: &str) -> Json {
    let body = machine
        .cmd([command, "--sync"])
        .failpoints("fetch.result@nth(2)=error(REMOTE_UNREACHABLE);backoff@always=skip")
        .expect_json();
    assert!(
        body["sync_note"]
            .as_str()
            .is_some_and(|note| note.contains("REMOTE_UNREACHABLE")),
        "{command} did not report the failed retry in {body:?}"
    );
    body
}

pub(crate) const UNREACHABLE_FETCH: &str =
    "fetch.result@always=error(REMOTE_UNREACHABLE);backoff@always=skip";

pub(crate) fn assert_sync_errors(command: &str) {
    let (_sandbox, a) = crate::this_build_tracker("a");
    a.create("Local issue");
    let run = |failpoints: &str| a.cmd([command, "--sync"]).failpoints(failpoints).run_json();

    let unreachable = run(UNREACHABLE_FETCH);
    let body = unreachable.assert_json();
    let note = body["sync_note"].as_str().unwrap();
    assert!(
        note.contains("REMOTE_UNREACHABLE") && note.contains("fetch.result"),
        "{command} fallback lost sync details in {note}"
    );

    let fatal = run("fetch.result@always=error(FORMAT_UNSUPPORTED)");
    fatal.assert_exit(1).assert_error_code("FORMAT_UNSUPPORTED");
}

#[track_caller]
pub(super) fn unpublished_error(answer: &Json) -> &str {
    assert_eq!(answer["unpublished"], Json::Null, "{answer:?}");
    answer["unpublished_error"]
        .as_str()
        .unwrap_or_else(|| panic!("no unpublished_error in {answer:?}"))
}

#[track_caller]
pub(super) fn non_retryable_error(run: &Run, code: &str) -> Json {
    let document = crate::fixtures::error_document(run, code);
    let error = &document["error"];
    assert_eq!(error["retryable"], Json::Bool(false), "{error:?}");
    error.clone()
}

#[track_caller]
pub(super) fn missing_key_with_details(machine: &Machine, query: &str) -> Json {
    let error = non_retryable_error(&machine.run_json(["show", query]), "ISSUE_NOT_FOUND");
    assert_eq!(
        error["details"]["requested"].as_str(),
        Some(query),
        "{error:?}"
    );
    error
}

#[track_caller]
pub(crate) fn validation_errors(machine: &Machine, args: &[&str]) -> (Run, Run) {
    let human = machine.run(args);
    let json = machine.run_json(args);
    for run in [&human, &json] {
        assert_eq!(run.returncode(), 1, "{args:?}: {run:?}");
        assert!(run.stdout.is_empty(), "{args:?}: {run:?}");
    }
    assert_eq!(code(&json), "VALIDATION", "{args:?}");
    (human, json)
}

pub(crate) fn ok(machine: &Machine, args: &[&str]) -> String {
    let run = machine.run(args);
    run.assert_ok();
    run.stdout
}

pub(crate) fn ops(machine: &Machine, key: &str) -> Vec<String> {
    let log = machine.expect_json(["log", key, "--limit", "0"]);
    let events = log.as_array().expect("bead log prints a list");
    events
        .iter()
        .map(|event| event["op"].as_str().expect("an op").to_owned())
        .collect()
}

pub(crate) fn count(ops: &[String], op: &str) -> usize {
    ops.iter().filter(|each| *each == op).count()
}

pub(crate) fn lines(machine: &Machine, args: &[&str]) -> Vec<String> {
    ok(machine, args).lines().map(str::to_owned).collect()
}

pub(crate) fn set(ids: &[&str]) -> BTreeSet<String> {
    ids.iter().map(|id| (*id).to_owned()).collect()
}

pub(crate) const CREATED: &str = "2026-01-01T00:00:00Z";

pub(crate) fn import_for_rename(sandbox: &Sandbox, machine: &Machine) -> PathBuf {
    let path = sandbox.records("ext.jsonl", &[record("ex-a", "A", json!({}))]);
    machine.bead(["import", path_text(&path)]);
    path
}

fn record_fields() -> Json {
    json!({
        "status": "open",
        "priority": 2,
        "issue_type": "task",
        "created_at": CREATED,
        "updated_at": CREATED,
        "created_by": "seed",
    })
}

fn record_members(head: Json, tail: Json) -> Object {
    let mut members = Object::new();
    for part in [head, record_fields(), tail] {
        let Json::Object(part) = part else {
            panic!("expected record members, got {part:?}");
        };
        members.extend(*part);
    }
    members
}

pub(crate) fn record(key: &str, title: &str, more: Json) -> Json {
    Json::from(named_record(key, title, more))
}

pub(crate) fn linked_record(key: &str, more: Json, parents: &[&str], blocked_by: &[&str]) -> Json {
    let mut fields = named_record(key, key, more);
    add_links(&mut fields, key, parents, blocked_by);
    Json::from(fields)
}

pub(crate) fn add_links<T: AsRef<str>>(
    fields: &mut Object,
    key: &str,
    parents: &[T],
    blocked_by: &[T],
) {
    let links = [("parent-child", parents), ("blocks", blocked_by)];
    let deps: Vec<Json> = links
        .into_iter()
        .flat_map(|(kind, targets)| {
            targets.iter().map(move |to| {
                json!({"issue_id": key, "depends_on_id": (to.as_ref()), "type": kind,
                       "created_at": CREATED, "created_by": "seed"})
            })
        })
        .collect();
    if !deps.is_empty() {
        fields.insert("dependencies".into(), Json::Array(deps));
    }
}

pub(crate) fn named_record(key: &str, title: &str, more: Json) -> Object {
    record_members(json!({"id": key, "title": title}), more)
}

#[track_caller]
pub(crate) fn redacted_json(run: &Run, secrets: &[&str]) -> Json {
    let document = run.assert_json();
    for &secret in secrets {
        assert!(
            !run.stdout.contains(secret),
            "output leaked {secret:?}: {}",
            run.stdout
        );
    }
    document
}

pub(crate) fn strict_json(text: &str) -> Json {
    parse_json(text).unwrap_or_else(|error| panic!("not strict JSON ({error}): {text:?}"))
}

pub(crate) fn record_text(head: Json, tail: Json) -> String {
    let members = record_members(head, tail);
    json_line(&Json::from(members))
}

pub(crate) const STAND_IN: char = '\u{E000}';

pub(crate) fn published_issue(sandbox: &Sandbox) -> (Machine, String) {
    crate::fixtures::published_issue(sandbox, Machine::new, "root2-a", "re", "root re-audit")
}

pub(crate) fn set_stamps(machine: &Machine, key: &str) -> Vec<i64> {
    let log = machine.expect_json(["log", key, "--limit", "0"]);
    let rows = log.as_array().expect("bead log prints a list");
    let sets = rows.iter().filter(|row| row["op"].as_str() == Some("set"));
    sets.map(|row| {
        let id = row["event"].as_str().expect("an event id").replace('-', "");
        i64::from_str_radix(&id[..12], 16).expect("a UUIDv7")
    })
    .collect()
}

pub(crate) fn machine_settings(machine: &Machine) -> Arc<Settings> {
    beadroll_test_support::store::settings(machine, &[])
}

pub(crate) fn alone(machine: &Machine, keys: &[&str]) -> String {
    let shown: Vec<Json> = keys.iter().map(|key| machine.show(key)).collect();
    compact_json(&Json::Array(shown))
}

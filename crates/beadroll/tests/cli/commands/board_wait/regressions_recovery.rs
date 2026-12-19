mod kinds;
mod reuse;
mod stale;

use std::path::{Path, PathBuf};
use std::time::Duration;

use beadroll_core::board::{BoardCaller, BoardEvent, BoardOp, ClearAwaiting, ThreadAwaitDelta};
use beadroll_core::id::{EventId, ReplicaId};
use beadroll_store::{Clock, cursor_file_name, layout, uuid7};
use beadroll_test_support::{
    Gate, Invocation, Json, Machine, Sandbox, code, exited_within, parse_json, path_text,
    wait_until,
};

use super::regressions_monotonic::{alice_actor, append_raw_events};
use super::{BoardEnv, init_board, read_one_line_unbuffered, spawn_raw_stream};

fn board_replica(home: &Path, dir: &str) -> ReplicaId {
    let binding: Json = parse_json(
        &std::fs::read_to_string(home.join(".boards").join(dir).join("binding.json")).unwrap(),
    )
    .unwrap();
    ReplicaId::parse(binding["replica"].as_str().unwrap()).unwrap()
}

pub(super) fn append_compound_ask_and_blocker(
    home: &Path,
    dir: &str,
    thread_uid: EventId,
    dep: EventId,
) -> EventId {
    let replica = board_replica(home, dir);
    let id = uuid7(&Clock::system());
    append_raw_events(
        home,
        dir,
        replica,
        &[BoardEvent {
            id,
            replica,
            deps: vec![dep],
            actor: alice_actor(),
            op: BoardOp::ThreadAwait {
                thread_uid,
                delta: ThreadAwaitDelta {
                    await_replace: None,
                    await_add: vec!["georg".to_owned()],
                    await_clear: ClearAwaiting::Keep,
                    kind: Some("blocker".to_owned()),
                },
            },
        }],
    );
    id
}

fn inbox_args<'a>(cursor_path: &'a Path, timeout: &'a str) -> impl Iterator<Item = &'a str> {
    [
        "board",
        "wait",
        "--inbox",
        "--board",
        "alpha",
        "--local",
        "--cursor-file",
        path_text(cursor_path),
        "--interval",
        "50ms",
        "--timeout",
        timeout,
        "--as",
        "georg",
    ]
    .into_iter()
}

pub(super) fn wait_inbox_cursor(
    env: &BoardEnv<'_>,
    cursor: &Path,
    timeout: &str,
) -> beadroll_test_support::Run {
    env.cmd(inbox_args(cursor, timeout)).run_json()
}

fn new_thread_after_inbox<'s>(sandbox: &'s Sandbox, root: &Path) -> (BoardEnv<'s>, PathBuf, Json) {
    let env = init_board(sandbox, root, "alpha", "alp");
    let cursor = root.join("watch.json");
    env.post_msg("alpha", "eng", "earlier", "alice");
    assert_eq!(
        wait_inbox_cursor(&env, &cursor, "3s").assert_json()["count"].as_i64(),
        Some(1)
    );

    let opened = env.post_msg("alpha", "eng", "request", "georg");
    (env, cursor, opened)
}

fn hidden_compound_ask<'s>(sandbox: &'s Sandbox, root: &Path) -> (BoardEnv<'s>, PathBuf, Json) {
    let (env, cursor, opened) = new_thread_after_inbox(sandbox, root);
    let tid = opened["id"].as_str().unwrap();
    let uid = EventId::parse(opened["uid"].as_str().unwrap()).unwrap();
    let dir = env.board_dir("alpha");
    append_compound_ask_and_blocker(&env.home, &dir, uid, uid);
    let reply = env.run_cmd(&[
        "board",
        "reply",
        tid,
        "done",
        "--clear-awaiting",
        "--as",
        "bob",
        "--offline",
    ]);
    (env, cursor, reply)
}

fn retract_clearing_reply(env: &BoardEnv<'_>, reply: &Json) {
    let mid = reply["id"].as_str().unwrap();
    env.run_cmd(&["board", "retract", mid, "--as", "bob", "--offline"]);
}

fn inbox_stream<'a>(
    machine: &'a Machine,
    env: &BoardEnv<'_>,
    cursor_path: &Path,
    timeout: &str,
) -> Invocation<'a> {
    machine
        .cmd(inbox_args(cursor_path, timeout).chain(["--stream"]))
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
}

fn interrupt_after_escalation(machine: &Machine, env: &BoardEnv<'_>, cursor: &Path) -> Json {
    let gate = Gate::from_path(cursor.with_extension("gate"));
    let cmd = inbox_stream(machine, env, cursor, "15s")
        .failpoints(&gate.at("wait.cursor.before-persist"))
        .command();
    let (mut child, mut stdout, err_rx) = spawn_raw_stream(cmd);

    wait_until("escalation flushed", Duration::from_secs(5), || {
        gate.ready().exists()
    });
    let line = read_one_line_unbuffered(&mut stdout);
    drop(stdout);
    gate.open();
    let status = exited_within(child.as_mut(), Duration::from_secs(10)).expect("exit on EPIPE");
    let _ = err_rx.recv_timeout(Duration::from_secs(5));
    assert_eq!(status.code(), Some(0));
    let event = parse_json(&line).unwrap();
    assert_eq!(event["type"].as_str(), Some("escalate"), "{event:?}");
    event
}

#[test]
fn private_wait_acknowledges_only_the_visible_part_of_a_compound_ask() {
    let sandbox = crate::sandbox();
    let (env, cursor, reply) =
        hidden_compound_ask(&sandbox, &sandbox.root().join("compound-before-wait"));
    let wait = |timeout| wait_inbox_cursor(&env, &cursor, timeout);
    let first = wait("3s").assert_json();
    let events = first["events"].as_array().unwrap();
    let kinds: Vec<_> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["escalate", "message"]);
    let op_id = events[0]["uid"].as_str().unwrap();
    assert_eq!(code(&wait("300ms")), "TIMEOUT");

    retract_clearing_reply(&env, &reply);
    let resumed = wait("3s").assert_json();
    assert_eq!(resumed["count"].as_i64(), Some(1), "{resumed:?}");
    assert_eq!(resumed["events"][0]["type"].as_str(), Some("await"));
    assert_eq!(resumed["events"][0]["uid"].as_str(), Some(op_id));
    assert_eq!(code(&wait("300ms")), "TIMEOUT");
}

fn replace_escalation(env: &BoardEnv<'_>) {
    let dir = env.board_dir("alpha");
    let store = env.home.join(".boards").join(&dir);
    let segment = store
        .join("events")
        .join(board_replica(&env.home, &dir).as_str())
        .join("000001.jsonl");
    let journal = std::fs::read_to_string(&segment).unwrap();
    let replaced = journal.replace(r#""blocker""#, r#""question""#);
    assert_ne!(journal, replaced);
    std::fs::write(&segment, replaced).unwrap();
    let _ = std::fs::remove_file(store.join(layout::BOARD_PROJECTION));
}

#[test]
fn private_wait_redelivers_a_replaced_escalation_with_the_same_id() {
    let sandbox = crate::sandbox();
    let (env, cursor, reply) =
        hidden_compound_ask(&sandbox, &sandbox.root().join("replaced-escalation"));
    let wait = |timeout| wait_inbox_cursor(&env, &cursor, timeout);
    let first = wait("3s").assert_json();
    let original = &first["events"][0];
    assert_eq!(original["type"].as_str(), Some("escalate"));
    assert_eq!(original["kind"].as_str(), Some("blocker"));

    replace_escalation(&env);
    let resumed = wait("3s").assert_json();
    let changed = &resumed["events"][0];
    assert_eq!(changed["type"].as_str(), Some("escalate"), "{resumed:?}");
    assert_eq!(changed["kind"].as_str(), Some("question"));
    assert_eq!(changed["uid"], original["uid"]);
    assert_eq!(code(&wait("300ms")), "TIMEOUT");
    retract_clearing_reply(&env, &reply);
    let restored = wait("3s").assert_json();
    assert_eq!(restored["count"].as_i64(), Some(1));
    assert_eq!(restored["events"][0]["type"].as_str(), Some("await"));
    assert_eq!(restored["events"][0]["uid"], original["uid"]);
}

#[test]
fn legacy_escalation_markers_still_resume_with_only_the_unflushed_ask() {
    let (sandbox, machine) = crate::fresh_this_build_machine("watcher");
    let (env, cursor, reply) =
        hidden_compound_ask(&sandbox, &sandbox.root().join("legacy-escalation"));
    let escalation = interrupt_after_escalation(&machine, &env, &cursor);
    let saved = std::fs::read_to_string(&cursor).unwrap();
    let legacy = saved.replace(r#""delivered_escalate_digests""#, r#""unused""#);
    assert_ne!(saved, legacy);
    std::fs::write(&cursor, legacy).unwrap();

    retract_clearing_reply(&env, &reply);
    let resumed = wait_inbox_cursor(&env, &cursor, "3s").assert_json();
    assert_eq!(resumed["count"].as_i64(), Some(1), "{resumed:?}");
    assert_eq!(resumed["events"][0]["type"].as_str(), Some("await"));
    assert_eq!(resumed["events"][0]["uid"], escalation["uid"]);
}

#[test]
fn interrupted_escalation_does_not_make_an_unflushed_reply_visible() {
    let (sandbox, machine) = crate::fresh_this_build_machine("watcher");
    let (env, cursor, reply) =
        hidden_compound_ask(&sandbox, &sandbox.root().join("interrupted-escalation"));
    let escalation = interrupt_after_escalation(&machine, &env, &cursor);
    retract_clearing_reply(&env, &reply);
    let resumed = inbox_stream(&machine, &env, &cursor, "1s").run_json();
    assert_eq!(code(&resumed), "TIMEOUT", "{resumed:?}");
    let events: Vec<_> = resumed
        .stdout
        .lines()
        .map(|line| parse_json(line).unwrap())
        .collect();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["type"].as_str(), Some("await"));
    assert_eq!(events[0]["uid"], escalation["uid"]);
}

#[test]
fn board_wait_compound_epipe_skips_duplicate_escalate_when_await_discharged_before_resume() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-compound-discharged");
    let env = init_board(&sandbox, &root, "alpha", "alp");
    let cursor_path = root.join("compound-discharged.json");

    let opened = env.post_msg("alpha", "eng", "base", "alice");
    let tid = opened["id"].as_str().unwrap().to_owned();
    let thread_uid = EventId::parse(opened["uid"].as_str().unwrap()).unwrap();
    // Make georg a participant so standalone Escalated ops are inbox-visible.
    let rep = env.reply_msg("alpha", &tid, "watching", "georg");
    let last_uid = EventId::parse(rep["uid"].as_str().unwrap()).unwrap();
    env.run_cmd(&["board", "inbox", "--board", "alpha", "--as", "georg"]);

    let dir = env.board_dir("alpha");
    append_compound_ask_and_blocker(&env.home, &dir, thread_uid, last_uid);

    interrupt_after_escalation(&crate::this_build(&sandbox, "watcher"), &env, &cursor_path);

    // Before resuming, georg answers from another device (discharging the await tag) AND
    // supersedes kind (making it unclassified); resume MUST NOT emit a duplicate `escalate`!
    let answer = env.reply_msg("alpha", &tid, "handled", "georg");
    let answer_id = answer["id"].as_str().unwrap().to_owned();
    env.run_cmd(&[
        "board", "escalate", &tid, "--kind", "question", "--board", "alpha", "--as", "georg",
    ]);
    let resumed = wait_inbox_cursor(&env, &cursor_path, "1s");
    assert_eq!(
        code(&resumed),
        "TIMEOUT",
        "already-flushed escalate must not duplicate after await is discharged: {resumed:?}"
    );

    // Retracting georg's answer reactivates the unflushed await: resuming MUST deliver ONLY await!
    env.run_cmd(&[
        "board",
        "retract",
        &answer_id,
        "reconsider",
        "--board",
        "alpha",
        "--as",
        "georg",
    ]);
    let reactivated_run = wait_inbox_cursor(&env, &cursor_path, "5s");
    assert_eq!(reactivated_run.returncode(), 0, "{reactivated_run:?}");
    let reactivated: Json = parse_json(&reactivated_run.stdout).unwrap();
    let types: Vec<&str> = reactivated["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["type"].as_str())
        .collect();
    assert_eq!(
        types,
        vec!["await"],
        "reactivated compound op must deliver only the unflushed await: {reactivated:?}"
    );
}

#[test]
fn board_wait_per_board_handle_works_without_valid_os_login_with_and_without_cursor_file() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-per-board-no-login");
    let env = init_board(&sandbox, &root, "alpha", "alp");
    let cursor_path = root.join("per-board-cursor.json");

    env.run_cmd(&["board", "config", "--board", "alpha", "--handle", "georg-a"]);
    env.post_msg("alpha", "eng", "ping @georg-a", "alice");

    // Without `--cursor-file` and with invalid OS logins (`LOGNAME=all`, `USER=---`).
    let without = env
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--board",
            "alpha",
            "--local",
            "--timeout",
            "5s",
        ])
        .env("LOGNAME", "all")
        .env("USER", "---")
        .expect_json();
    assert_eq!(without["count"].as_i64(), Some(1), "{without:?}");

    // With `--cursor-file` and the same invalid OS logins.
    let with_cursor = env
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--board",
            "alpha",
            "--local",
            "--cursor-file",
            path_text(&cursor_path),
            "--timeout",
            "5s",
        ])
        .env("LOGNAME", "all")
        .env("USER", "---")
        .expect_json();
    assert_eq!(with_cursor["count"].as_i64(), Some(1), "{with_cursor:?}");
    assert!(cursor_path.exists());

    let wrong = env
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--board",
            "alpha",
            "--local",
            "--cursor-file",
            path_text(&cursor_path),
            "--timeout",
            "1s",
            "--as",
            "carol",
        ])
        .run_json();
    assert_eq!(code(&wrong), "VALIDATION", "{wrong:?}");
}

#[test]
fn board_wait_startup_recovery_with_max_u64_interval_never_panics() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-max-interval");
    let env = init_board(&sandbox, &root, "alpha", "alp");
    env.init_peer(&root, "beta", "bet");

    env.post_msg("alpha", "eng", "hello @georg", "alice");

    // Corrupt beta's shared cursor so skip_seed_board records backoff with max u64 interval.
    let beta_dir = env.board_dir("beta");
    let caller = BoardCaller::by_handle("georg").unwrap();
    let cursors = env
        .home
        .join(".boards")
        .join(&beta_dir)
        .join(layout::BOARD_CURSORS);
    std::fs::create_dir_all(&cursors).unwrap();
    std::fs::write(cursors.join(cursor_file_name(&caller)), b"{corrupt").unwrap();

    let batch = env
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--all-boards",
            "--local",
            "--interval",
            "18446744073709551615s",
            "--timeout",
            "5s",
            "--as",
            "georg",
        ])
        .expect_json();
    assert_eq!(batch["count"].as_i64(), Some(1), "{batch:?}");
}

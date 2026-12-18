use std::fs::OpenOptions;
use std::io::{Read as _, Write as _};
use std::path::Path;
use std::process::{ChildStdout, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use beadroll_core::board::{
    ActorMeta, BoardEvent, BoardOp, ClearAwaiting, ThreadAwaitDelta, encode_board_event,
};
use beadroll_core::id::{EventId, ReplicaId};
use beadroll_store::{Clock, layout, uuid7};
use beadroll_test_support::{Json, code, exited_within, parse_json, path_text};
use rustix::process::Signal;

use super::{StreamChild, board_dir, init_board, post_msg, reply_msg, spawn_stderr_drain};

const STREAM_TIMEOUT: Duration = Duration::from_secs(20);

fn run_cmd(work: &Path, home: &Path, args: &[&str]) -> Json {
    crate::sandbox()
        .cmd(args)
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json()
}

fn wait_inbox_cursor_timeout(work: &Path, home: &Path, cursor_path: &Path) -> String {
    let run = crate::sandbox()
        .cmd([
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
            "1s",
            "--as",
            "georg",
        ])
        .cwd(work)
        .env("BEAD_HOME", home)
        .run_json();
    code(&run)
}

fn read_one_line(stdout: &mut ChildStdout) -> String {
    let mut bytes = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let n = stdout.read(&mut byte).expect("read stdout byte");
        assert!(n > 0, "unexpected EOF before NDJSON line");
        if byte[0] == b'\n' {
            break;
        }
        bytes.push(byte[0]);
    }
    String::from_utf8(bytes).expect("UTF-8 line")
}

#[test]
fn board_wait_inbox_orders_standalone_ask_before_reply_and_delivers_multiple_asks() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-causal-asks");
    let env = init_board(&root, "alpha", "alp");
    let cursor_path = root.join("wait-cursor.json");

    let opened = post_msg(&env.work, &env.home, "alpha", "eng", "baseline", "alice");
    let tid = opened["id"].as_str().unwrap().to_owned();
    run_cmd(
        &env.work,
        &env.home,
        &["board", "inbox", "--board", "alpha", "--as", "georg"],
    );

    // Two distinct standalone asks followed by a reply (reply causally depends on both asks).
    run_cmd(
        &env.work,
        &env.home,
        &[
            "board", "ask", &tid, "georg", "--board", "alpha", "--as", "alice",
        ],
    );
    run_cmd(
        &env.work,
        &env.home,
        &[
            "board", "ask", &tid, "georg", "--board", "alpha", "--as", "bob",
        ],
    );
    let reply = reply_msg(
        &env.work,
        &env.home,
        "alpha",
        &tid,
        "details after ask",
        "alice",
    );
    let reply_id = reply["id"].as_str().unwrap().to_owned();

    let batch = run_cmd(
        &env.work,
        &env.home,
        &[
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
            "--as",
            "georg",
        ],
    );
    let events = batch["events"].as_array().unwrap();
    let msg_idx = events
        .iter()
        .position(|e| e["type"].as_str() == Some("message") && e["id"].as_str() == Some(&reply_id))
        .unwrap_or_else(|| panic!("missing reply event: {events:?}"));
    let await_indices: Vec<usize> = events
        .iter()
        .enumerate()
        .filter_map(|(i, e)| (e["type"].as_str() == Some("await")).then_some(i))
        .collect();
    assert_eq!(
        await_indices.len(),
        2,
        "both distinct standalone asks must deliver in one batch: {events:?}"
    );
    assert!(
        await_indices.iter().all(|&i| i < msg_idx),
        "standalone asks must precede causally later reply: {events:?}"
    );
    assert_eq!(
        events[await_indices[0]]["previous_caller_actionable"],
        Json::Bool(false),
        "first unseen ask must report pre-ask state: {events:?}"
    );

    // Second wait on the same cursor file must time out (no delayed duplicate ask).
    assert_eq!(
        wait_inbox_cursor_timeout(&env.work, &env.home, &cursor_path),
        "TIMEOUT"
    );
}

fn append_compound_await_and_escalate(home: &Path, dir: &str, thread_uid: EventId) {
    let store_dir = home.join(".boards").join(dir);
    let binding: Json =
        parse_json(&std::fs::read_to_string(store_dir.join("binding.json")).unwrap()).unwrap();
    let replica = ReplicaId::parse(binding["replica"].as_str().unwrap()).unwrap();
    let seg_path = store_dir
        .join("events")
        .join(replica.as_str())
        .join("000001.jsonl");
    let existing = std::fs::read_to_string(&seg_path).unwrap();
    let last_line = existing
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap();
    let last_doc: Json = parse_json(last_line).unwrap();
    let last_id = EventId::parse(last_doc["id"].as_str().unwrap()).unwrap();

    let ev = BoardEvent {
        id: uuid7(&Clock::system()),
        replica,
        deps: vec![last_id],
        actor: ActorMeta {
            name: "alice".to_owned(),
            agent: None,
            thread: None,
            project: None,
        },
        op: BoardOp::ThreadAwait {
            thread_uid,
            delta: ThreadAwaitDelta {
                await_replace: None,
                await_add: vec!["georg".to_owned()],
                await_clear: ClearAwaiting::Keep,
                kind: Some("blocker".to_owned()),
            },
        },
    };
    let encoded = encode_board_event(&ev).unwrap();
    let mut file = OpenOptions::new().append(true).open(&seg_path).unwrap();
    file.write_all(&encoded).unwrap();
    file.write_all(b"\n").unwrap();
    let cache = store_dir.join(layout::BOARD_PROJECTION);
    if cache.exists() {
        let _ = std::fs::remove_file(cache);
    }
}

#[test]
fn board_wait_inbox_compound_await_and_escalate_survives_mid_op_epipe() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-compound-epipe");
    let env = init_board(&root, "alpha", "alp");
    let cursor_path = root.join("compound-cursor.json");

    let opened = post_msg(&env.work, &env.home, "alpha", "eng", "base thread", "alice");
    let thread_uid = EventId::parse(opened["uid"].as_str().unwrap()).unwrap();
    run_cmd(
        &env.work,
        &env.home,
        &["board", "inbox", "--board", "alpha", "--as", "georg"],
    );

    let dir = board_dir(&env.work, &env.home, "alpha");
    append_compound_await_and_escalate(&env.home, &dir, thread_uid);

    let mut child = sandbox
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--board",
            "alpha",
            "--local",
            "--stream",
            "--cursor-file",
            path_text(&cursor_path),
            "--interval",
            "50ms",
            "--timeout",
            "30s",
            "--as",
            "georg",
        ])
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .command()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let (err_tx, err_rx) = mpsc::channel();
    let _err_thread = spawn_stderr_drain(stderr, err_tx);

    // Read ONLY line 1 (`escalate`) and immediately close stdout before line 2 (`await`).
    let line1 = parse_json(&read_one_line(&mut stdout)).unwrap();
    assert_eq!(line1["type"].as_str(), Some("escalate"), "{line1:?}");
    drop(stdout);

    let status = exited_within(&mut child, Duration::from_secs(5)).expect("exit after EPIPE");
    let _ = err_rx.recv_timeout(Duration::from_secs(5));
    assert_eq!(status.code(), Some(0));

    // Resume on the same cursor file: MUST still deliver `await` (never acknowledged early!).
    let resumed = run_cmd(
        &env.work,
        &env.home,
        &[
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
            "--as",
            "georg",
        ],
    );
    let types: Vec<&str> = resumed["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["type"].as_str())
        .collect();
    assert_eq!(
        types,
        vec!["await"],
        "resume after mid-compound EPIPE must deliver only the unflushed await: {resumed:?}"
    );
}

#[test]
fn board_wait_hides_restored_reply_while_thread_root_remains_retracted() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-restore-hidden-root");
    let env = init_board(&root, "alpha", "alp");
    let cursor_path = root.join("restore-cursor.json");

    let opened = post_msg(&env.work, &env.home, "alpha", "eng", "secret root", "alice");
    let tid = opened["id"].as_str().unwrap().to_owned();
    let r1 = reply_msg(&env.work, &env.home, "alpha", &tid, "secret reply", "bob");
    let r1_id = r1["id"].as_str().unwrap().to_owned();

    run_cmd(
        &env.work,
        &env.home,
        &[
            "board", "retract", &r1_id, "--board", "alpha", "--as", "bob",
        ],
    );
    run_cmd(
        &env.work,
        &env.home,
        &[
            "board", "retract", &tid, "--board", "alpha", "--as", "alice",
        ],
    );
    assert_eq!(
        wait_inbox_cursor_timeout(&env.work, &env.home, &cursor_path),
        "TIMEOUT"
    );

    // Undo ONLY the reply while root remains retracted: reply body must stay hidden!
    run_cmd(
        &env.work,
        &env.home,
        &[
            "board", "retract", &r1_id, "--undo", "--board", "alpha", "--as", "bob",
        ],
    );
    assert_eq!(
        wait_inbox_cursor_timeout(&env.work, &env.home, &cursor_path),
        "TIMEOUT"
    );
}

#[test]
fn board_wait_single_batch_inbox_skips_caller_own_restored_reply() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-own-restore");
    let env = init_board(&root, "alpha", "alp");
    let own_cursor = root.join("own-cursor.json");

    let opened = post_msg(&env.work, &env.home, "alpha", "eng", "open thread", "alice");
    let tid = opened["id"].as_str().unwrap().to_owned();
    let own = reply_msg(&env.work, &env.home, "alpha", &tid, "my own reply", "georg");
    let own_id = own["id"].as_str().unwrap().to_owned();
    run_cmd(
        &env.work,
        &env.home,
        &["board", "inbox", "--board", "alpha", "--as", "georg"],
    );
    run_cmd(
        &env.work,
        &env.home,
        &[
            "board", "retract", &own_id, "--board", "alpha", "--as", "georg",
        ],
    );
    assert_eq!(
        wait_inbox_cursor_timeout(&env.work, &env.home, &own_cursor),
        "TIMEOUT"
    );
    run_cmd(
        &env.work,
        &env.home,
        &[
            "board", "retract", &own_id, "--undo", "--board", "alpha", "--as", "georg",
        ],
    );
    assert_eq!(
        wait_inbox_cursor_timeout(&env.work, &env.home, &own_cursor),
        "TIMEOUT"
    );
}

#[test]
fn board_wait_stream_attributes_await_clear_on_retraction_to_retract_op() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-retract-await-attr");
    let env = init_board(&root, "alpha", "alp");

    let opened = run_cmd(
        &env.work,
        &env.home,
        &[
            "board",
            "post",
            "eng",
            "please approve",
            "--board",
            "alpha",
            "--ask",
            "georg",
            "--as",
            "alice",
        ],
    );
    let tid = opened["id"].as_str().unwrap().to_owned();
    let root_uid = opened["uid"].as_str().unwrap().to_owned();

    let cmd = sandbox
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--board",
            "alpha",
            "--local",
            "--stream",
            "--interval",
            "50ms",
            "--timeout",
            "30s",
            "--as",
            "georg",
        ])
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .command();
    let child = StreamChild::spawn(cmd);
    let first = child.next_json(STREAM_TIMEOUT);
    assert_eq!(first["type"].as_str(), Some("message"));

    let retracted = run_cmd(
        &env.work,
        &env.home,
        &[
            "board",
            "retract",
            &tid,
            "withdrawn",
            "--board",
            "alpha",
            "--as",
            "bob",
            "--force",
        ],
    );
    let retract_op_uid = retracted["event_id"].as_str().unwrap();

    let aw = child.next_matching(STREAM_TIMEOUT, |e| {
        e["type"].as_str() == Some("await") && e["caller_actionable"] == Json::Bool(false)
    });
    assert_eq!(aw["by"].as_str(), Some("bob"), "{aw:?}");
    assert_eq!(aw["uid"].as_str(), Some(retract_op_uid), "{aw:?}");
    assert_ne!(
        aw["uid"].as_str(),
        Some(root_uid.as_str()),
        "must not attribute retraction clear to original ask: {aw:?}"
    );

    child.send_signal(Signal::INT);
    let (status, _) = child.wait_exit(STREAM_TIMEOUT);
    assert_eq!(status.code(), Some(130));
}

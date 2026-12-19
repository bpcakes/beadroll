use std::time::Duration;

use beadroll_core::id::EventId;
use beadroll_test_support::{Json, code, path_text};
use rustix::process::Signal;

use super::regressions_recovery::{
    append_compound_ask_and_blocker, interrupt_after_escalation, wait_inbox_cursor,
};
use super::{StreamChild, init_board};

const STREAM_TIMEOUT: Duration = Duration::from_secs(20);

#[test]
fn board_wait_inbox_orders_standalone_ask_before_reply_and_delivers_multiple_asks() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-causal-asks");
    let env = init_board(&sandbox, &root, "alpha", "alp");
    let cursor_path = root.join("wait-cursor.json");

    let opened = env.post_msg("alpha", "eng", "baseline", "alice");
    let tid = opened["id"].as_str().unwrap().to_owned();
    env.run_cmd(&["board", "inbox", "--board", "alpha", "--as", "georg"]);

    // Two distinct standalone asks followed by a reply (reply causally depends on both asks).
    env.run_cmd(&[
        "board", "ask", &tid, "georg", "--board", "alpha", "--as", "alice",
    ]);
    env.run_cmd(&[
        "board", "ask", &tid, "georg", "--board", "alpha", "--as", "bob",
    ]);
    let reply = env.reply_msg("alpha", &tid, "details after ask", "alice");
    let reply_id = reply["id"].as_str().unwrap().to_owned();

    let batch = env.run_cmd(&[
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
    ]);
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
        code(&wait_inbox_cursor(&env, &cursor_path, "1s")),
        "TIMEOUT"
    );
}

#[test]
fn board_wait_inbox_compound_await_and_escalate_survives_mid_op_epipe() {
    let (sandbox, machine) = crate::fresh_this_build_machine("watcher");
    let root = sandbox.root().join("board-wait-compound-epipe");
    let env = init_board(&sandbox, &root, "alpha", "alp");
    let cursor_path = root.join("compound-cursor.json");

    let opened = env.post_msg("alpha", "eng", "base thread", "alice");
    let thread_uid = EventId::parse(opened["uid"].as_str().unwrap()).unwrap();
    env.run_cmd(&["board", "inbox", "--board", "alpha", "--as", "georg"]);

    let dir = env.board_dir("alpha");
    append_compound_ask_and_blocker(&env.home, &dir, thread_uid, thread_uid);

    interrupt_after_escalation(&machine, &env, &cursor_path);
    let resumed = wait_inbox_cursor(&env, &cursor_path, "5s").assert_json();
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
    let env = init_board(&sandbox, &root, "alpha", "alp");
    let cursor_path = root.join("restore-cursor.json");

    let opened = env.post_msg("alpha", "eng", "secret root", "alice");
    let tid = opened["id"].as_str().unwrap().to_owned();
    let r1 = env.reply_msg("alpha", &tid, "secret reply", "bob");
    let r1_id = r1["id"].as_str().unwrap().to_owned();

    env.run_cmd(&[
        "board", "retract", &r1_id, "--board", "alpha", "--as", "bob",
    ]);
    env.run_cmd(&[
        "board", "retract", &tid, "--board", "alpha", "--as", "alice",
    ]);
    assert_eq!(
        code(&wait_inbox_cursor(&env, &cursor_path, "1s")),
        "TIMEOUT"
    );

    // Undo ONLY the reply while root remains retracted: reply body must stay hidden!
    env.run_cmd(&[
        "board", "retract", &r1_id, "--undo", "--board", "alpha", "--as", "bob",
    ]);
    assert_eq!(
        code(&wait_inbox_cursor(&env, &cursor_path, "1s")),
        "TIMEOUT"
    );
}

#[test]
fn board_wait_single_batch_inbox_skips_caller_own_restored_reply() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-own-restore");
    let env = init_board(&sandbox, &root, "alpha", "alp");
    let own_cursor = root.join("own-cursor.json");

    let opened = env.post_msg("alpha", "eng", "open thread", "alice");
    let tid = opened["id"].as_str().unwrap().to_owned();
    let own = env.reply_msg("alpha", &tid, "my own reply", "georg");
    let own_id = own["id"].as_str().unwrap().to_owned();
    env.run_cmd(&["board", "inbox", "--board", "alpha", "--as", "georg"]);
    env.run_cmd(&[
        "board", "retract", &own_id, "--board", "alpha", "--as", "georg",
    ]);
    assert_eq!(code(&wait_inbox_cursor(&env, &own_cursor, "1s")), "TIMEOUT");
    env.run_cmd(&[
        "board", "retract", &own_id, "--undo", "--board", "alpha", "--as", "georg",
    ]);
    assert_eq!(code(&wait_inbox_cursor(&env, &own_cursor, "1s")), "TIMEOUT");
}

#[test]
fn board_wait_stream_attributes_await_clear_on_retraction_to_retract_op() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-retract-await-attr");
    let env = init_board(&sandbox, &root, "alpha", "alp");

    let opened = env.run_cmd(&[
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
    ]);
    let tid = opened["id"].as_str().unwrap().to_owned();
    let root_uid = opened["uid"].as_str().unwrap().to_owned();

    let cmd = env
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
        .command();
    let child = StreamChild::spawn(cmd);
    let first = child.next_json(STREAM_TIMEOUT);
    assert_eq!(first["type"].as_str(), Some("message"));

    let retracted = env.run_cmd(&[
        "board",
        "retract",
        &tid,
        "withdrawn",
        "--board",
        "alpha",
        "--as",
        "bob",
        "--force",
    ]);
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

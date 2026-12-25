use std::time::Duration;

use beadroll_test_support::{Json, code, path_text, wait_until};
use rustix::process::Signal;

use super::basics::event_thread_ids;
use super::{StreamChild, init_board};

#[test]
fn board_wait_inbox_mine_ignores_uninvolved_threads_and_enforces_cursor_file_scope() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-inbox-mine");
    let env = init_board(&sandbox, &root, "alpha", "alp");

    let chatter = env.post_msg("alpha", "eng", "uninvolved chatter", "alice");
    let chatter_tid = chatter["id"].as_str().unwrap().to_owned();
    env.post_msg("alpha", "repo/eng", "project channel chatter", "alice");

    let timed_out = env
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--mine",
            "--board",
            "alpha",
            "--local",
            "--interval",
            "50ms",
            "--timeout",
            "150ms",
            "--as",
            "georg",
        ])
        .env("BEAD_PROJECT", "repo")
        .run_json();
    assert_eq!(timed_out.returncode(), 1);
    assert_eq!(code(&timed_out), "TIMEOUT");

    let cursor_path = root.join("mine-cursor.json");
    let direct = env.post_msg("alpha", "eng", "direct ping @georg", "alice");
    let direct_tid = direct["id"].as_str().unwrap();

    let first = env
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--mine",
            "--board",
            "alpha",
            "--local",
            "--cursor-file",
            path_text(&cursor_path),
            "--timeout",
            "2s",
            "--as",
            "georg",
        ])
        .env("BEAD_PROJECT", "repo")
        .expect_json();
    assert_eq!(event_thread_ids(&first), vec![direct_tid]);
    assert_eq!(first["mode"].as_str(), Some("inbox_mine"));
    assert!(
        std::fs::read_to_string(&cursor_path)
            .unwrap()
            .contains(r#""mode": "inbox_mine""#)
    );

    // Using an inbox:mine cursor file without --mine is rejected with VALIDATION.
    let mismatch = env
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
            "2s",
            "--as",
            "georg",
        ])
        .run_json();
    mismatch.assert_exit(1).assert_error_code("VALIDATION");

    // Mentioning @georg on the earlier uninvolved thread wakes --inbox --mine with full thread context.
    let reply = env.reply_msg("alpha", &chatter_tid, "looping @georg in now", "bob");
    let reply_id = reply["id"].as_str().unwrap();
    let second = env
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--mine",
            "--board",
            "alpha",
            "--local",
            "--cursor-file",
            path_text(&cursor_path),
            "--timeout",
            "2s",
            "--as",
            "georg",
        ])
        .env("BEAD_PROJECT", "repo")
        .expect_json();
    let ids: Vec<&str> = second["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["id"].as_str())
        .collect();
    assert_eq!(ids, vec![chatter_tid.as_str(), reply_id]);
}

#[test]
fn board_wait_inbox_mine_stream_emits_restore_after_initial_retraction_with_cursor_file() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-mine-initial-retract");
    let env = init_board(&sandbox, &root, "alpha", "alp");
    let cursor_path = root.join("mine-stream-cursor.json");

    let opened = env.post_msg("alpha", "eng", "heads up @georg", "alice");
    let tid = opened["id"].as_str().unwrap().to_owned();
    let drained = env.run_cmd(&[
        "board", "inbox", "--board", "alpha", "--mine", "--as", "georg",
    ]);
    assert_eq!(drained["delivered"].as_i64(), Some(1));

    // Retract the personal post before starting the personal stream watcher.
    env.run_cmd(&[
        "board", "retract", &tid, "draft", "--board", "alpha", "--as", "alice",
    ]);

    let cmd = env
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--mine",
            "--stream",
            "--board",
            "alpha",
            "--local",
            "--cursor-file",
            path_text(&cursor_path),
            "--interval",
            "50ms",
            "--timeout",
            "15s",
            "--as",
            "georg",
        ])
        .command();
    let child = StreamChild::spawn(cmd);
    wait_until(
        "initial personal cursor file",
        Duration::from_secs(5),
        || cursor_path.is_file(),
    );

    // Restoring the retracted personal post emits a restore event on the seeded stream.
    env.run_cmd(&[
        "board", "retract", &tid, "--undo", "--board", "alpha", "--as", "alice",
    ]);
    let restored = child.next_matching(Duration::from_secs(5), |ev| {
        ev["type"].as_str() == Some("restore") && ev["id"].as_str() == Some(tid.as_str())
    });
    assert_eq!(restored["is_root"], Json::Bool(true));
    assert_eq!(restored["body"].as_str(), Some("heads up @georg"));
    child.send_signal(Signal::INT);
    let (status, _) = child.wait_exit(Duration::from_secs(5));
    assert_eq!(status.code(), Some(130));
}

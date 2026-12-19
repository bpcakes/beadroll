use std::path::Path;
use std::time::Duration;

use beadroll_test_support::{Gate, code, exited_within, parse_json, path_text};
use rustix::process::{Signal, kill_process};

use super::super::board_fixture::pinned_board;
use super::{init_board, interrupt_after_first_line, read_one_line_unbuffered, spawn_raw_stream};

fn channel_args<'a>(cursor_path: &'a Path, extra: &[&'a str]) -> Vec<&'a str> {
    let mut args = vec![
        "board",
        "wait",
        "--channel",
        "eng",
        "--all-boards",
        "--local",
        "--cursor-file",
        path_text(cursor_path),
        "--as",
        "georg",
    ];
    args.extend_from_slice(extra);
    args
}

#[test]
fn board_wait_cursor_file_saves_non_inbox_baseline_across_timeout_and_multi_board_epipe() {
    let (sandbox, machine) = crate::fresh_this_build_machine("watcher");
    let root = sandbox.root().join("board-wait-cursor-baseline");
    let env = init_board(&sandbox, &root, "alpha", "alp");
    env.init_peer(&root, "beta", "bet");
    let cursor_path = root.join("chan-cursor.json");

    // Run 1 times out with zero events on `--channel eng` — must still persist starting baseline.
    env.post_msg("alpha", "eng", "old-alpha", "alice");
    let empty = env
        .cmd(channel_args(
            &cursor_path,
            &["--interval", "50ms", "--timeout", "1500ms"],
        ))
        .run_json();
    assert_eq!(code(&empty), "TIMEOUT");
    assert!(cursor_path.exists(), "initial baseline must be persisted");

    // Post on BOTH boards while watcher is down; stream, flush ONLY board 1, then drop stdout (EPIPE).
    env.post_msg("alpha", "eng", "new-alpha", "alice");
    env.post_msg("beta", "eng", "new-beta", "bob");

    let args = channel_args(
        &cursor_path,
        &["--stream", "--interval", "50ms", "--timeout", "10s"],
    );
    let cmd = pinned_board(&machine, &env.work, &env.home, args);
    let first = interrupt_after_first_line(cmd, &cursor_path);
    let first_body = first["body"].as_str().unwrap();
    assert!(
        first_body == "new-alpha" || first_body == "new-beta",
        "{first:?}"
    );

    let expected_second = if first_body == "new-alpha" {
        "new-beta"
    } else {
        "new-alpha"
    };
    let resumed = env
        .cmd(channel_args(&cursor_path, &["--timeout", "5s"]))
        .expect_json();
    let events = resumed["events"].as_array().unwrap();
    assert_eq!(events.len(), 1, "{resumed:?}");
    assert_eq!(events[0]["body"].as_str(), Some(expected_second));
}

#[test]
fn board_wait_cursor_file_delayed_same_board_writer_never_rolls_back_newer_progress() {
    let (sandbox, machine) = crate::fresh_this_build_machine("watch");
    let root = sandbox.root().join("board-wait-cursor-no-rollback");
    let env = init_board(&sandbox, &root, "alpha", "alp");
    let cursor_path = root.join("same-board-cursor.json");

    let opened = env.post_msg("alpha", "eng", "h1 @georg", "alice");
    let tid = opened["id"].as_str().unwrap().to_owned();

    // Writer A observes H1, delivers it to stdout, and pauses right before persisting its advance.
    let gate = Gate::new(&sandbox, "persist");
    let cmd = pinned_board(
        &machine,
        &env.work,
        &env.home,
        [
            "board",
            "wait",
            "--inbox",
            "--board",
            "alpha",
            "--local",
            "--cursor-file",
            path_text(&cursor_path),
            "--timeout",
            "10s",
            "--as",
            "georg",
            "--json",
        ],
    );
    let (out_a, ()) = gate.run_at("wait.cursor.before-persist", cmd, || {
        // Post descendant H2 and let Writer B deliver & persist BOTH H1 and H2 first.
        env.reply_msg("alpha", &tid, "h2 descendant @georg", "alice");
        let batch_b = env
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
                "--as",
                "georg",
            ])
            .expect_json();
        assert_eq!(batch_b["count"].as_i64(), Some(2), "{batch_b:?}");
    });
    out_a.assert_ok();
    let after = env
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--board",
            "alpha",
            "--local",
            "--cursor-file",
            path_text(&cursor_path),
            "--interval",
            "50ms",
            "--timeout",
            "1s",
            "--as",
            "georg",
        ])
        .run_json();
    assert_eq!(
        code(&after),
        "TIMEOUT",
        "delayed writer A must not roll back writer B's H2 coverage: {after:?}"
    );
}

#[test]
fn board_wait_cursor_file_persists_owned_replies_across_restart_for_retraction() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-owned-restart");
    let env = init_board(&sandbox, &root, "alpha", "alp");
    let cursor_path = root.join("owned-cursor.json");

    let opened = env.post_msg("alpha", "eng", "hello @georg", "alice");
    let tid = opened["id"].as_str().unwrap().to_owned();

    // Run 1 delivers alice's post and tracks the thread.
    env.cmd([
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
    ])
    .expect_json();

    // Caller posts own reply (silent in inbox) and alice posts a follow-up; run 2 observes both.
    let own = env.reply_msg("alpha", &tid, "my answer", "georg");
    let own_id = own["id"].as_str().unwrap().to_owned();
    env.reply_msg("alpha", &tid, "thanks", "alice");
    env.cmd([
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
    ])
    .expect_json();

    // After restart, retracting the caller's own reply must emit `retract` in `--stream`.
    env.cmd([
        "board", "retract", &own_id, "typo", "--board", "alpha", "--as", "georg",
    ])
    .expect_json();
    let cmd = env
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
            "5s",
            "--as",
            "georg",
        ])
        .command();
    let (mut child, mut stdout, _stderr) = spawn_raw_stream(cmd);
    let ev = parse_json(&read_one_line_unbuffered(&mut stdout)).unwrap();
    assert_eq!(ev["type"].as_str(), Some("retract"), "{ev:?}");
    assert_eq!(ev["id"].as_str(), Some(own_id.as_str()), "{ev:?}");
    let _ = kill_process(child.pid(), Signal::INT);
    let _ = exited_within(child.as_mut(), Duration::from_secs(5));
}

#[test]
fn board_wait_cursor_file_supports_per_board_handles_and_descriptive_filter_errors() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-per-board-handles");
    let env = init_board(&sandbox, &root, "alpha", "alp");
    env.init_peer(&root, "beta", "bet");
    let cursor_path = root.join("multi-handle-cursor.json");

    // Distinct per-board handles for the same human OS login.
    env.cmd(["board", "config", "--board", "alpha", "--handle", "georg-a"])
        .env("USER", "georg")
        .expect_json();
    env.cmd(["board", "config", "--board", "beta", "--handle", "georg-b"])
        .env("USER", "georg")
        .expect_json();
    env.post_msg("alpha", "eng", "for alpha", "alice");

    // Run `--all-boards`, then narrow to `--board alpha` using the same cursor file!
    let all = env
        .cmd([
            "board",
            "wait",
            "--channel",
            "eng",
            "--all-boards",
            "--local",
            "--cursor-file",
            path_text(&cursor_path),
            "--interval",
            "50ms",
            "--timeout",
            "1500ms",
        ])
        .env("USER", "georg")
        .run_json();
    assert_eq!(code(&all), "TIMEOUT", "{all:?}");
    assert!(cursor_path.exists(), "initial baseline must be persisted");

    env.post_msg("alpha", "eng", "second alpha", "alice");
    let single = env
        .cmd([
            "board",
            "wait",
            "--channel",
            "eng",
            "--board",
            "alpha",
            "--local",
            "--cursor-file",
            path_text(&cursor_path),
            "--timeout",
            "5s",
        ])
        .env("USER", "georg")
        .expect_json();
    assert_eq!(single["count"].as_i64(), Some(1), "{single:?}");

    // Mismatched channel filter error must include concrete channel names, not just `"channel"`.
    let mismatch = env
        .cmd([
            "board",
            "wait",
            "--channel",
            "ops",
            "--board",
            "alpha",
            "--local",
            "--cursor-file",
            path_text(&cursor_path),
            "--timeout",
            "1s",
        ])
        .env("USER", "georg")
        .run_json();
    assert_eq!(code(&mismatch), "VALIDATION");
    assert!(
        mismatch.stderr.contains("channel:eng") && mismatch.stderr.contains("channel:ops"),
        "filter mismatch must name both channels: {}",
        mismatch.stderr
    );
}

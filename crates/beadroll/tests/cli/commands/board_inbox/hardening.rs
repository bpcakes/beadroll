use std::process::Stdio;

use beadroll_core::board::BoardCaller;
use beadroll_store::{cursor_file_name, layout};
use beadroll_test_support::{Json, parse_json};

use super::setup_two_boards;

#[test]
fn board_inbox_supports_explicit_limit_zero_and_one_and_refreshes_last_used_on_empty() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-inbox-limits");
    let cli = setup_two_boards(&sandbox, &root);

    for i in 1..=3 {
        cli.expect_json([
            "board",
            "post",
            "eng",
            &format!("Msg {i} @georg"),
            "--board",
            "alpha",
            "--as",
            "orch-a",
        ]);
    }

    // `--limit 1` delivers strictly 1 item and marks `has_more: true`.
    let one = cli.expect_json([
        "board", "inbox", "--board", "alpha", "--limit", "1", "--as", "georg",
    ]);
    assert_eq!(one["delivered"].as_i64(), Some(1), "{one:?}");
    assert_eq!(one["total_unseen"].as_i64(), Some(3));
    assert_eq!(one["has_more"], Json::Bool(true));

    // `--limit 0` delivers all remaining items at once.
    let rest = cli.expect_json([
        "board", "inbox", "--board", "alpha", "--limit", "0", "--as", "georg",
    ]);
    assert_eq!(rest["delivered"].as_i64(), Some(2), "{rest:?}");
    assert_eq!(rest["has_more"], Json::Bool(false));

    // Backdate `last_used_ms` on disk; an empty committing inbox must still refresh it.
    let alpha_dir = cli.board_dir_name("alpha");
    let caller = BoardCaller::by_handle("georg").unwrap();
    let cursor_path = cli
        .store_path(&alpha_dir)
        .join(layout::BOARD_CURSORS)
        .join(cursor_file_name(&caller));
    let before_text = std::fs::read_to_string(&cursor_path).unwrap();
    let before: Json = parse_json(&before_text).unwrap();
    let before_ms = before["last_used_ms"].as_i64().unwrap();
    let backdated = before_text.replace(&before_ms.to_string(), "1700000000000");
    std::fs::write(&cursor_path, backdated).unwrap();

    let empty = cli.expect_json(["board", "inbox", "--board", "alpha", "--as", "georg"]);
    assert_eq!(empty["delivered"].as_i64(), Some(0));

    let after: Json = parse_json(&std::fs::read_to_string(&cursor_path).unwrap()).unwrap();
    let after_ms = after["last_used_ms"].as_i64().unwrap();
    assert!(
        after_ms > 1_700_000_000_000,
        "empty committing inbox must refresh last_used_ms: after={after_ms}"
    );
}

#[test]
fn inbox_reports_the_cursor_error_when_no_opened_board_can_be_read() {
    let sandbox = crate::sandbox();
    let cli = setup_two_boards(&sandbox, sandbox.root());
    let alpha = cli.store_path(&cli.board_dir_name("alpha"));
    let beta = cli.store_path(&cli.board_dir_name("beta"));
    std::fs::write(alpha.join(layout::BOARD_BINDING), b"{bad").unwrap();
    let cursors = beta.join(layout::BOARD_CURSORS);
    std::fs::create_dir_all(&cursors).unwrap();
    let caller = BoardCaller::by_handle("georg").unwrap();
    std::fs::write(cursors.join(cursor_file_name(&caller)), b"{bad").unwrap();

    let inbox = ["board", "inbox", "--peek", "--as", "georg", "--local"];
    let single = cli
        .cmd(inbox.into_iter().chain(["--board", "beta"]))
        .run_json();
    single.assert_exit(1).assert_error_code("CONFIG");
    let all = cli
        .cmd(inbox.into_iter().chain(["--all-boards"]))
        .run_json();
    all.assert_exit(1);
    assert!(all.stdout.is_empty());
    assert_eq!(all.stderr, single.stderr);
}

#[test]
fn board_inbox_isolates_corrupt_cursor_and_commits_healthy_board_on_partial_commit_failure() {
    let (sandbox, machine) = crate::fresh_this_build_machine("board");
    let root = sandbox.root().join("board-inbox-isolation");
    let cli = setup_two_boards(&sandbox, &root);

    cli.expect_json([
        "board",
        "post",
        "eng",
        "Alpha ping @georg",
        "--board",
        "alpha",
        "--as",
        "orch-a",
    ]);
    let beta_post = cli.expect_json([
        "board",
        "post",
        "ops",
        "Beta ping @georg",
        "--board",
        "beta",
        "--as",
        "orch-b",
    ]);
    let beta_tid = beta_post["id"].as_str().unwrap().to_owned();

    // 1. Corrupt alpha's cursor file: `--all-boards` warns, reports `skipped`, and delivers beta.
    let alpha_dir = cli.board_dir_name("alpha");
    let caller = BoardCaller::by_handle("georg").unwrap();
    let alpha_cursor = cli
        .store_path(&alpha_dir)
        .join(layout::BOARD_CURSORS)
        .join(cursor_file_name(&caller));
    std::fs::create_dir_all(alpha_cursor.parent().unwrap()).unwrap();
    std::fs::write(&alpha_cursor, b"{corrupt json").unwrap();

    let isolated = cli.expect_json(["board", "inbox", "--all-boards", "--peek", "--as", "georg"]);
    assert_eq!(isolated["delivered"].as_i64(), Some(1), "{isolated:?}");
    assert_eq!(
        isolated["items"][0]["thread_id"].as_str(),
        Some(beta_tid.as_str())
    );
    let skipped = isolated["skipped"].as_array().unwrap();
    assert_eq!(skipped.len(), 1, "{isolated:?}");
    assert_eq!(skipped[0]["board"].as_str(), Some("alpha"));

    let fallback = cli
        .pinned(
            &machine,
            ["board", "inbox", "--all-boards", "--peek", "--as", "georg"],
        )
        .failpoints("fetch.result=error(REMOTE_UNREACHABLE)")
        .run_json();
    let healthy = fallback.assert_json();
    assert_eq!(healthy["skipped"], isolated["skipped"]);
    assert_eq!(healthy["stale"], Json::Bool(false));
    assert!(!fallback.stderr.contains("REMOTE_UNREACHABLE"));

    // 2. Remove corrupt alpha cursor, then fail ONLY alpha's cursor commit via path failpoint:
    //    beta's cursor must STILL be committed so beta is 0 unread afterwards!
    std::fs::remove_file(&alpha_cursor).unwrap();
    let partial = cli
        .pinned(
            &machine,
            ["board", "inbox", "--all-boards", "--as", "georg", "--json"],
        )
        .failpoints(&format!("atomic-write:{alpha_dir}/cursors=errno(EIO)"))
        .run();
    partial.assert_exit(1);
    let partial_doc = parse_json(&partial.stdout).unwrap();
    assert_eq!(partial_doc["delivered"].as_i64(), Some(2));

    let beta_after = cli.expect_json(["board", "inbox", "--board", "beta", "--as", "georg"]);
    assert_eq!(
        beta_after["delivered"].as_i64(),
        Some(0),
        "healthy board beta must have committed despite alpha failure: {beta_after:?}"
    );
}

#[test]
fn board_inbox_skips_commit_on_closed_stdout_and_rejects_conflicting_board_flags() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-inbox-epipe");
    let cli = setup_two_boards(&sandbox, &root);

    cli.expect_json([
        "board",
        "post",
        "eng",
        "EPIPE test @georg",
        "--board",
        "alpha",
        "--as",
        "orch-a",
    ]);

    // Mutual exclusion between `--board` and `--all-boards`.
    cli.run([
        "board",
        "inbox",
        "--board",
        "alpha",
        "--all-boards",
        "--as",
        "georg",
        "--json",
    ])
    .assert_exit(2)
    .assert_error_code("USAGE");

    // Broken stdout pipe (`EPIPE`) returns exit 0 and does NOT advance the cursor.
    let (pipe_read, pipe_write) = std::io::pipe().unwrap();
    drop(pipe_read);
    let mut cmd = cli
        .cmd([
            "board", "inbox", "--board", "alpha", "--as", "georg", "--json",
        ])
        .command();
    cmd.stdout(pipe_write).stderr(Stdio::piped());
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let still_unread = cli.expect_json(["board", "inbox", "--board", "alpha", "--as", "georg"]);
    assert_eq!(
        still_unread["delivered"].as_i64(),
        Some(1),
        "{still_unread:?}"
    );
}

#[test]
fn board_pending_orders_equal_timestamp_ties_by_uid_before_board_alias() {
    let (sandbox, machine) = crate::fresh_this_build_machine("board");
    let root = sandbox.root().join("board-pending-tie");
    let cli = setup_two_boards(&sandbox, &root);

    // Pin both posts to the exact same millisecond clock stamp.
    let fixed_ns = "clock=at(1765000000000000000)";
    let a = cli
        .pinned(
            &machine,
            [
                "board",
                "post",
                "eng",
                "Tie on alpha",
                "--board",
                "alpha",
                "--kind",
                "blocker",
                "--ask",
                "georg",
                "--as",
                "orch-a",
            ],
        )
        .failpoints(fixed_ns)
        .expect_json();
    let b = cli
        .pinned(
            &machine,
            [
                "board",
                "post",
                "ops",
                "Tie on beta",
                "--board",
                "beta",
                "--kind",
                "blocker",
                "--ask",
                "georg",
                "--as",
                "orch-b",
            ],
        )
        .failpoints(fixed_ns)
        .expect_json();
    let mut expected_uids = [
        a["uid"].as_str().unwrap().to_owned(),
        b["uid"].as_str().unwrap().to_owned(),
    ];
    expected_uids.sort();

    let queued = cli.expect_json(["board", "pending", "--all-boards", "--as", "georg"]);
    let actual_uids: Vec<&str> = queued["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["uid"].as_str().unwrap())
        .collect();
    assert_eq!(
        actual_uids,
        vec![expected_uids[0].as_str(), expected_uids[1].as_str()]
    );
}

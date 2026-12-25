use beadroll_test_support::{Json, executable, parse_json, prepend_path};

use super::{BoardCli, init_board_env};

fn request_token(cli: &BoardCli<'_>, tid: &str, handle: &str) -> String {
    cli.expect_json(["board", "read", tid, "--as", handle, "--local"])["thread"]["requests"][0]
        ["token"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[track_caller]
fn assert_unread_refused_with_hint(
    cli: &BoardCli<'_>,
    argv: &[&str],
    expected_count_text: &str,
    expected_hint: &str,
) {
    let failed = cli.cmd(argv.iter().copied()).run_json();
    failed
        .assert_exit(1)
        .assert_error_code("EXPECTATION_MISMATCH");
    let err = parse_json(&failed.stderr).unwrap();
    assert!(
        err["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains(expected_count_text)),
        "{argv:?}: {err:?}"
    );
    assert_eq!(
        err["error"]["hint"].as_str(),
        Some(expected_hint),
        "{argv:?}: {err:?}"
    );
}

#[test]
fn reply_expect_read_refuses_unread_messages_across_plain_reviewed_and_choice_replies() {
    let sandbox = crate::sandbox();
    let cli = init_board_env(&sandbox, sandbox.root(), "expect-read", "team");

    let choice_tid = cli.expect_json([
        "board",
        "post",
        "release",
        "Ship now?",
        "--as",
        "alice",
        "--kind",
        "decision",
        "--ask",
        "bob",
        "--option",
        "yes=Ship",
        "--option",
        "no=Hold",
    ])["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let plain_tid = cli.expect_json([
        "board", "post", "eng", "Verify?", "--as", "alice", "--kind", "question", "--ask", "bob",
    ])["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let choice_token = request_token(&cli, &choice_tid, "bob");
    let plain_token = request_token(&cli, &plain_tid, "bob");
    let mine_hint = "Run `bead board inbox --board team --mine --as bob`, then decide whether the reply still stands.";

    for argv in [
        &[
            "board",
            "reply",
            &plain_tid,
            "Blind",
            "--as",
            "bob",
            "--expect-read",
        ][..],
        &[
            "board",
            "reply",
            &plain_tid,
            "Blind reviewed",
            "--as",
            "bob",
            "--expect-request",
            &plain_token,
            "--expect-read",
        ],
        &[
            "board",
            "reply",
            &choice_tid,
            "--as",
            "bob",
            "--choose",
            "yes",
            "--expect-request",
            &choice_token,
            "--expect-read",
        ],
    ] {
        assert_unread_refused_with_hint(
            &cli,
            argv,
            "1 unread message you have not read; nothing was sent",
            mine_hint,
        );
    }

    for tid in [&plain_tid, &choice_tid] {
        assert_eq!(
            cli.expect_json(["board", "read", tid, "--local"])["thread"]["total_messages"].as_i64(),
            Some(1)
        );
    }

    let inbox = cli.expect_json(["board", "inbox", "--board", "team", "--mine", "--as", "bob"]);
    assert_eq!(inbox["delivered"].as_i64(), Some(2));

    let chosen = cli.expect_json([
        "board",
        "reply",
        &choice_tid,
        "--as",
        "bob",
        "--choose",
        "yes",
        "--expect-request",
        &choice_token,
        "--expect-read",
    ]);
    assert_eq!(chosen["choice"]["key"].as_str(), Some("yes"));
}

#[test]
fn reply_expect_read_catches_asks_foreign_replies_and_hints_unfiltered_inbox_when_uninvolved() {
    let sandbox = crate::sandbox();
    let cli = init_board_env(&sandbox, sandbox.root(), "expect-read-race", "team");
    let mine_hint = "Run `bead board inbox --board team --mine --as bob`, then decide whether the reply still stands.";

    let tid = cli.expect_json([
        "board", "post", "eng", "Initial", "--as", "alice", "--ask", "bob",
    ])["id"]
        .as_str()
        .unwrap()
        .to_owned();
    cli.expect_json(["board", "inbox", "--board", "team", "--mine", "--as", "bob"]);

    // Standalone `board ask` after all messages were read still trips `--expect-read` as an unread item.
    cli.expect_json(["board", "ask", &tid, "bob", "--as", "alice"]);
    assert_unread_refused_with_hint(
        &cli,
        &[
            "board",
            "reply",
            &tid,
            "Wait",
            "--as",
            "bob",
            "--expect-read",
        ],
        "1 unread item you have not read; nothing was sent",
        mine_hint,
    );
    cli.expect_json(["board", "inbox", "--board", "team", "--mine", "--as", "bob"]);

    // A concurrent foreign message also trips `--expect-read` until read.
    cli.expect_json(["board", "reply", &tid, "New context", "--as", "carol"]);
    assert_unread_refused_with_hint(
        &cli,
        &[
            "board",
            "reply",
            &tid,
            "Stale",
            "--as",
            "bob",
            "--expect-read",
        ],
        "1 unread message you have not read; nothing was sent",
        mine_hint,
    );
    cli.expect_json(["board", "inbox", "--board", "team", "--mine", "--as", "bob"]);
    let token = request_token(&cli, &tid, "bob");
    cli.expect_json([
        "board",
        "reply",
        &tid,
        "Caught up",
        "--as",
        "bob",
        "--expect-request",
        &token,
        "--expect-read",
    ]);

    // First-time reply to an uninvolved thread hints the unfiltered inbox that clears the guard.
    let uninvolved = cli.expect_json([
        "board",
        "post",
        "random",
        "General discussion",
        "--as",
        "alice",
    ])["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_unread_refused_with_hint(
        &cli,
        &[
            "board",
            "reply",
            &uninvolved,
            "Joining in",
            "--as",
            "bob",
            "--expect-read",
        ],
        "1 unread message you have not read; nothing was sent",
        "Run `bead board inbox --board team --as bob`, then decide whether the reply still stands.",
    );
    let cleared = cli.expect_json(["board", "inbox", "--board", "team", "--as", "bob"]);
    assert_eq!(cleared["delivered"].as_i64(), Some(1));
    cli.expect_json([
        "board",
        "reply",
        &uninvolved,
        "Joining in",
        "--as",
        "bob",
        "--expect-read",
    ]);
}

#[test]
fn explicit_as_board_writes_stamp_parent_harness_without_breaking_reviewed_tokens() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("as-harness-stamp");
    let cli = init_board_env(&sandbox, &root, "stamp", "team");

    let claude_ps = root.join("bin-claude-ps");
    std::fs::create_dir_all(&claude_ps).unwrap();
    executable(
        claude_ps.join("ps"),
        "#!/bin/sh\nprintf '1 /usr/local/bin/claude\\n'\n",
    );

    let posted = cli
        .cmd([
            "board",
            "post",
            "ops",
            "Opened via --as",
            "--as",
            "alice",
            "--ask",
            "owner",
        ])
        .env("PATH", prepend_path(&claude_ps))
        .expect_json();
    let tid = posted["id"].as_str().unwrap().to_owned();

    // Token issued by `read --as owner` (which skips ps) must match `reply --as owner --expect-request`
    // for the same BEAD_THREAD, while rejecting a different or cleared BEAD_THREAD!
    let token = cli
        .cmd(["board", "read", &tid, "--as", "owner", "--local"])
        .env("PATH", prepend_path(&claude_ps))
        .env("BEAD_THREAD", "sess-alpha")
        .expect_json()["thread"]["requests"][0]["token"]
        .as_str()
        .unwrap()
        .to_owned();

    for wrong_thread in [Some("sess-beta"), None] {
        let mut cmd = cli.cmd([
            "board",
            "reply",
            &tid,
            "Mismatched thread",
            "--as",
            "owner",
            "--expect-request",
            &token,
        ]);
        cmd = cmd.env("PATH", prepend_path(&claude_ps));
        if let Some(t) = wrong_thread {
            cmd = cmd.env("BEAD_THREAD", t);
        }
        cmd.run_json()
            .assert_exit(1)
            .assert_error_code("EXPECTATION_MISMATCH");
    }

    cli.cmd([
        "board",
        "reply",
        &tid,
        "Reviewed via --as",
        "--as",
        "owner",
        "--expect-request",
        &token,
    ])
    .env("PATH", prepend_path(&claude_ps))
    .env("BEAD_THREAD", "sess-alpha")
    .expect_json();

    // Oversized non-harness `ps` output (>16 KiB) degrades gracefully to `agent: null` for explicit `--as`.
    let huge_ps = root.join("bin-huge-ps");
    std::fs::create_dir_all(&huge_ps).unwrap();
    let long_arg = "x".repeat(18_000);
    executable(
        huge_ps.join("ps"),
        format!("#!/bin/sh\nprintf '1 /usr/bin/python3 {long_arg}\\n'\n"),
    );
    cli.cmd(["board", "reply", &tid, "Fallback via --as", "--as", "owner"])
        .env("PATH", prepend_path(&huge_ps))
        .expect_json();

    let read = cli.expect_json(["board", "read", &tid, "--local"]);
    let msgs = read["thread"]["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 3);
    assert_eq!(msgs[0]["author"], Json::from("alice"));
    assert_eq!(msgs[0]["agent"], Json::from("claude"));
    assert_eq!(msgs[1]["author"], Json::from("owner"));
    assert_eq!(msgs[1]["agent"], Json::from("claude"));
    assert_eq!(msgs[2]["author"], Json::from("owner"));
    assert_eq!(msgs[2]["agent"], Json::Null);
}

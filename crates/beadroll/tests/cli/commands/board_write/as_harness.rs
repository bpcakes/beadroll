use beadroll_test_support::{Json, executable, prepend_path};

use super::init_board_env;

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

#[test]
fn explicit_as_snooze_and_review_skip_parent_ps_probe_while_emitted_writes_probe() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("as-no-ps-review");
    let cli = init_board_env(&sandbox, &root, "no-ps", "team");

    let tid = cli.expect_json([
        "board", "post", "ops", "Pending?", "--as", "alice", "--kind", "question", "--ask", "bob",
    ])["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let marker = root.join("ps-was-invoked");
    let spy_ps = root.join("bin-spy-ps");
    std::fs::create_dir_all(&spy_ps).unwrap();
    executable(
        spy_ps.join("ps"),
        format!(
            "#!/bin/sh\n: > {}\nprintf '1 /usr/local/bin/claude\\n'\n",
            beadroll_test_support::shell_quoted(&marker)
        ),
    );

    // Explicit-handle snooze does not emit journal events and must skip the ps walk.
    cli.cmd(["board", "snooze", &tid, "--for", "1h", "--as", "bob"])
        .env("PATH", prepend_path(&spy_ps))
        .expect_json();
    assert!(
        !marker.exists(),
        "board snooze --as must not invoke ps when no journal event is emitted"
    );

    // An event-emitting reply under `--as` still probes ps and records the enclosing harness.
    cli.cmd(["board", "reply", &tid, "Done", "--as", "bob"])
        .env("PATH", prepend_path(&spy_ps))
        .expect_json();
    assert!(
        marker.exists(),
        "board reply --as must still invoke ps for emitted event actor metadata"
    );
    let read = cli.expect_json(["board", "read", &tid, "--local"]);
    let msgs = read["thread"]["messages"].as_array().unwrap();
    assert_eq!(msgs[1]["agent"], Json::from("claude"));
}

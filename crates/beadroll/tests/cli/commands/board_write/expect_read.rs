use beadroll_test_support::{Gate, parse_json};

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
fn reply_expect_read_fails_closed_on_unreachable_pull_and_rejects_offline() {
    let (sandbox, machine) = crate::fresh_this_build_machine("expect-read-pull");
    let root = sandbox.root().join("expect-read-pull-closed");
    let cli = init_board_env(&sandbox, &root, "pull-closed", "team");

    let tid = cli.expect_json([
        "board", "post", "ops", "Initial", "--as", "alice", "--ask", "bob",
    ])["id"]
        .as_str()
        .unwrap()
        .to_owned();
    cli.expect_json(["board", "inbox", "--board", "team", "--mine", "--as", "bob"]);

    // Online `--expect-read` must fail closed when pre-write pull cannot reach the remote.
    let unreachable = cli
        .pinned(
            &machine,
            [
                "board",
                "reply",
                &tid,
                "Should not send on stale state",
                "--as",
                "bob",
                "--expect-read",
                "--json",
            ],
        )
        .failpoints("fetch.result=error(REMOTE_UNREACHABLE)")
        .run();
    unreachable
        .assert_exit(1)
        .assert_error_code("REMOTE_UNREACHABLE");

    // `--expect-read --offline` is rejected as a usage error.
    let offline = cli
        .cmd([
            "board",
            "reply",
            &tid,
            "Should not send offline",
            "--as",
            "bob",
            "--expect-read",
            "--offline",
        ])
        .run_json();
    offline.assert_exit(2).assert_error_code("USAGE");

    assert_eq!(
        cli.expect_json(["board", "read", &tid, "--local"])["thread"]["total_messages"].as_i64(),
        Some(1)
    );
}

#[test]
fn reviewed_reply_and_choice_preserve_expectation_mismatch_when_root_is_retracted_with_expect_read()
{
    let sandbox = crate::sandbox();
    let cli = init_board_env(&sandbox, sandbox.root(), "expect-read-retracted", "team");

    let text_tid = cli.expect_json([
        "board",
        "post",
        "ops",
        "Can you verify?",
        "--as",
        "alice",
        "--kind",
        "question",
        "--ask",
        "bob",
    ])["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let text_token = request_token(&cli, &text_tid, "bob");

    let choice_tid = cli.expect_json([
        "board",
        "post",
        "ops",
        "Approve cutover?",
        "--as",
        "alice",
        "--kind",
        "decision",
        "--ask",
        "bob",
        "--option",
        "yes=Proceed",
        "--option",
        "no=Abort",
    ])["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let choice_token = request_token(&cli, &choice_tid, "bob");

    // Requester retracts both roots after Bob has reviewed and obtained request tokens.
    cli.expect_json(["board", "retract", &text_tid, "withdrawn", "--as", "alice"]);
    cli.expect_json([
        "board",
        "retract",
        &choice_tid,
        "withdrawn",
        "--as",
        "alice",
    ]);

    for base in [
        &[
            "board",
            "reply",
            &text_tid,
            "Looks good",
            "--as",
            "bob",
            "--expect-request",
            &text_token,
        ][..],
        &[
            "board",
            "reply",
            &choice_tid,
            "--choose",
            "yes",
            "--as",
            "bob",
            "--expect-request",
            &choice_token,
        ][..],
    ] {
        let mut with_guard = base.to_vec();
        with_guard.push("--expect-read");
        let without_run = cli.cmd(base.iter().copied()).run_json();
        without_run
            .assert_exit(1)
            .assert_error_code("EXPECTATION_MISMATCH");
        let with_run = cli.cmd(with_guard.iter().copied()).run_json();
        with_run
            .assert_exit(1)
            .assert_error_code("EXPECTATION_MISMATCH");
        let without_err = parse_json(&without_run.stderr).unwrap();
        let with_err = parse_json(&with_run.stderr).unwrap();
        assert_eq!(with_err["error"], without_err["error"], "{with_guard:?}");
    }
}

#[test]
fn reply_expect_read_rejects_concurrent_selection_change_after_pull() {
    let (sandbox, machine) = crate::fresh_this_build_machine("expect-read-selection");
    let root = sandbox.root().join("expect-read-selection-change");
    let cli = init_board_env(&sandbox, &root, "selection-change", "team");

    let tid = cli.expect_json([
        "board", "post", "ops", "Ready?", "--as", "alice", "--ask", "bob",
    ])["id"]
        .as_str()
        .unwrap()
        .to_owned();
    cli.expect_json(["board", "inbox", "--board", "team", "--mine", "--as", "bob"]);

    let gate = Gate::new(&sandbox, "expect-read-registry");
    let (run, _) = gate.run_at(
        "board.after-required-pull",
        cli.pinned(
            &machine,
            [
                "board",
                "reply",
                &tid,
                "Looks ready",
                "--as",
                "bob",
                "--expect-read",
                "--json",
            ],
        ),
        || cli.expect_json(["board", "config", "--handle", "alice"]),
    );
    run.assert_exit(1).assert_error_code("EXPECTATION_MISMATCH");
    assert!(run.stderr.contains("retry"), "{run:?}");
    assert!(!run.stderr.contains("token"), "{run:?}");
    assert_eq!(
        cli.expect_json(["board", "read", &tid, "--local"])["thread"]["total_messages"].as_i64(),
        Some(1)
    );

    cli.expect_json([
        "board",
        "reply",
        &tid,
        "Looks ready",
        "--as",
        "bob",
        "--expect-read",
    ]);
    assert_eq!(
        cli.expect_json(["board", "read", &tid, "--local"])["thread"]["total_messages"].as_i64(),
        Some(2)
    );
}

mod ack;
mod as_harness;
mod choices;
mod expect_read;
mod hardening;
mod options;
mod publication;

use std::path::Path;

use beadroll_test_support::{Json, Sandbox, path_text};

use super::board_fixture::{BoardCli, make_bare_remote};

fn init_board_env<'s>(sandbox: &'s Sandbox, root: &Path, name: &str, alias: &str) -> BoardCli<'s> {
    let remote = make_bare_remote(root, &format!("{name}.git"));
    let cli = BoardCli::in_root(sandbox, root);
    let remote_str = path_text(&remote);
    cli.expect_json(["board", "init", "--remote", remote_str, "--alias", alias]);
    cli
}

#[test]
fn comma_separated_requests_share_validation_and_deduplication_with_repeated_handles() {
    let sandbox = crate::sandbox();
    let cli = init_board_env(&sandbox, sandbox.root(), "requests", "team");
    let post = cli.expect_json([
        "board",
        "post",
        "ops",
        "Ready?",
        "--as",
        "alice",
        "--ask",
        "bob,carol",
        "--ask",
        "bob",
        "--offline",
    ]);
    let tid = post["id"].as_str().unwrap();
    assert_eq!(
        post["awaiting"].as_array().unwrap(),
        &[Json::from("bob"), Json::from("carol")]
    );
    let reply = cli.expect_json([
        "board",
        "reply",
        tid,
        "Review",
        "--as",
        "bob",
        "--ask",
        "dana,eli",
        "--offline",
    ]);
    assert_eq!(
        reply["await_added"].as_array().unwrap(),
        &[Json::from("dana"), Json::from("eli")]
    );
    let ask = cli.expect_json([
        "board",
        "ask",
        tid,
        "dana,bob",
        "bob",
        "--as",
        "alice",
        "--offline",
    ]);
    assert_eq!(
        ask["awaiting"].as_array().unwrap(),
        &[Json::from("bob"), Json::from("dana")]
    );
    for bad in ["bob,", ",carol", "bob,,carol", "bob,all", "bob,Alex"] {
        cli.run([
            "board",
            "post",
            "ops",
            "Bad",
            "--as",
            "alice",
            "--ask",
            bad,
            "--offline",
            "--json",
        ])
        .assert_exit(1)
        .assert_error_code("VALIDATION");
    }
    let read = cli.expect_json(["board", "read", "ops", "--local"]);
    assert_eq!(read["total"].as_i64(), Some(1));
}

#[test]
fn reason_options_are_saved_on_status_changes_and_retractions() {
    let sandbox = crate::sandbox();
    let cli = init_board_env(&sandbox, sandbox.root(), "reasons", "team");
    let post = cli.expect_json([
        "board",
        "post",
        "ops",
        "Review",
        "--as",
        "alice",
        "--offline",
    ]);
    let tid = post["id"].as_str().unwrap();
    cli.run([
        "board",
        "resolve",
        tid,
        "-r",
        &"x".repeat(1025),
        "--as",
        "alice",
        "--offline",
        "--json",
    ])
    .assert_exit(1)
    .assert_error_code("VALIDATION");
    for (command, flag, reason) in [
        ("resolve", "-r", "Shipped"),
        ("reopen", "--reason", "Needs more work"),
        ("archive", "-r", "Stale"),
        ("retract", "--reason", "Wrong channel"),
    ] {
        let changed = cli.expect_json([
            "board",
            command,
            tid,
            flag,
            reason,
            "--as",
            "alice",
            "--offline",
        ]);
        assert_eq!(changed["reason"].as_str(), Some(reason));
        let read = cli.expect_json(["board", "read", tid, "--local"]);
        let saved = if command == "retract" {
            &read["thread"]["messages"][0]["retract_reason"]
        } else {
            &read["thread"]["status_reason"]
        };
        assert_eq!(saved.as_str(), Some(reason));
    }
}

#[test]
fn board_post_supports_first_line_alone_file_stdin_and_rejects_invalid_inputs() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-post-inputs");
    let cli = init_board_env(&sandbox, &root, "post-board", "team");

    // Human `post` prints ONLY the bare thread ID on stdout (first_line_alone).
    let posted_human = cli.run([
        "board",
        "post",
        "alpha/decisions",
        "Ship v2?",
        "--as",
        "orch-alpha",
        "--kind",
        "approval",
        "--ask",
        "georg",
    ]);
    posted_human.assert_ok();
    let thread_id = posted_human.stdout.trim();
    assert!(
        thread_id.starts_with("msg-"),
        "stdout={}",
        posted_human.stdout
    );
    assert_eq!(posted_human.stdout.lines().count(), 1);

    // Relative `--file` resolves against caller cwd, and `--file -` reads stdin.
    std::fs::write(cli.work.join("note.md"), "Body from relative file\nline 2").unwrap();
    let from_file = cli.expect_json([
        "board", "post", "general", "--file", "note.md", "--as", "alice",
    ]);
    assert_eq!(from_file["publication"].as_str(), Some("confirmed"));
    let file_tid = from_file["id"].as_str().unwrap();

    let from_stdin = cli
        .cmd(["board", "post", "general", "--file", "-", "--as", "alice"])
        .stdin("Body from stdin pipe")
        .expect_json();
    assert_eq!(from_stdin["publication"].as_str(), Some("confirmed"));

    let read_back = cli.expect_json(["board", "read", file_tid]);
    assert_eq!(
        read_back["thread"]["messages"][0]["body"].as_str(),
        Some("Body from relative file\nline 2")
    );

    // TEXT and --file are mutually exclusive; missing both is USAGE; `--ask all` is VALIDATION.
    cli.run([
        "board", "post", "general", "inline", "--file", "note.md", "--as", "alice", "--json",
    ])
    .assert_exit(2)
    .assert_error_code("USAGE");
    cli.run(["board", "post", "general", "--as", "alice", "--json"])
        .assert_exit(2)
        .assert_error_code("USAGE");
    cli.run([
        "board", "post", "general", "hi", "--ask", "all", "--as", "alice", "--json",
    ])
    .assert_exit(1)
    .assert_error_code("VALIDATION");

    // Bodies exceeding 64 KiB are rejected before appending.
    let huge = "x".repeat(65 * 1024);
    std::fs::write(cli.work.join("huge.txt"), &huge).unwrap();
    cli.run([
        "board", "post", "general", "--file", "huge.txt", "--as", "alice", "--json",
    ])
    .assert_exit(1)
    .assert_error_code("VALIDATION");
}

#[test]
fn board_co_approver_workflow_and_reply_await_modes_work_end_to_end() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-co-approver");
    let cli = init_board_env(&sandbox, &root, "approvals", "team");

    // 1. orch-alpha opens an approval awaiting both anna and georg.
    let opened = cli.expect_json([
        "board",
        "post",
        "release",
        "Approve deploy?",
        "--kind",
        "approval",
        "--ask",
        "anna",
        "--ask",
        "georg",
        "--as",
        "orch-alpha",
    ]);
    let tid = opened["id"].as_str().unwrap().to_owned();

    // Both anna and georg see it in `pending` / `queue`; orch-alpha sees nothing yet.
    assert_pending_count(&cli, "anna", 1);
    assert_pending_count(&cli, "georg", 1);
    assert_pending_count(&cli, "orch-alpha", 0);

    // 2. anna replies (human stdout prints bare m-... ID) -> anna clears, georg stays, orch-alpha still deferred!
    let anna_reply = cli.run([
        "board",
        "reply",
        tid.as_str(),
        "LGTM from Anna",
        "--to",
        tid.as_str(),
        "--as",
        "anna",
    ]);
    anna_reply.assert_ok();
    let anna_mid = anna_reply.stdout.trim().to_owned();
    assert!(anna_mid.starts_with("m-"), "stdout={}", anna_reply.stdout);
    assert_eq!(anna_reply.stdout.lines().count(), 1);

    assert_pending_count(&cli, "anna", 0);
    assert_pending_count(&cli, "georg", 1);
    assert_pending_count(&cli, "orch-alpha", 0);

    // 3. georg replies with `--to <anna_mid>` -> georg clears AND orch-alpha receives auto-return!
    let georg_reply = cli.expect_json([
        "board",
        "reply",
        tid.as_str(),
        "Approved too",
        "--to",
        anna_mid.as_str(),
        "--as",
        "georg",
    ]);
    assert_eq!(georg_reply["reply_to"].as_str(), Some(anna_mid.as_str()));
    assert_pending_count(&cli, "georg", 0);
    assert_pending_count(&cli, "orch-alpha", 1);

    // 4. orch-alpha replies -> auto-return clears without bouncing back to anna or georg!
    let orch_reply = cli.expect_json([
        "board",
        "reply",
        tid.as_str(),
        "Deploying now",
        "--as",
        "orch-alpha",
    ]);
    assert_eq!(orch_reply["await_answered"][0].as_str(), Some("auto"));
    assert_pending_count(&cli, "orch-alpha", 0);
    assert_pending_count(&cli, "anna", 0);
    assert_pending_count(&cli, "georg", 0);

    // 5. Verify additive `--ask`, `--keep-awaiting`, and `--clear-awaiting`.
    verify_reply_await_override_modes(&cli, &tid);
}

fn verify_reply_await_override_modes(cli: &BoardCli<'_>, tid: &str) {
    cli.expect_json([
        "board",
        "reply",
        tid,
        "Looping in carol",
        "--ask",
        "carol",
        "--as",
        "orch-alpha",
    ]);
    assert_pending_count(cli, "carol", 1);

    cli.expect_json([
        "board",
        "reply",
        tid,
        "Note while keeping",
        "--keep-awaiting",
        "--as",
        "carol",
    ]);
    assert_pending_count(cli, "carol", 1);

    cli.expect_json([
        "board",
        "reply",
        tid,
        "Clearing all",
        "--clear-awaiting",
        "--as",
        "alice",
    ]);
    assert_pending_count(cli, "carol", 0);
}

#[track_caller]
fn assert_pending_count(cli: &BoardCli<'_>, handle: &str, expected: i64) {
    let doc = cli.expect_json(["board", "pending", "--as", handle]);
    assert_eq!(
        doc["count"].as_i64(),
        Some(expected),
        "handle={handle} {doc:?}"
    );
}

#[test]
fn board_ask_escalate_status_transitions_retract_and_retracted_root_refusals() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-lifecycle");
    let cli = init_board_env(&sandbox, &root, "life-board", "team");

    let opened = cli.expect_json(["board", "post", "ops", "Initial status", "--as", "alice"]);
    let tid = opened["id"].as_str().unwrap().to_owned();

    verify_ask_and_escalate(&cli, &tid);

    // `resolve` clears awaiting tags; post-resolve `ask` can be cleared by another `resolve`!
    let resolved = cli.expect_json(["board", "resolve", tid.as_str(), "done", "--as", "alice"]);
    assert_eq!(resolved["changed"], Json::Bool(true));
    assert_pending_count(&cli, "bob", 0);

    let noop_resolve = cli.expect_json(["board", "resolve", tid.as_str(), "--as", "alice"]);
    assert_eq!(noop_resolve["changed"], Json::Bool(false));

    cli.expect_json(["board", "ask", tid.as_str(), "bob", "--as", "alice"]);
    assert_pending_count(&cli, "bob", 1);

    let clear_resolve = cli.expect_json([
        "board",
        "resolve",
        tid.as_str(),
        "clear ask",
        "--as",
        "alice",
    ]);
    assert_eq!(clear_resolve["changed"], Json::Bool(true));
    assert_pending_count(&cli, "bob", 0);

    let reopened = cli.expect_json(["board", "reopen", tid.as_str(), "--as", "alice"]);
    assert_eq!(reopened["status"].as_str(), Some("open"));

    let archived = cli.expect_json(["board", "archive", tid.as_str(), "old", "--as", "alice"]);
    assert_eq!(archived["status"].as_str(), Some("archived"));

    verify_retract_and_refusals(&cli, &tid);
}

fn verify_ask_and_escalate(cli: &BoardCli<'_>, tid: &str) {
    let asked = cli.expect_json(["board", "ask", tid, "bob", "carol", "--as", "alice"]);
    assert_eq!(asked["cleared"], Json::Bool(false));
    assert_pending_count(cli, "bob", 1);

    let cleared = cli.expect_json(["board", "ask", tid, "--clear", "--as", "alice"]);
    assert_eq!(cleared["cleared"], Json::Bool(true));
    assert_pending_count(cli, "bob", 0);
    assert_pending_count(cli, "carol", 0);

    cli.run([
        "board", "ask", tid, "bob", "--clear", "--as", "alice", "--json",
    ])
    .assert_exit(2)
    .assert_error_code("USAGE");

    cli.expect_json(["board", "ask", tid, "bob", "--as", "alice"]);
    assert_pending_count(cli, "bob", 1);

    let escalated = cli.expect_json(["board", "escalate", tid, "--as", "alice"]);
    assert_eq!(escalated["kind"].as_str(), Some("blocker"));

    cli.run([
        "board", "escalate", tid, "--kind", "   ", "--as", "alice", "--json",
    ])
    .assert_exit(1)
    .assert_error_code("VALIDATION");
}

fn verify_retract_and_refusals(cli: &BoardCli<'_>, tid: &str) {
    // Courtesy authorship guard: bob cannot retract alice's root without `--force`.
    cli.run(["board", "retract", tid, "--as", "bob", "--json"])
        .assert_exit(1)
        .assert_error_code("VALIDATION");

    let retracted = cli.expect_json(["board", "retract", tid, "mistake", "--force", "--as", "bob"]);
    assert_eq!(retracted["is_root"], Json::Bool(true));
    assert_eq!(retracted["retracted"], Json::Bool(true));

    // Retracted root refuses reply, ask, escalate, resolve, reopen, and archive!
    for args in [
        &["board", "reply", tid, "nope", "--as", "alice", "--json"][..],
        &["board", "ask", tid, "bob", "--as", "alice", "--json"][..],
        &["board", "escalate", tid, "--as", "alice", "--json"][..],
        &["board", "resolve", tid, "--as", "alice", "--json"][..],
        &["board", "reopen", tid, "--as", "alice", "--json"][..],
        &["board", "archive", tid, "--as", "alice", "--json"][..],
    ] {
        cli.run(args.iter().copied())
            .assert_exit(1)
            .assert_error_code("VALIDATION");
    }

    // `--undo` restores the root so replying works again, and retracting a reply by m-... works.
    let restored = cli.expect_json(["board", "retract", tid, "--undo", "--as", "alice"]);
    assert_eq!(restored["retracted"], Json::Bool(false));

    let rep = cli.expect_json(["board", "reply", tid, "after undo", "--as", "bob"]);
    let mid = rep["id"].as_str().unwrap();
    let ret_reply = cli.expect_json(["board", "retract", mid, "--as", "bob"]);
    assert_eq!(ret_reply["is_root"], Json::Bool(false));
    assert_eq!(ret_reply["retracted"], Json::Bool(true));
}

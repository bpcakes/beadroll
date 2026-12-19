mod hardening;
mod publication;

use std::path::{Path, PathBuf};

use beadroll_test_support::{Json, Sandbox, path_text};

use super::board_fixture::make_bare_remote;

pub(super) fn init_board_env(
    sandbox: &Sandbox,
    root: &Path,
    name: &str,
    alias: &str,
) -> (PathBuf, PathBuf, PathBuf) {
    let work = root.join("work");
    let home = root.join("home");
    let remote = make_bare_remote(root, &format!("{name}.git"));
    std::fs::create_dir_all(&work).unwrap();
    let remote_str = path_text(&remote);
    sandbox
        .cmd(["board", "init", "--remote", remote_str, "--alias", alias])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    (work, home, remote)
}

#[test]
fn board_post_supports_first_line_alone_file_stdin_and_rejects_invalid_inputs() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-post-inputs");
    let (work, home, _remote) = init_board_env(&sandbox, &root, "post-board", "team");

    // Human `post` prints ONLY the bare thread ID on stdout (first_line_alone).
    let posted_human = sandbox
        .cmd([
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
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .run();
    posted_human.assert_ok();
    let thread_id = posted_human.stdout.trim();
    assert!(
        thread_id.starts_with("msg-"),
        "stdout={}",
        posted_human.stdout
    );
    assert_eq!(posted_human.stdout.lines().count(), 1);

    // Relative `--file` resolves against caller cwd, and `--file -` reads stdin.
    std::fs::write(work.join("note.md"), "Body from relative file\nline 2").unwrap();
    let from_file = sandbox
        .cmd([
            "board", "post", "general", "--file", "note.md", "--as", "alice",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(from_file["publication"].as_str(), Some("confirmed"));
    let file_tid = from_file["id"].as_str().unwrap();

    let from_stdin = sandbox
        .cmd(["board", "post", "general", "--file", "-", "--as", "alice"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .stdin("Body from stdin pipe")
        .expect_json();
    assert_eq!(from_stdin["publication"].as_str(), Some("confirmed"));

    let read_back = sandbox
        .cmd(["board", "read", file_tid])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(
        read_back["thread"]["messages"][0]["body"].as_str(),
        Some("Body from relative file\nline 2")
    );

    // TEXT and --file are mutually exclusive; missing both is USAGE; `--ask all` is VALIDATION.
    sandbox
        .cmd([
            "board", "post", "general", "inline", "--file", "note.md", "--as", "alice", "--json",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .run()
        .assert_exit(2)
        .assert_error_code("USAGE");
    sandbox
        .cmd(["board", "post", "general", "--as", "alice", "--json"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .run()
        .assert_exit(2)
        .assert_error_code("USAGE");
    sandbox
        .cmd([
            "board", "post", "general", "hi", "--ask", "all", "--as", "alice", "--json",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .run()
        .assert_exit(1)
        .assert_error_code("VALIDATION");

    // Bodies exceeding 64 KiB are rejected before appending.
    let huge = "x".repeat(65 * 1024);
    std::fs::write(work.join("huge.txt"), &huge).unwrap();
    sandbox
        .cmd([
            "board", "post", "general", "--file", "huge.txt", "--as", "alice", "--json",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .run()
        .assert_exit(1)
        .assert_error_code("VALIDATION");
}

#[test]
fn board_co_approver_workflow_and_reply_await_modes_work_end_to_end() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-co-approver");
    let (work, home, _remote) = init_board_env(&sandbox, &root, "approvals", "team");

    // 1. orch-alpha opens an approval awaiting both anna and georg.
    let opened = sandbox
        .cmd([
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
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    let tid = opened["id"].as_str().unwrap().to_owned();

    // Both anna and georg see it in `pending` / `queue`; orch-alpha sees nothing yet.
    assert_pending_count(&sandbox, &work, &home, "anna", 1);
    assert_pending_count(&sandbox, &work, &home, "georg", 1);
    assert_pending_count(&sandbox, &work, &home, "orch-alpha", 0);

    // 2. anna replies (human stdout prints bare m-... ID) -> anna clears, georg stays, orch-alpha still deferred!
    let anna_reply = sandbox
        .cmd([
            "board",
            "reply",
            tid.as_str(),
            "LGTM from Anna",
            "--to",
            tid.as_str(),
            "--as",
            "anna",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .run();
    anna_reply.assert_ok();
    let anna_mid = anna_reply.stdout.trim().to_owned();
    assert!(anna_mid.starts_with("m-"), "stdout={}", anna_reply.stdout);
    assert_eq!(anna_reply.stdout.lines().count(), 1);

    assert_pending_count(&sandbox, &work, &home, "anna", 0);
    assert_pending_count(&sandbox, &work, &home, "georg", 1);
    assert_pending_count(&sandbox, &work, &home, "orch-alpha", 0);

    // 3. georg replies with `--to <anna_mid>` -> georg clears AND orch-alpha receives auto-return!
    let georg_reply = sandbox
        .cmd([
            "board",
            "reply",
            tid.as_str(),
            "Approved too",
            "--to",
            anna_mid.as_str(),
            "--as",
            "georg",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(georg_reply["reply_to"].as_str(), Some(anna_mid.as_str()));
    assert_pending_count(&sandbox, &work, &home, "georg", 0);
    assert_pending_count(&sandbox, &work, &home, "orch-alpha", 1);

    // 4. orch-alpha replies -> auto-return clears without bouncing back to anna or georg!
    let orch_reply = sandbox
        .cmd([
            "board",
            "reply",
            tid.as_str(),
            "Deploying now",
            "--as",
            "orch-alpha",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(orch_reply["await_answered"][0].as_str(), Some("auto"));
    assert_pending_count(&sandbox, &work, &home, "orch-alpha", 0);
    assert_pending_count(&sandbox, &work, &home, "anna", 0);
    assert_pending_count(&sandbox, &work, &home, "georg", 0);

    // 5. Verify additive `--ask`, `--keep-awaiting`, and `--clear-awaiting`.
    verify_reply_await_override_modes(&sandbox, &work, &home, &tid);
}

fn verify_reply_await_override_modes(sandbox: &Sandbox, work: &Path, home: &Path, tid: &str) {
    sandbox
        .cmd([
            "board",
            "reply",
            tid,
            "Looping in carol",
            "--ask",
            "carol",
            "--as",
            "orch-alpha",
        ])
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json();
    assert_pending_count(sandbox, work, home, "carol", 1);

    sandbox
        .cmd([
            "board",
            "reply",
            tid,
            "Note while keeping",
            "--keep-awaiting",
            "--as",
            "carol",
        ])
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json();
    assert_pending_count(sandbox, work, home, "carol", 1);

    sandbox
        .cmd([
            "board",
            "reply",
            tid,
            "Clearing all",
            "--clear-awaiting",
            "--as",
            "alice",
        ])
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json();
    assert_pending_count(sandbox, work, home, "carol", 0);
}

fn assert_pending_count(sandbox: &Sandbox, work: &Path, home: &Path, handle: &str, expected: i64) {
    let doc = sandbox
        .cmd(["board", "pending", "--as", handle])
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json();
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
    let (work, home, _remote) = init_board_env(&sandbox, &root, "life-board", "team");

    let opened = sandbox
        .cmd(["board", "post", "ops", "Initial status", "--as", "alice"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    let tid = opened["id"].as_str().unwrap().to_owned();

    verify_ask_and_escalate(&sandbox, &work, &home, &tid);

    // `resolve` clears awaiting tags; post-resolve `ask` can be cleared by another `resolve`!
    let resolved = sandbox
        .cmd(["board", "resolve", tid.as_str(), "done", "--as", "alice"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(resolved["changed"], Json::Bool(true));
    assert_pending_count(&sandbox, &work, &home, "bob", 0);

    let noop_resolve = sandbox
        .cmd(["board", "resolve", tid.as_str(), "--as", "alice"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(noop_resolve["changed"], Json::Bool(false));

    sandbox
        .cmd(["board", "ask", tid.as_str(), "bob", "--as", "alice"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_pending_count(&sandbox, &work, &home, "bob", 1);

    let clear_resolve = sandbox
        .cmd([
            "board",
            "resolve",
            tid.as_str(),
            "clear ask",
            "--as",
            "alice",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(clear_resolve["changed"], Json::Bool(true));
    assert_pending_count(&sandbox, &work, &home, "bob", 0);

    let reopened = sandbox
        .cmd(["board", "reopen", tid.as_str(), "--as", "alice"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(reopened["status"].as_str(), Some("open"));

    let archived = sandbox
        .cmd(["board", "archive", tid.as_str(), "old", "--as", "alice"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(archived["status"].as_str(), Some("archived"));

    verify_retract_and_refusals(&sandbox, &work, &home, &tid);
}

fn verify_ask_and_escalate(sandbox: &Sandbox, work: &Path, home: &Path, tid: &str) {
    let asked = sandbox
        .cmd(["board", "ask", tid, "bob", "carol", "--as", "alice"])
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json();
    assert_eq!(asked["cleared"], Json::Bool(false));
    assert_pending_count(sandbox, work, home, "bob", 1);

    let cleared = sandbox
        .cmd(["board", "ask", tid, "--clear", "--as", "alice"])
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json();
    assert_eq!(cleared["cleared"], Json::Bool(true));
    assert_pending_count(sandbox, work, home, "bob", 0);
    assert_pending_count(sandbox, work, home, "carol", 0);

    sandbox
        .cmd([
            "board", "ask", tid, "bob", "--clear", "--as", "alice", "--json",
        ])
        .cwd(work)
        .env("BEAD_HOME", home)
        .run()
        .assert_exit(2)
        .assert_error_code("USAGE");

    sandbox
        .cmd(["board", "ask", tid, "bob", "--as", "alice"])
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json();
    assert_pending_count(sandbox, work, home, "bob", 1);

    let escalated = sandbox
        .cmd(["board", "escalate", tid, "--as", "alice"])
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json();
    assert_eq!(escalated["kind"].as_str(), Some("blocker"));

    sandbox
        .cmd([
            "board", "escalate", tid, "--kind", "   ", "--as", "alice", "--json",
        ])
        .cwd(work)
        .env("BEAD_HOME", home)
        .run()
        .assert_exit(1)
        .assert_error_code("VALIDATION");
}

fn verify_retract_and_refusals(sandbox: &Sandbox, work: &Path, home: &Path, tid: &str) {
    // Courtesy authorship guard: bob cannot retract alice's root without `--force`.
    sandbox
        .cmd(["board", "retract", tid, "--as", "bob", "--json"])
        .cwd(work)
        .env("BEAD_HOME", home)
        .run()
        .assert_exit(1)
        .assert_error_code("VALIDATION");

    let retracted = sandbox
        .cmd(["board", "retract", tid, "mistake", "--force", "--as", "bob"])
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json();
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
        sandbox
            .cmd(args.iter().copied())
            .cwd(work)
            .env("BEAD_HOME", home)
            .run()
            .assert_exit(1)
            .assert_error_code("VALIDATION");
    }

    // `--undo` restores the root so replying works again, and retracting a reply by m-... works.
    let restored = sandbox
        .cmd(["board", "retract", tid, "--undo", "--as", "alice"])
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json();
    assert_eq!(restored["retracted"], Json::Bool(false));

    let rep = sandbox
        .cmd(["board", "reply", tid, "after undo", "--as", "bob"])
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json();
    let mid = rep["id"].as_str().unwrap();
    let ret_reply = sandbox
        .cmd(["board", "retract", mid, "--as", "bob"])
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json();
    assert_eq!(ret_reply["is_root"], Json::Bool(false));
    assert_eq!(ret_reply["retracted"], Json::Bool(true));
}

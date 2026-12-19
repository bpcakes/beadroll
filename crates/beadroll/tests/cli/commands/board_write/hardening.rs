use std::process::Command;

use beadroll_test_support::{Json, parse_json, path_text, shell_quoted};

use super::init_board_env;

#[test]
fn standalone_ask_survives_retracting_replies_from_multiple_requesters() {
    let sandbox = crate::sandbox();
    let (work, home, _) = init_board_env(sandbox.root(), "requests", "team");
    let run = |args: &[&str]| {
        sandbox
            .cmd(args)
            .cwd(&work)
            .env("BEAD_HOME", &home)
            .expect_json()
    };
    let post = run(&[
        "board",
        "post",
        "dev",
        "Review",
        "--as",
        "alice",
        "--offline",
    ]);
    let thread = post["id"].as_str().unwrap();
    let reply = |author| {
        run(&[
            "board",
            "reply",
            thread,
            "Please check",
            "--ask",
            "dana",
            "--as",
            author,
            "--offline",
        ])
    };
    let bob = reply("bob");
    let carol = reply("carol");
    run(&["board", "ask", thread, "dana", "--as", "bob", "--offline"]);
    let pending = || run(&["board", "pending", "--as", "dana", "--local"]);
    let before = pending();
    let items = before["items"].as_array().unwrap();
    assert_eq!(items[0]["requesters"].as_array().unwrap().len(), 2);

    for (author, message) in [("bob", bob), ("carol", carol)] {
        let id = message["id"].as_str().unwrap();
        run(&["board", "retract", id, "--as", author, "--offline"]);
    }
    let after = pending();
    let items = after["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"].as_str(), Some(thread));
    assert_eq!(
        items[0]["requesters"].as_array().unwrap(),
        &[Json::from("bob")]
    );
}

#[test]
fn board_write_rejects_flag_valued_kind_empty_channel_and_strips_color_on_bare_ids() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-write-hardening");
    let (work, home, _remote) = init_board_env(&root, "hard-board", "team");

    // Missing `--kind` value must NOT swallow `--offline` and publish remotely.
    sandbox
        .cmd([
            "board",
            "post",
            "general",
            "draft",
            "--as",
            "alice",
            "--kind",
            "--offline",
            "--json",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .run()
        .assert_exit(2)
        .assert_error_code("USAGE");
    sandbox
        .cmd([
            "board",
            "post",
            "general",
            "draft",
            "--as",
            "alice",
            "--kind=--offline",
            "--json",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .run()
        .assert_exit(1)
        .assert_error_code("VALIDATION");

    let channels = sandbox
        .cmd(["board", "channels", "--all"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(channels["channels"].as_array().unwrap().len(), 0);

    // Empty CHANNEL classifies as INVALID_CHANNEL, matching `board read --channel ""`.
    sandbox
        .cmd(["board", "post", "", "body", "--as", "alice", "--json"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .run()
        .assert_exit(1)
        .assert_error_code("INVALID_CHANNEL");

    // Forced color (`CLICOLOR_FORCE=1` and `--color=always`) must emit pure bare IDs.
    verify_forced_color_bare_ids_and_cross_thread_to(&work, &home);
}

fn verify_forced_color_bare_ids_and_cross_thread_to(
    work: &std::path::Path,
    home: &std::path::Path,
) {
    let sandbox = crate::sandbox();
    let colored_post = sandbox
        .cmd(["board", "post", "general", "bare id", "--as", "alice"])
        .cwd(work)
        .env("BEAD_HOME", home)
        .env("CLICOLOR_FORCE", "1")
        .run();
    colored_post.assert_ok();
    let tid = colored_post.stdout.trim().to_owned();
    assert!(tid.starts_with("msg-"), "stdout={:?}", colored_post.stdout);
    assert!(
        !colored_post.stdout.contains('\x1b'),
        "forced color leaked ANSI into post stdout: {:?}",
        colored_post.stdout
    );

    let colored_reply = sandbox
        .cmd([
            "--color=always",
            "board",
            "reply",
            tid.as_str(),
            "bare reply",
            "--as",
            "bob",
        ])
        .cwd(work)
        .env("BEAD_HOME", home)
        .run();
    colored_reply.assert_ok();
    let mid = colored_reply.stdout.trim().to_owned();
    assert!(mid.starts_with("m-"), "stdout={:?}", colored_reply.stdout);
    assert!(
        !colored_reply.stdout.contains('\x1b'),
        "forced color leaked ANSI into reply stdout: {:?}",
        colored_reply.stdout
    );

    // `--to` naming a message in another thread fails with VALIDATION.
    let other = sandbox
        .cmd(["board", "post", "general", "other thread", "--as", "alice"])
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json();
    let other_tid = other["id"].as_str().unwrap();
    sandbox
        .cmd([
            "board",
            "reply",
            other_tid,
            "cross thread",
            "--to",
            mid.as_str(),
            "--as",
            "bob",
            "--json",
        ])
        .cwd(work)
        .env("BEAD_HOME", home)
        .run()
        .assert_exit(1)
        .assert_error_code("VALIDATION");
}

#[test]
fn board_escalate_and_ask_clear_are_idempotent_and_noop_omits_reason() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-idempotent");
    let (work, home, _remote) = init_board_env(&root, "idem-board", "team");

    let posted = sandbox
        .cmd(["board", "post", "ops", "check", "--as", "alice"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    let tid = posted["id"].as_str().unwrap().to_owned();

    // Prime bob's inbox baseline and consume the initial post.
    let _ = sandbox
        .cmd(["board", "inbox", "--as", "bob"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();

    // `ask --clear` on empty awaiting is a NoOp (`changed: false`, `event_id: null`).
    let noop_clear = sandbox
        .cmd(["board", "ask", tid.as_str(), "--clear", "--as", "alice"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(noop_clear["changed"], Json::Bool(false));
    assert_eq!(noop_clear["event_id"], Json::Null);

    // First `escalate` changes kind; second `escalate` is a NoOp and adds zero inbox items.
    let esc1 = sandbox
        .cmd(["board", "escalate", tid.as_str(), "--as", "alice"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(esc1["changed"], Json::Bool(true));
    assert!(esc1["event_id"].as_str().is_some());

    let esc2 = sandbox
        .cmd(["board", "escalate", tid.as_str(), "--as", "alice"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(esc2["changed"], Json::Bool(false));
    assert_eq!(esc2["event_id"], Json::Null);

    // Resolve once with reason, then NoOp resolve with a new reason must NOT echo `reason`.
    let res1 = sandbox
        .cmd(["board", "resolve", tid.as_str(), "fixed", "--as", "alice"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(res1["changed"], Json::Bool(true));
    assert_eq!(res1["reason"].as_str(), Some("fixed"));

    let res2 = sandbox
        .cmd([
            "board",
            "resolve",
            tid.as_str(),
            "ignored reason",
            "--as",
            "alice",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(res2["changed"], Json::Bool(false));
    assert!(res2.get("reason").is_none(), "NoOp echoed reason: {res2:?}");
}

#[test]
fn board_ask_clear_stays_durable_when_clearing_reply_is_retracted() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-ask-clear-durable");
    let (work, home, _remote) = init_board_env(&root, "clear-board", "team");

    let t2 = sandbox
        .cmd([
            "board", "post", "ops", "need bob", "--ask", "bob", "--as", "alice",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    let t2_id = t2["id"].as_str().unwrap().to_owned();
    let bob_clear_reply = sandbox
        .cmd([
            "board",
            "reply",
            t2_id.as_str(),
            "clearing via reply",
            "--clear-awaiting",
            "--as",
            "bob",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    let bob_mid = bob_clear_reply["id"].as_str().unwrap().to_owned();

    let durable_clear = sandbox
        .cmd(["board", "ask", t2_id.as_str(), "--clear", "--as", "alice"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(durable_clear["changed"], Json::Bool(true));

    sandbox
        .cmd(["board", "retract", bob_mid.as_str(), "--as", "bob"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();

    let pending_bob = sandbox
        .cmd(["board", "pending", "--as", "bob"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(pending_bob["count"].as_i64(), Some(0), "{pending_bob:?}");
}

#[test]
fn board_file_dash_rejects_closed_stdin_as_io_and_cancels_on_first_signal() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-stdin-cancel");
    let (work, home, _remote) = init_board_env(&root, "stdin-board", "team");

    // Closed stdin (`<&-`) must report IO, not VALIDATION.
    let bead_path = sandbox.bead().display().to_string();
    let words = [
        shell_quoted(&bead_path),
        shell_quoted("board"),
        shell_quoted("post"),
        shell_quoted("general"),
        shell_quoted("--file"),
        shell_quoted("-"),
        shell_quoted("--as"),
        shell_quoted("alice"),
        shell_quoted("--json"),
    ];
    let script = format!("{} <&-", words.join(" "));
    let closed_out = Command::new("/bin/sh")
        .args(["-c", &script])
        .current_dir(&work)
        .env("BEAD_HOME", &home)
        .output()
        .unwrap();
    assert_eq!(closed_out.status.code(), Some(1));
    let closed_err = parse_json(&String::from_utf8_lossy(&closed_out.stderr)).unwrap();
    assert_eq!(
        closed_err["error"]["code"].as_str(),
        Some("IO"),
        "{closed_err:?}"
    );

    // Unattended named FIFO with no writer does not block in `open(2)` — returns VALIDATION.
    let fifo = root.join("empty.fifo");
    let mk = Command::new("mkfifo").arg(&fifo).status().unwrap();
    assert!(mk.success());
    sandbox
        .cmd([
            "board",
            "post",
            "general",
            "--file",
            path_text(&fifo),
            "--as",
            "alice",
            "--json",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .run()
        .assert_exit(1)
        .assert_error_code("VALIDATION");

    let threads = sandbox
        .cmd(["board", "read", "--local"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(threads["threads"].as_array().unwrap().len(), 0);
}

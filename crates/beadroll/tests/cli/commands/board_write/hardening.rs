use std::io::Write as _;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::time::Duration;

use beadroll_test_support::{Json, exited_within, parse_json, path_text, wait_until};
use rustix::io::ioctl_fionread;
use rustix::process::{Signal, kill_process};

use super::super::board_fixture::{BoardCli, ReapOnDrop};
use super::init_board_env;

#[test]
fn standalone_ask_survives_retracting_replies_from_multiple_requesters() {
    let sandbox = crate::sandbox();
    let cli = init_board_env(&sandbox, sandbox.root(), "requests", "team");
    let post = cli.expect_json([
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
        cli.expect_json([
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
    cli.expect_json(["board", "ask", thread, "dana", "--as", "bob", "--offline"]);
    let pending = || cli.expect_json(["board", "pending", "--as", "dana", "--local"]);
    let before = pending();
    let items = before["items"].as_array().unwrap();
    assert_eq!(items[0]["requesters"].as_array().unwrap().len(), 2);

    for (author, message) in [("bob", bob), ("carol", carol)] {
        let id = message["id"].as_str().unwrap();
        cli.expect_json(["board", "retract", id, "--as", author, "--offline"]);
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
    let cli = init_board_env(&sandbox, &root, "hard-board", "team");

    // Missing `--kind` value must NOT swallow `--offline` and publish remotely.
    cli.run([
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
    .assert_exit(2)
    .assert_error_code("USAGE");
    cli.run([
        "board",
        "post",
        "general",
        "draft",
        "--as",
        "alice",
        "--kind=--offline",
        "--json",
    ])
    .assert_exit(1)
    .assert_error_code("VALIDATION");

    let channels = cli.expect_json(["board", "channels", "--all"]);
    assert_eq!(channels["channels"].as_array().unwrap().len(), 0);

    // Empty CHANNEL classifies as INVALID_CHANNEL, matching `board read --channel ""`.
    cli.run(["board", "post", "", "body", "--as", "alice", "--json"])
        .assert_exit(1)
        .assert_error_code("INVALID_CHANNEL");

    // Forced color (`CLICOLOR_FORCE=1` and `--color=always`) must emit pure bare IDs.
    verify_forced_color_bare_ids_and_cross_thread_to(&cli);
}

fn verify_forced_color_bare_ids_and_cross_thread_to(cli: &BoardCli<'_>) {
    let colored_post = cli
        .cmd(["board", "post", "general", "bare id", "--as", "alice"])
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

    let colored_reply = cli.run([
        "--color=always",
        "board",
        "reply",
        tid.as_str(),
        "bare reply",
        "--as",
        "bob",
    ]);
    colored_reply.assert_ok();
    let mid = colored_reply.stdout.trim().to_owned();
    assert!(mid.starts_with("m-"), "stdout={:?}", colored_reply.stdout);
    assert!(
        !colored_reply.stdout.contains('\x1b'),
        "forced color leaked ANSI into reply stdout: {:?}",
        colored_reply.stdout
    );

    // `--to` naming a message in another thread fails with VALIDATION.
    let other = cli.expect_json(["board", "post", "general", "other thread", "--as", "alice"]);
    let other_tid = other["id"].as_str().unwrap();
    cli.run([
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
    .assert_exit(1)
    .assert_error_code("VALIDATION");
}

#[test]
fn unchanged_write_results_stay_legible_with_color_enabled() {
    let sandbox = crate::sandbox();
    let cli = init_board_env(&sandbox, sandbox.root(), "unchanged", "team");
    let post = cli.expect_json([
        "board",
        "post",
        "ops",
        "Ready",
        "--as",
        "alice",
        "--offline",
    ]);
    let thread = post["id"].as_str().unwrap();
    let assert_plain = |args: &[&str], message: &str| {
        let run = cli.run(["board"].into_iter().chain(args.iter().copied()).chain([
            "--as",
            "alice",
            "--offline",
            "--color",
            "always",
        ]));
        assert!(run.assert_ok().stdout.contains(message), "{}", run.stdout);
        assert!(!run.stdout.contains("\x1b[2m"), "{}", run.stdout);
    };
    assert_plain(&["ask", thread, "--clear"], "has no awaiting handles");
    cli.expect_json(["board", "escalate", thread, "--as", "alice", "--offline"]);
    assert_plain(&["escalate", thread], "is already");
    cli.expect_json(["board", "resolve", thread, "--as", "alice", "--offline"]);
    assert_plain(&["resolve", thread], "is already resolved");
    assert_plain(&["retract", thread, "--undo"], "is already active");
    cli.expect_json(["board", "retract", thread, "--as", "alice", "--offline"]);
    assert_plain(&["retract", thread], "is already retracted");
}

#[test]
fn board_escalate_and_ask_clear_are_idempotent_and_noop_omits_reason() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-idempotent");
    let cli = init_board_env(&sandbox, &root, "idem-board", "team");

    let posted = cli.expect_json(["board", "post", "ops", "check", "--as", "alice"]);
    let tid = posted["id"].as_str().unwrap().to_owned();

    // Prime bob's inbox baseline and consume the initial post.
    let _ = cli.expect_json(["board", "inbox", "--as", "bob"]);

    // `ask --clear` on empty awaiting is a NoOp (`changed: false`, `event_id: null`).
    let noop_clear = cli.expect_json(["board", "ask", tid.as_str(), "--clear", "--as", "alice"]);
    assert_eq!(noop_clear["changed"], Json::Bool(false));
    assert_eq!(noop_clear["event_id"], Json::Null);

    // First `escalate` changes kind; second `escalate` is a NoOp and adds zero inbox items.
    let esc1 = cli.expect_json(["board", "escalate", tid.as_str(), "--as", "alice"]);
    assert_eq!(esc1["changed"], Json::Bool(true));
    assert!(esc1["event_id"].as_str().is_some());

    let esc2 = cli.expect_json(["board", "escalate", tid.as_str(), "--as", "alice"]);
    assert_eq!(esc2["changed"], Json::Bool(false));
    assert_eq!(esc2["event_id"], Json::Null);

    // Resolve once with reason, then NoOp resolve with a new reason must NOT echo `reason`.
    let res1 = cli.expect_json(["board", "resolve", tid.as_str(), "fixed", "--as", "alice"]);
    assert_eq!(res1["changed"], Json::Bool(true));
    assert_eq!(res1["reason"].as_str(), Some("fixed"));

    let res2 = cli.expect_json([
        "board",
        "resolve",
        tid.as_str(),
        "ignored reason",
        "--as",
        "alice",
    ]);
    assert_eq!(res2["changed"], Json::Bool(false));
    assert!(res2.get("reason").is_none(), "NoOp echoed reason: {res2:?}");
}

#[test]
fn board_ask_clear_stays_durable_when_clearing_reply_is_retracted() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-ask-clear-durable");
    let cli = init_board_env(&sandbox, &root, "clear-board", "team");

    let t2 = cli.expect_json([
        "board", "post", "ops", "need bob", "--ask", "bob", "--as", "alice",
    ]);
    let t2_id = t2["id"].as_str().unwrap().to_owned();
    let bob_clear_reply = cli.expect_json([
        "board",
        "reply",
        t2_id.as_str(),
        "clearing via reply",
        "--clear-awaiting",
        "--as",
        "bob",
    ]);
    let bob_mid = bob_clear_reply["id"].as_str().unwrap().to_owned();

    let durable_clear =
        cli.expect_json(["board", "ask", t2_id.as_str(), "--clear", "--as", "alice"]);
    assert_eq!(durable_clear["changed"], Json::Bool(true));

    cli.expect_json(["board", "retract", bob_mid.as_str(), "--as", "bob"]);

    let pending_bob = cli.expect_json(["board", "pending", "--as", "bob"]);
    assert_eq!(pending_bob["count"].as_i64(), Some(0), "{pending_bob:?}");
}

const POST_STDIN: [&str; 8] = [
    "board", "post", "general", "--file", "-", "--as", "alice", "--json",
];

#[test]
fn board_post_rejects_closed_stdin_as_io_and_empty_fifo_as_validation() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-stdin-cancel");
    let cli = init_board_env(&sandbox, &root, "stdin-board", "team");

    // Closed stdin (`<&-`) must report IO, not VALIDATION.
    let closed_out = Command::new("/bin/sh")
        .args(["-c", r#"exec "$@" <&-"#, "sh"])
        .arg(sandbox.bead())
        .args(POST_STDIN)
        .current_dir(&cli.work)
        .env_clear()
        .env("HOME", sandbox.root().join("user-home"))
        .env("BEAD_HOME", &cli.home)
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
    let mk = Command::new("mkfifo")
        .env_clear()
        .arg(&fifo)
        .status()
        .unwrap();
    assert!(mk.success());
    cli.run([
        "board",
        "post",
        "general",
        "--file",
        path_text(&fifo),
        "--as",
        "alice",
        "--json",
    ])
    .assert_exit(1)
    .assert_error_code("VALIDATION");

    let threads = cli.expect_json(["board", "read", "--local"]);
    assert_eq!(threads["threads"].as_array().unwrap().len(), 0);
}

#[test]
fn board_file_dash_cancels_on_the_first_signal_without_appending_a_partial_message() {
    let sandbox = crate::sandbox();
    let cli = init_board_env(&sandbox, sandbox.root(), "stdin-cancel", "team");
    for signal in [Signal::INT, Signal::TERM] {
        let (reader, mut writer) = UnixStream::pair().unwrap();
        writer.write_all(b"partial body").unwrap();
        assert!(ioctl_fionread(&reader).unwrap() > 0);
        let child = cli
            .cmd(POST_STDIN)
            .command()
            .stdin(OwnedFd::from(reader.try_clone().unwrap()))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut child = ReapOnDrop::new(child);
        let limit = Duration::from_secs(5);
        wait_until("bead to consume the partial body", limit, || {
            ioctl_fionread(&reader).unwrap() == 0
        });
        kill_process(child.pid(), signal).unwrap();
        let status = exited_within(child.as_mut(), limit).expect("one signal cancels stdin");
        assert_eq!(status.code(), Some(130), "{signal:?}");
        drop(writer);
    }
    let board = cli.expect_json(["board", "read", "--local"]);
    assert!(board["threads"].as_array().unwrap().is_empty());
}

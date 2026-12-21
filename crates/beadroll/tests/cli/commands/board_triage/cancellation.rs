use beadroll_test_support::{Gate, wait_until};
use rustix::process::{Signal, kill_process};

use super::*;

#[test]
fn interruption_eof_and_closed_output_never_authorize_an_answer() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    cli.init_named_board(sandbox.root(), "remote", "ops", "msg");
    let tid = question(&cli);
    for signal in [Some(Signal::INT), Some(Signal::TERM), None] {
        let mut tty = Terminal::start(triage(&cli, &[]), None);
        tty.until(MENU);
        tty.send("2\n");
        tty.until(CONFIRM);
        if let Some(signal) = signal {
            kill_process(tty.child.pid(), signal).unwrap();
            tty.exit(130);
        } else {
            tty.send("\x04");
            tty.exit(0);
        }
    }
    let (mut out, slave) = pair();
    let mut tty = Terminal::start(triage(&cli, &[]), Some(slave));
    tty.until(MENU);
    assert!(out.read(&mut [0; 4096]).unwrap() > 0);
    tty.send("2\n");
    tty.until(CONFIRM);
    drop(out);
    tty.send("yes\n");
    tty.exit(0);
    assert_eq!(count(&cli, &tid), 1);
    assert!(cursor_entries(&store_dir_for(&cli.home, "ops")).is_empty());
}

#[test]
fn confirmation_rechecks_the_request_after_allowing_concurrent_edits() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    cli.init_named_board(sandbox.root(), "remote", "ops", "msg");
    let tid = question(&cli);
    let mut tty = Terminal::start(triage(&cli, &[]), None);
    tty.until(MENU);
    tty.send("1\n");
    tty.until(CONFIRM);
    cli.expect_json([
        "board",
        "reply",
        &tid,
        "Wait, the plan changed",
        "--as",
        "alice",
    ]);
    tty.send("yes\n");
    tty.until("no longer matches");
    tty.exit(1);
    assert_eq!(count(&cli, &tid), 2);
    assert!(cursor_entries(&store_dir_for(&cli.home, "ops")).is_empty());
}

#[test]
fn interruption_after_the_local_append_reports_the_reply_once() {
    let (sandbox, machine) = crate::fresh_this_build_machine("board");
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    cli.init_named_board(sandbox.root(), "remote", "ops", "msg");
    let tid = question(&cli);
    let gate = Gate::new(&sandbox, "saved");
    let command = cli
        .pinned(
            &machine,
            ["board", "triage", "--as", "bob", "--color=never"],
        )
        .failpoints(&gate.at("board.after-append"))
        .command();
    let mut tty = Terminal::start(command, None);
    tty.until(MENU);
    tty.send("1\n");
    tty.until(CONFIRM);
    tty.send("yes\n");
    wait_until("local append", LIMIT, || gate.ready().exists());
    kill_process(tty.child.pid(), Signal::INT).unwrap();
    gate.open();
    let text = tty.until("publication unconfirmed");
    assert_eq!(
        text.matches("bead board sync --board ops").count(),
        1,
        "{text:?}"
    );
    tty.exit(0);
    assert_eq!(count(&cli, &tid), 2);
    assert!(cursor_entries(&store_dir_for(&cli.home, "ops")).is_empty());
}

fn interrupt_receipt(prepare: impl FnOnce(&std::path::Path)) -> (String, bool) {
    let (sandbox, machine) = crate::fresh_this_build_machine("board");
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    let remote = cli.init_named_board(sandbox.root(), "remote", "ops", "msg");
    let tid = question(&cli);
    let before = remote_ref_oid(&remote);
    let gate = Gate::new(&sandbox, "receipt");
    let command = cli
        .pinned(
            &machine,
            ["board", "triage", "--as", "bob", "--color=never"],
        )
        .failpoints(&gate.at("triage.before-receipt"))
        .env("COLUMNS", "80")
        .command();
    let mut tty = Terminal::start(command, None);
    tty.until(MENU);
    tty.send("1\n");
    tty.until(CONFIRM);
    prepare(&remote);
    tty.send("yes\n");
    wait_until("saved reply receipt", LIMIT, || gate.ready().exists());
    let pushed = before != remote_ref_oid(&remote);
    kill_process(tty.child.pid(), Signal::INT).unwrap();
    gate.open();
    let text = tty.until("Triage ended.");
    assert_eq!(text.matches("Saved reply ").count(), 1, "{text:?}");
    tty.exit(0);
    let read = cli.expect_json(["board", "read", &tid, "--local"]);
    let messages = read["thread"]["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    let reply = &messages[1];
    assert!(
        ["id", "uid"].iter().any(|key| {
            let id = reply[*key].as_str().unwrap();
            text.contains(&format!("Saved reply {id}"))
        }),
        "{text:?}"
    );
    assert!(cursor_entries(&store_dir_for(&cli.home, "ops")).is_empty());
    (text, pushed)
}

#[test]
fn interrupting_delivery_of_a_confirmed_reply_keeps_one_durable_receipt() {
    let (text, pushed) = interrupt_receipt(|_| {});
    assert!(pushed);
    assert_eq!(text.matches("publication confirmed").count(), 1, "{text:?}");
}

#[test]
fn interrupting_a_rejected_push_receipt_keeps_the_saved_id_and_one_sync_warning() {
    let (text, pushed) = interrupt_receipt(|remote| {
        executable(remote.join("hooks/pre-receive"), "#!/bin/sh\nexit 1\n");
    });
    assert!(!pushed);
    for expected in [
        "publication unconfirmed",
        "Warning:",
        "bead board sync --board ops",
    ] {
        assert_eq!(text.matches(expected).count(), 1, "{text:?}");
    }
}

use beadroll_test_support::{json_find, json_ids};

use super::*;

pub(super) fn routine(cli: &BoardCli<'_>) -> String {
    json_id(&cli.expect_json([
        "board",
        "post",
        "notes",
        "Read the report",
        "--as",
        "alice",
        "--ask",
        "bob",
    ]))
}

#[test]
fn triage_uses_active_pending_requests_and_rechecks_local_reminders_on_refresh() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    let remote = cli.init_named_board(sandbox.root(), "remote", "ops", "msg");
    let hidden = question(&cli);
    let active = routine(&cli);
    let tip = remote_ref_oid(&remote);
    cli.expect_json(["board", "snooze", &hidden, "--as", "bob", "--for", "1h"]);
    let pending = [
        "board", "pending", "--local", "--as", "bob", "--fields", "id",
    ];
    let queue = cli.expect_json(pending);
    assert_eq!(queue["count"].as_i64(), Some(1));
    assert_eq!(queue["items"][0]["id"].as_str(), Some(active.as_str()));
    let reminders = cli.expect_json(pending.into_iter().chain(["--snoozed"]));
    assert_eq!(reminders["count"].as_i64(), Some(1));
    assert_eq!(reminders["items"][0]["id"].as_str(), Some(hidden.as_str()));

    let mut tty = Terminal::start(triage(&cli, &["--local"]), None);
    let screen = tty.until(MENU);
    assert!(screen.contains("Request 1 of 1") && screen.contains("Read the report"));
    assert!(!screen.contains("Ship today?"));
    cli.expect_json(["board", "snooze", &hidden, "--as", "bob", "--clear"]);
    cli.expect_json(["board", "snooze", &active, "--as", "bob", "--for", "1h"]);
    tty.send("refresh\n");
    let screen = tty.until(MENU);
    assert!(screen.contains("Request 1 of 1") && screen.contains("Ship today?"));
    assert!(!screen.contains("Read the report"));
    for input in ["1\n", "choose hold\n", "yes\n"] {
        tty.send(input);
        tty.until(MENU);
    }
    tty.send("skip\n");
    tty.exit(0);
    assert_eq!(count(&cli, &hidden), 1);
    assert_eq!(count(&cli, &active), 1);
    assert_eq!(remote_ref_oid(&remote), tip);

    let mut tty = Terminal::start(triage(&cli, &[]), None);
    let screen = tty.until(MENU);
    assert!(screen.contains("Request 1 of 1") && screen.contains("Ship today?"));
    assert!(!screen.contains("Read the report"));
    tty.send("quit\n");
    tty.exit(0);
    assert!(cursor_entries(&store_dir_for(&cli.home, "ops")).is_empty());
}

#[test]
fn acknowledging_a_reviewed_request_cancels_the_old_reply_and_shows_the_return() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    cli.init_named_board(sandbox.root(), "remote", "ops", "msg");
    let id = routine(&cli);
    let mut tty = Terminal::start(triage(&cli, &[]), None);
    tty.until(MENU);
    tty.send("reply\n");
    tty.until("Reply > ");
    tty.send("I saw it\n");
    tty.until(CONFIRM);
    let receipt = cli.expect_json(["board", "ack", &id, "--as", "bob"]);
    assert_eq!(receipt["changed"], Json::Bool(true));
    tty.send("yes\n");
    tty.until("no longer matches");
    tty.exit(1);
    assert_eq!(count(&cli, &id), 2);

    let command = cli
        .cmd(["board", "triage", "--as", "alice", "--color=never"])
        .command();
    let mut tty = Terminal::start(command, None);
    let screen = tty.until(MENU);
    assert!(screen.contains("Returned by bob") && screen.contains("Acknowledged."));
    tty.send("reply\n");
    tty.until("Reply > ");
    tty.send("Thanks\n");
    let confirmation = tty.until(CONFIRM);
    assert!(confirmation.contains("clears your automatic return from bob"));
    tty.send("yes\n");
    tty.until("Review complete.");
    tty.exit(0);
    let read = cli.expect_json(["board", "read", &id, "--local"]);
    assert_eq!(
        read["thread"]["messages"][2]["reply_to_uid"],
        receipt["uid"]
    );
    assert!(read["thread"]["awaiting"].as_array().unwrap().is_empty());
    assert!(cursor_entries(&store_dir_for(&cli.home, "ops")).is_empty());
}

#[test]
fn pending_and_triage_accept_one_valid_channel_before_board_selection() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    let schema = cli.expect_json(["schema", "board"]);
    for cmd in ["pending", "triage"] {
        let spec = json_find(&schema["commands"][0]["subcommands"], "name", cmd);
        let option = json_find(&spec["args"], "name", "channel");
        assert_eq!(option["flags"][0].as_str(), Some("--channel"));
        assert_eq!(option["action"].as_str(), Some("once"));
        let help = cli.run(["board", cmd, "--help"]);
        assert!(help.assert_ok().stdout.contains("--channel <CH>"));
        for tail in [&["--local"][..], &["qa", "--channel", "ops"]] {
            cli.cmd(
                ["board", cmd, "--channel"]
                    .into_iter()
                    .chain(tail.iter().copied()),
            )
            .run_json()
            .assert_exit(2)
            .assert_error_code("USAGE");
        }
        cli.cmd(["board", cmd, "--channel", "ops//deploy"])
            .run_json()
            .assert_exit(1)
            .assert_error_code("INVALID_CHANNEL");
    }
    assert!(!cli.home.exists());
}

fn post(cli: &BoardCli<'_>, board: &str, channel: &str, kind: &str) -> String {
    json_id(&cli.expect_json([
        "board",
        "post",
        channel,
        "Please review",
        "--board",
        board,
        "--as",
        "alice",
        "--ask",
        "bob",
        "--kind",
        kind,
        "--offline",
    ]))
}

#[test]
fn queue_channel_filters_active_and_snoozed_counts_before_field_projection() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    for board in ["alpha", "beta"] {
        cli.init_named_board(sandbox.root(), board, board, "msg");
    }
    let approval = post(&cli, "alpha", "ops", "approval");
    let blocker = post(&cli, "beta", "ops", "blocker");
    let child = post(&cli, "alpha", "ops/deploy", "blocker");
    post(&cli, "beta", "ops", "fyi");
    let hidden = post(&cli, "alpha", "ops", "approval");
    let other = post(&cli, "alpha", "ops/deploy", "approval");
    for id in [&hidden, &other] {
        cli.expect_json([
            "board", "snooze", id, "--board", "alpha", "--as", "bob", "--for", "1h",
        ]);
    }
    let filter = [
        "board",
        "queue",
        "--as",
        "bob",
        "--all-boards",
        "--channel",
        "ops",
        "--kind",
        "approval,blocker",
        "--fields",
        "id",
        "--local",
    ];
    let active = cli.expect_json(filter);
    assert_eq!(active["count"].as_i64(), Some(2));
    assert_eq!(active["snoozed"].as_i64(), Some(1));
    assert_eq!(json_ids(&active["items"]), [blocker, approval]);
    assert!(active["items"][0].get("channel").is_none());
    let reminders = cli.expect_json(filter.into_iter().chain(["--snoozed"]));
    assert_eq!(reminders["count"].as_i64(), Some(1));
    assert_eq!(json_ids(&reminders["items"]), [hidden]);
    let nested = cli.expect_json([
        "board",
        "pending",
        "--as",
        "bob",
        "--board",
        "alpha",
        "--channel",
        "ops/deploy",
        "--local",
    ]);
    assert_eq!(json_ids(&nested["items"]), [child]);
    let empty = cli.expect_json([
        "board",
        "pending",
        "--as",
        "bob",
        "--all-boards",
        "--channel=op",
        "--local",
    ]);
    assert_eq!(empty["count"].as_i64(), Some(0));
    assert_eq!(empty["snoozed"].as_i64(), Some(0));
}

#[test]
fn triage_keeps_the_exact_channel_filter_across_boards_and_refreshes() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    for board in ["alpha", "beta"] {
        cli.init_named_board(sandbox.root(), board, board, "msg");
        post(&cli, board, "ops/deploy", "blocker");
    }
    let first = post(&cli, "alpha", "ops", "approval");
    let mut tty = Terminal::start(
        triage(&cli, &["--all-boards", "--channel", "ops", "--local"]),
        None,
    );
    let initial = tty.until(MENU);
    assert!(
        initial.contains("Request 1 of 1") && initial.contains(&first),
        "{initial}"
    );
    assert!(initial.contains("Local review only"));
    let urgent = post(&cli, "beta", "ops", "blocker");
    tty.send("refresh\n");
    let refreshed = tty.until(MENU);
    assert!(
        refreshed.contains("Request 1 of 2") && refreshed.contains(&urgent),
        "{refreshed}"
    );
    tty.send("skip\n");
    assert!(tty.until(MENU).contains(&first));
    tty.send("skip\n");
    tty.until("Review complete.");
    tty.exit(0);

    let mut tty = Terminal::start(
        triage(&cli, &["--board", "alpha", "--channel", "ops"]),
        None,
    );
    let screen = tty.until(MENU);
    assert!(screen.contains("Request 1 of 1") && screen.contains(&first));
    tty.send("reply\n");
    tty.until("Reply > ");
    tty.send("Reviewed\n");
    assert!(tty.until(CONFIRM).contains(&first));
    tty.send("yes\n");
    tty.until("Review complete.");
    tty.exit(0);
    let remaining = cli.expect_json([
        "board", "pending", "--as", "bob", "--board", "alpha", "--local",
    ]);
    assert_eq!(remaining["count"].as_i64(), Some(1));
    assert_eq!(
        remaining["items"][0]["channel"].as_str(),
        Some("ops/deploy")
    );
    for board in ["alpha", "beta"] {
        assert!(cursor_entries(&store_dir_for(&cli.home, board)).is_empty());
    }
}

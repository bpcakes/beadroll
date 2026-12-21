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

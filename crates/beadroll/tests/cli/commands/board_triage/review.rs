use super::{BoardCli, CONFIRM, MENU, Terminal, count, json_id, question, remote_ref_oid, triage};

fn check_read_only(tty: &mut Terminal) {
    for input in ["1\n", "reply\n", "ack\n", "snooze 30m\n"] {
        tty.send(input);
        let text = tty.until(MENU);
        assert!(!text.contains(CONFIRM), "{text:?}");
    }
}

#[test]
fn overlapping_requests_show_a_standalone_asks_question_but_cannot_be_answered_together() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    let remote = cli.init_named_board(sandbox.root(), "remote", "ops", "msg");
    let tid = json_id(&cli.expect_json(["board", "post", "qa", "Release notes", "--as", "alice"]));
    cli.expect_json([
        "board",
        "reply",
        &tid,
        "Ready to publish?",
        "--as",
        "alice",
        "--option",
        "ship=Send now",
        "--option",
        "hold=Wait for QA",
        "--recommend",
        "hold",
    ]);
    cli.expect_json(["board", "ask", &tid, "bob", "--as", "alice"]);
    cli.expect_json([
        "board",
        "reply",
        &tid,
        "Check the docs too",
        "--as",
        "dana",
        "--ask",
        "bob",
    ]);
    let tip = remote_ref_oid(&remote);
    let mut tty = Terminal::start(triage(&cli, &[]), None);
    let text = tty.until(MENU);
    for expected in [
        "Standalone ask by alice",
        "Requested by dana",
        "Release notes",
        "Ready to publish?",
        "1. [ship] Send now",
        "2. [hold, recommended] Wait for QA",
        "Check the docs too",
        "A reply could answer several requests",
    ] {
        assert!(text.contains(expected), "{text:?}");
    }
    assert_eq!(text.matches("Ready to publish?").count(), 1);
    check_read_only(&mut tty);
    tty.send("quit\n");
    tty.exit(0);
    assert_eq!(remote_ref_oid(&remote), tip);
    assert_eq!(count(&cli, &tid), 3);
}

#[test]
fn registry_changes_between_items_offer_refresh_before_enabling_a_new_confirmation() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    let remote = cli.init_named_board(sandbox.root(), "remote", "ops", "msg");
    question(&cli);
    question(&cli);
    let tip = remote_ref_oid(&remote);
    let mut tty = Terminal::start(triage(&cli, &[]), None);
    assert!(tty.until(MENU).contains("Request 1 of 2"));
    cli.expect_json(["board", "config", "--handle", "carol"]);
    tty.send("skip\n");
    let second = tty.until(MENU);
    assert!(second.contains("Request 2 of 2"), "{second:?}");
    assert!(second.contains("Refresh before replying"), "{second:?}");
    check_read_only(&mut tty);
    tty.send("refresh\n");
    let fresh = tty.until(MENU);
    assert!(
        fresh.contains("Request 1 of 2") && fresh.contains("as bob"),
        "{fresh:?}"
    );
    tty.send("1\n");
    assert!(tty.until(CONFIRM).contains("as bob"));
    tty.send("no\n");
    tty.until(MENU);
    tty.send("q\n");
    tty.exit(0);
    assert_eq!(remote_ref_oid(&remote), tip);
}

#[test]
fn refresh_rereads_the_checkout_project_before_enabling_a_reply() {
    let sandbox = crate::sandbox();
    let [machine] = sandbox.machines(["reviewer"]);
    let cli = BoardCli::new(&sandbox, machine.checkout(), machine.home());
    let config = machine.checkout().join(".beadroll.json");
    std::fs::write(&config, br#"{"workspace":"team","project":"before"}"#).unwrap();
    let remote = cli.init_named_board(sandbox.root(), "board", "ops", "msg");
    let ids = [question(&cli), question(&cli)];
    let tip = remote_ref_oid(&remote);

    let mut command = triage(&cli, &[]);
    command.env_remove("BEAD_PROJECT");
    let mut tty = Terminal::start(command, None);
    let first = tty.until(MENU);
    assert!(
        first.contains("Request 1 of 2") && first.contains("as bob"),
        "{first:?}"
    );
    std::fs::write(&config, br#"{"workspace":"team","project":"after"}"#).unwrap();
    tty.send("skip\n");
    let stale = tty.until(MENU);
    assert!(
        stale.contains("Request 2 of 2") && stale.contains("Refresh before replying"),
        "{stale:?}"
    );
    check_read_only(&mut tty);
    assert_eq!(remote_ref_oid(&remote), tip);
    for id in &ids {
        assert_eq!(count(&cli, id), 1);
    }

    tty.send("refresh\n");
    assert!(tty.until(MENU).contains("Request 1 of 2"));
    tty.send("skip\n");
    let fresh = tty.until(MENU);
    let id = ids.iter().find(|id| stale.contains(id.as_str())).unwrap();
    assert!(
        fresh.contains(id) && !fresh.contains("Refresh before replying"),
        "{fresh:?}"
    );
    tty.send("1\n");
    assert!(tty.until(CONFIRM).contains("as bob"));
    tty.send("yes\n");
    assert!(
        tty.until("Review complete.")
            .contains("publication confirmed")
    );
    tty.exit(0);

    let read = cli.expect_json(["board", "read", id, "--local"]);
    let messages = read["thread"]["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["project"].as_str(), Some("before"));
    assert_eq!(messages[1]["author"].as_str(), Some("bob"));
    assert_eq!(messages[1]["project"].as_str(), Some("after"));
}

#[test]
fn normalized_read_identities_must_pass_write_validation_before_confirmation() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    let remote = cli.init_named_board(sandbox.root(), "remote", "ops", "msg");
    question(&cli);
    let tip = remote_ref_oid(&remote);
    let actor = cli
        .cmd(["--actor", "Bob", "board", "triage", "--color=never"])
        .env("COLUMNS", "80")
        .command();
    let mut session = triage(&cli, &[]);
    session
        .env("BEAD_AGENT", "codex")
        .env("BEAD_THREAD", "bad@session");
    for (command, fix) in [(actor, "--as HANDLE"), (session, "BEAD_THREAD")] {
        let mut tty = Terminal::start(command, None);
        let text = tty.until(MENU).replace('\n', "");
        assert!(text.contains("Ship today?"), "{text:?}");
        assert!(
            text.contains("Cannot reply as bob") && text.contains(fix),
            "{text:?}"
        );
        check_read_only(&mut tty);
        tty.send("quit\n");
        tty.exit(0);
    }
    assert_eq!(remote_ref_oid(&remote), tip);
}

#[test]
fn requests_on_closed_threads_explain_the_status_and_how_to_reopen() {
    for (operation, status) in [("resolve", "resolved"), ("archive", "archived")] {
        let sandbox = crate::sandbox();
        let cli = BoardCli::in_root(&sandbox, sandbox.root());
        let remote = cli.init_named_board(sandbox.root(), "remote", "ops", "msg");
        let tid =
            json_id(&cli.expect_json(["board", "post", "qa", "Read the report", "--as", "alice"]));
        cli.expect_json(["board", operation, &tid, "Already sent", "--as", "alice"]);
        cli.expect_json(["board", "ask", &tid, "bob", "--as", "alice"]);
        let tip = remote_ref_oid(&remote);
        let mut tty = Terminal::start(triage(&cli, &[]), None);
        let text = tty.until(MENU);
        assert!(
            text.contains(&format!("This thread is {status}. Reopen")),
            "{text:?}"
        );
        assert!(!text.contains("No single open question"), "{text:?}");
        check_read_only(&mut tty);
        tty.send("thread\n");
        let details = tty.until(MENU);
        assert!(details.contains("Reason: Already sent"), "{details:?}");
        tty.send("quit\n");
        tty.exit(0);
        assert_eq!(remote_ref_oid(&remote), tip);
    }
}

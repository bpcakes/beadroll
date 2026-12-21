use super::*;

#[test]
fn withdrawing_an_old_ask_and_its_remover_leaves_a_later_automatic_return_snoozed() {
    for removal in [
        None,
        Some(("dana", &["--clear-awaiting"][..])),
        Some(("alice", &[][..])),
    ] {
        let sandbox = crate::sandbox();
        let (cli, id) = pending_board(&sandbox);
        cli.expect_json(["board", "ask", &id, "--clear", "--as", "bob", "--offline"]);
        let reply = |actor: &str, flags: &[&str]| {
            cli.expect_json(
                ["board", "reply", &id, "Review", "--as", actor, "--offline"]
                    .into_iter()
                    .chain(flags.iter().copied()),
            )
        };
        let ask = || reply("bob", &["--ask", "alice"]);
        let old = ask();
        let retired = removal.map(|(actor, flags)| {
            let removed = reply(actor, flags);
            if actor == "alice" {
                reply("bob", &[]);
            }
            (actor, removed)
        });
        ask();
        let answer = reply("alice", &[]);
        snooze(&cli, &id);
        check_counts(&cli, 0, 1);
        for (actor, message) in std::iter::once(("bob", old)).chain(retired) {
            let message = message["id"].as_str().unwrap();
            cli.expect_json(["board", "retract", message, "--as", actor, "--offline"]);
            check_counts(&cli, 0, 1);
        }
        let hidden = cli.expect_json(PENDING.into_iter().chain(["--snoozed"]));
        let request = &hidden["items"][0]["requests"][0];
        assert_eq!(request["handoff"].as_str(), Some("auto"));
        assert_eq!(request["message_uid"], answer["uid"]);
    }
}

#[test]
fn an_automatic_return_wakes_only_after_losing_every_ask_that_sustains_it() {
    let sandbox = crate::sandbox();
    let (cli, id) = pending_board(&sandbox);
    cli.expect_json(["board", "ask", &id, "--clear", "--as", "bob", "--offline"]);
    let ask = || {
        let reply = cli.expect_json([
            "board",
            "reply",
            &id,
            "Review",
            "--as",
            "bob",
            "--ask",
            "alice",
            "--offline",
        ]);
        reply["uid"].as_str().unwrap().to_owned()
    };
    let a = ask();
    let b = ask();
    let answer = cli.expect_json(["board", "reply", &id, "Done", "--as", "alice", "--offline"]);
    let retract = |message| ["board", "retract", message, "--as", "bob", "--offline"];
    snooze(&cli, &id);
    for message in [&a, &b] {
        cli.expect_json(retract(message));
        check_counts(&cli, 0, 1);
        cli.expect_json(retract(message).into_iter().chain(["--undo"]));
        check_counts(&cli, 0, 1);
    }
    cli.expect_json(retract(&a));
    check_counts(&cli, 0, 1);
    cli.expect_json(retract(&b));
    check_counts(&cli, 0, 0);
    cli.expect_json(retract(&a).into_iter().chain(["--undo"]));
    check_counts(&cli, 1, 0);
    snooze(&cli, &id);
    cli.expect_json(retract(&b).into_iter().chain(["--undo"]));
    cli.expect_json(retract(&a));
    check_counts(&cli, 0, 1);
    let hidden = cli.expect_json(PENDING.into_iter().chain(["--snoozed"]));
    assert_eq!(
        hidden["items"][0]["requests"][0]["message_uid"],
        answer["uid"]
    );
}

#[test]
fn withdrawing_a_clear_wakes_the_return_it_previously_removed() {
    let sandbox = crate::sandbox();
    let (cli, id) = pending_board(&sandbox);
    cli.expect_json(["board", "ask", &id, "--clear", "--as", "bob", "--offline"]);
    cli.expect_json(["board", "ask", &id, "alice", "--as", "bob", "--offline"]);
    let clear = cli.expect_json([
        "board",
        "reply",
        &id,
        "Reset",
        "--as",
        "dana",
        "--clear-awaiting",
        "--offline",
    ]);
    cli.expect_json([
        "board",
        "reply",
        &id,
        "Review",
        "--as",
        "carol",
        "--ask",
        "alice",
        "--offline",
    ]);
    cli.expect_json(["board", "reply", &id, "Done", "--as", "alice", "--offline"]);
    check_counts(&cli, 0, 0);
    let retract = [
        "board",
        "retract",
        clear["uid"].as_str().unwrap(),
        "--as",
        "dana",
        "--offline",
    ];
    cli.expect_json(retract);
    check_counts(&cli, 1, 0);
    snooze(&cli, &id);
    check_counts(&cli, 0, 1);
    cli.expect_json(retract.into_iter().chain(["--undo"]));
    check_counts(&cli, 0, 0);
    cli.expect_json(retract);
    check_counts(&cli, 1, 0);
}

#[test]
fn concurrent_restores_of_the_same_request_do_not_wake_it_again_on_sync() {
    use beadroll_core::board::HandoffKind;

    for handoff in [HandoffKind::Auto, HandoffKind::Explicit] {
        let sandbox = crate::sandbox();
        let (cli, id) = pending_board(&sandbox);
        cli.expect_json(["board", "ask", &id, "--clear", "--as", "bob"]);
        let (author, recipient) = match handoff {
            HandoffKind::Auto => ("bob", "alice"),
            HandoffKind::Explicit => ("alice", "bob"),
        };
        let ask = cli.expect_json([
            "board", "reply", &id, "Review", "--as", author, "--ask", recipient,
        ]);
        if handoff == HandoffKind::Auto {
            cli.expect_json(["board", "reply", &id, "Done", "--as", recipient]);
        }
        let withdraw = [
            "board",
            "retract",
            ask["uid"].as_str().unwrap(),
            "--as",
            author,
        ];
        cli.expect_json(withdraw);
        let peer = BoardCli::in_root(&sandbox, &sandbox.root().join("peer"));
        let remote = sandbox.root().join("board.git");
        peer.expect_json(["board", "join", path_text(&remote), "--alias", "team"]);
        for board in [&cli, &peer] {
            check_counts(board, 0, 0);
            board.expect_json(withdraw.into_iter().chain(["--undo", "--offline"]));
            check_counts(board, 1, 0);
            snooze(board, &id);
            check_counts(board, 0, 1);
        }
        for board in [&peer, &cli, &peer] {
            board.expect_json(["board", "sync"]);
            check_counts(board, 0, 1);
        }
    }
}

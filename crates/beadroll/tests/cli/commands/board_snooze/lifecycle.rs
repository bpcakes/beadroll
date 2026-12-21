use beadroll_test_support::{Gate, json_id};

use super::*;

#[test]
fn a_delayed_set_or_clear_cannot_overwrite_a_snooze_for_a_newer_request() {
    let (sandbox, machine) = crate::fresh_this_build_machine("stale-snooze");
    let (cli, id) = pending_board(&sandbox);
    snooze(&cli, &id);
    for (requester, action) in [("dana", &["--for", "3h"][..]), ("erin", &["--clear"][..])] {
        let gate = Gate::new(&sandbox, requester);
        let slow = cli.pinned(
            &machine,
            ["board", "snooze", &id, "--as", "bob", "--json"]
                .into_iter()
                .chain(action.iter().copied()),
        );
        let (run, fresh) = gate.run_at("snooze.before-lock", slow, || {
            cli.expect_json(["board", "ask", &id, "bob", "--as", requester, "--offline"]);
            check_counts(&cli, 1, 0);
            snooze(&cli, &id)
        });
        run.assert_exit(1).assert_error_code("EXPECTATION_MISMATCH");
        let hidden = cli.expect_json(PENDING.into_iter().chain(["--snoozed"]));
        assert_eq!(hidden["count"].as_i64(), Some(1));
        assert_eq!(
            hidden["items"][0]["snoozed_until_ms"],
            fresh["snoozed_until_ms"]
        );
    }
}

#[test]
fn concurrent_reminders_for_different_threads_survive_an_unrelated_journal_change() {
    let (sandbox, machine) = crate::fresh_this_build_machine("other-snooze");
    let (cli, id) = pending_board(&sandbox);
    let gate = Gate::new(&sandbox, "other-thread");
    let slow = cli.pinned(
        &machine,
        ["board", "snooze", &id, "--as", "bob", "--for", "1h"],
    );
    let (run, _) = gate.run_at("snooze.before-lock", slow, || {
        let other = ask(&cli, "team", "bob");
        snooze(&cli, &other)
    });
    run.assert_ok();
    check_counts(&cli, 0, 2);
}

#[test]
fn only_restoring_the_active_request_wakes_a_snoozed_reply() {
    let sandbox = crate::sandbox();
    let (cli, id) = pending_board(&sandbox);
    let reply = |handle| {
        cli.expect_json([
            "board",
            "reply",
            &id,
            "Take this?",
            "--as",
            "alice",
            "--ask",
            handle,
            "--offline",
        ])
    };
    let obsolete = reply("dana");
    cli.expect_json(["board", "ask", &id, "--clear", "--as", "alice", "--offline"]);
    let active = reply("bob");
    snooze(&cli, &id);
    for (reply, after_retract, restored) in [(obsolete, (0, 1), (0, 1)), (active, (0, 0), (1, 0))] {
        let message = reply["id"].as_str().unwrap();
        let retract = ["board", "retract", message, "--as", "alice", "--offline"];
        cli.expect_json(retract);
        check_counts(&cli, after_retract.0, after_retract.1);
        cli.expect_json(retract.into_iter().chain(["--undo"]));
        check_counts(&cli, restored.0, restored.1);
    }
}

#[test]
fn writes_prune_resolved_and_rekeyed_requests_without_forgetting_valid_reminders() {
    let sandbox = crate::sandbox();
    let (cli, id) = pending_board(&sandbox);
    let path = cli
        .store_path(&cli.board_dir_name("team"))
        .join(layout::BOARD_SNOOZES);
    let only = |saved: &Json| {
        let file = parse_json(&fs::read_to_string(&path).unwrap()).unwrap();
        let rows = file["records"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["uid"], saved["uid"]);
    };
    snooze(&cli, &id);
    cli.expect_json(["board", "resolve", &id, "--as", "alice", "--offline"]);
    let offline = ask(&cli, "team", "bob");
    let before = snooze(&cli, &offline);
    only(&before);
    cli.expect_json(["board", "rekey", "--board", "team"]);
    let pending = cli.expect_json(PENDING);
    assert_eq!(pending["count"].as_i64(), Some(1));
    let reminted = &pending["items"][0];
    assert_ne!(reminted["uid"], before["uid"]);
    only(&snooze(&cli, reminted["id"].as_str().unwrap()));
}

#[test]
fn retracting_an_answer_or_a_clearing_reply_wakes_the_original_request() {
    let sandbox = crate::sandbox();
    let (cli, id) = pending_board(&sandbox);
    for (author, flags) in [("bob", &[][..]), ("alice", &["--clear-awaiting"][..])] {
        snooze(&cli, &id);
        check_counts(&cli, 0, 1);
        let reply = cli.expect_json(
            ["board", "reply", &id, "Done", "--as", author, "--offline"]
                .into_iter()
                .chain(flags.iter().copied()),
        );
        check_counts(&cli, 0, 0);
        let message = reply["id"].as_str().unwrap();
        cli.expect_json(["board", "retract", message, "--as", author, "--offline"]);
        check_counts(&cli, 1, 0);
    }
}

#[test]
fn restoring_the_ask_behind_an_automatic_return_wakes_it_but_an_obsolete_ask_does_not() {
    let sandbox = crate::sandbox();
    let (cli, id) = pending_board(&sandbox);
    let ask = || {
        cli.expect_json([
            "board",
            "reply",
            &id,
            "Check?",
            "--as",
            "bob",
            "--ask",
            "alice",
            "--offline",
        ])
    };
    let clear = ["board", "ask", &id, "--clear", "--as", "bob", "--offline"];
    cli.expect_json(clear);
    let cleared = ask();
    cli.expect_json(clear);
    let answer = ["board", "reply", &id, "Done", "--as", "alice", "--offline"];
    let answered = ask();
    cli.expect_json(answer);
    let thanks = ["board", "reply", &id, "Thanks", "--as", "bob", "--offline"];
    cli.expect_json(thanks);
    check_counts(&cli, 0, 0);
    let current = ask();
    cli.expect_json(answer);
    let pending = cli.expect_json(PENDING);
    assert_eq!(
        pending["items"][0]["requests"][0]["handoff"].as_str(),
        Some("auto")
    );
    snooze(&cli, &id);
    check_counts(&cli, 0, 1);
    for (reply, after_retract, restored) in [
        (cleared, (0, 1), (0, 1)),
        (answered, (0, 1), (0, 1)),
        (current, (0, 0), (1, 0)),
    ] {
        let message = reply["id"].as_str().unwrap();
        let retract = ["board", "retract", message, "--as", "bob", "--offline"];
        cli.expect_json(retract);
        check_counts(&cli, after_retract.0, after_retract.1);
        cli.expect_json(retract.into_iter().chain(["--undo"]));
        check_counts(&cli, restored.0, restored.1);
    }
    snooze(&cli, &id);
    let reply = cli.expect_json(thanks);
    check_counts(&cli, 0, 0);
    let message = reply["id"].as_str().unwrap();
    cli.expect_json(["board", "retract", message, "--as", "bob", "--offline"]);
    check_counts(&cli, 1, 0);
}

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
fn retracting_a_concurrent_clear_that_never_saw_the_request_leaves_it_snoozed() {
    let sandbox = crate::sandbox();
    let (cli, id) = pending_board(&sandbox);
    cli.expect_json(["board", "ask", &id, "--clear", "--as", "alice"]);
    let peer = BoardCli::in_root(&sandbox, &sandbox.root().join("peer"));
    let remote = sandbox.root().join("board.git");
    peer.expect_json(["board", "join", path_text(&remote), "--alias", "team"]);
    cli.expect_json([
        "board",
        "reply",
        &id,
        "Ready?",
        "--as",
        "alice",
        "--ask",
        "bob",
        "--offline",
    ]);
    snooze(&cli, &id);
    let cleared = peer.expect_json([
        "board",
        "reply",
        &id,
        "Clear",
        "--as",
        "alice",
        "--clear-awaiting",
    ]);
    let message = cleared["id"].as_str().unwrap();
    peer.expect_json(["board", "retract", message, "--as", "alice"]);
    cli.expect_json(["board", "sync"]);
    check_counts(&cli, 0, 1);
}

fn mismatched_choice(cli: &BoardCli<'_>, id: &str, question: &str, handle: &str) -> String {
    let body = format!(
        "Choice: ship \"Publish\"\n[bead choice v1 {}]",
        "0".repeat(64)
    );
    json_id(&cli.expect_json([
        "board",
        "reply",
        id,
        &body,
        "--to",
        question,
        "--as",
        handle,
        "--offline",
    ]))
}

#[test]
fn retracting_or_restoring_a_mismatched_choice_leaves_the_original_request_snoozed() {
    let sandbox = crate::sandbox();
    let (cli, id) = pending_board(&sandbox);
    snooze(&cli, &id);
    let ignored = mismatched_choice(&cli, &id, &id, "bob");
    let read = cli.expect_json(["board", "read", &id, "--local"]);
    assert_eq!(
        read["thread"]["messages"][1]["choice_status"].as_str(),
        Some("mismatch")
    );
    check_counts(&cli, 0, 1);
    let retract = ["board", "retract", &ignored, "--as", "bob", "--offline"];
    cli.expect_json(retract);
    check_counts(&cli, 0, 1);
    cli.expect_json(retract.into_iter().chain(["--undo"]));
    check_counts(&cli, 0, 1);
}

#[test]
fn restoring_an_ask_wakes_its_return_despite_a_mismatched_choice_before_the_real_answer() {
    let sandbox = crate::sandbox();
    let (cli, id) = pending_board(&sandbox);
    cli.expect_json(["board", "ask", &id, "--clear", "--as", "alice", "--offline"]);
    let question = json_id(&cli.expect_json([
        "board",
        "reply",
        &id,
        "Publish?",
        "--option",
        "ship=Publish",
        "--option",
        "hold=Hold",
        "--as",
        "bob",
        "--ask",
        "alice",
        "--offline",
    ]));
    mismatched_choice(&cli, &id, &question, "alice");
    let read = cli.expect_json(["board", "read", &id, "--as", "alice", "--local"]);
    assert_eq!(
        read["thread"]["messages"][2]["choice_status"].as_str(),
        Some("mismatch")
    );
    let token = read["thread"]["requests"][0]["token"].as_str().unwrap();
    cli.expect_json([
        "board",
        "reply",
        &id,
        "--as",
        "alice",
        "--choose",
        "ship",
        "--expect-request",
        token,
    ]);
    let pending = cli.expect_json(PENDING);
    assert_eq!(
        pending["items"][0]["requests"][0]["handoff"].as_str(),
        Some("auto")
    );
    snooze(&cli, &id);
    check_counts(&cli, 0, 1);
    let retract = ["board", "retract", &question, "--as", "bob", "--offline"];
    cli.expect_json(retract);
    check_counts(&cli, 0, 0);
    cli.expect_json(retract.into_iter().chain(["--undo"]));
    check_counts(&cli, 1, 0);
}

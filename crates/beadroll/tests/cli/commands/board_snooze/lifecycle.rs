use beadroll_test_support::Gate;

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

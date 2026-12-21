use beadroll_test_support::{Gate, Machine, path_text, wait_until};

use super::queue::routine;
use super::*;

const HIDDEN: [&str; 6] = ["board", "pending", "--local", "--snoozed", "--as", "bob"];

pub(super) fn pinned_triage(cli: &BoardCli<'_>, machine: &Machine, failpoints: &str) -> Command {
    cli.pinned(machine, ["board", "triage", "--as", "bob", "--color=never"])
        .failpoints(failpoints)
        .command()
}

pub(super) fn paused_snooze(
    cli: &BoardCli<'_>,
    machine: &Machine,
    gate: &Gate,
    point: &str,
) -> Terminal {
    let mut cmd = pinned_triage(cli, machine, &gate.at(point));
    cmd.env_remove("BEAD_PROJECT");
    let mut tty = Terminal::start(cmd, None);
    tty.until(MENU);
    tty.send("snooze 30m\n");
    wait_until("local reminder update", LIMIT, || gate.ready().exists());
    tty
}

#[test]
fn ack_reviews_the_exact_reply_and_handoff_before_sending_once() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    cli.init_named_board(sandbox.root(), "board", "ops", "msg");
    let id = routine(&cli);
    let mut tty = Terminal::start(triage(&cli, &[]), None);
    assert!(tty.until(MENU).contains("reply · ack · snooze 30m"));
    tty.send("ack\nyes\n");
    let preview = tty.until(CONFIRM);
    for expected in [
        "[ops]",
        &id,
        "as bob",
        "Proposed reply  Acknowledged.",
        "answers alice",
    ] {
        assert!(preview.contains(expected), "{preview:?}");
    }
    tty.send("no\n");
    tty.until(MENU);
    assert_eq!(count(&cli, &id), 1);
    tty.send("ack\n");
    tty.until(CONFIRM);
    tty.send("yes\n");
    let result = tty.until("Review complete.");
    assert!(
        result.contains(&format!("Acknowledged {id} as bob")),
        "{result:?}"
    );
    assert!(result.contains("Publication confirmed"));
    tty.exit(0);
    let read = cli.expect_json(["board", "read", &id, "--local"]);
    assert_eq!(
        read["thread"]["messages"][1]["body"].as_str(),
        Some("Acknowledged.")
    );
    assert_eq!(
        read["thread"]["messages"][1]["reply_to_uid"],
        read["thread"]["uid"]
    );
    assert_eq!(read["thread"]["awaiting"], Json::from(vec!["alice"]));

    let mut tty = Terminal::start(
        cli.cmd(["board", "triage", "--as", "alice", "--color=never"])
            .command(),
        None,
    );
    assert!(tty.until(MENU).contains("Returned by bob"));
    tty.send("ack\n");
    assert!(
        tty.until(CONFIRM)
            .contains("clears your automatic return from bob")
    );
    tty.send("yes\n");
    tty.until("Review complete.");
    tty.exit(0);
    let read = cli.expect_json(["board", "read", &id, "--local"]);
    assert!(read["thread"]["awaiting"].as_array().unwrap().is_empty());
    assert_eq!(read["thread"]["total_messages"].as_i64(), Some(3));
    assert!(cursor_entries(&store_dir_for(&cli.home, "ops")).is_empty());
}

#[test]
fn approvals_prior_decisions_and_structured_fyis_allow_snooze_but_never_ack() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    let remote = cli.init_named_board(sandbox.root(), "board", "ops", "msg");
    let post = |kind| {
        json_id(&cli.expect_json([
            "board",
            "post",
            "qa",
            "Review this",
            "--kind",
            kind,
            "--as",
            "alice",
            "--ask",
            "bob",
        ]))
    };
    let approval = post("approval");
    let decision = post("decision");
    cli.expect_json([
        "board", "escalate", &decision, "--as", "alice", "--kind", "fyi",
    ]);
    let options = question(&cli);
    let tip = remote_ref_oid(&remote);
    let mut tty = Terminal::start(triage(&cli, &[]), None);
    for _ in 0..3 {
        let menu = tty.until(MENU);
        assert!(
            menu.contains("snooze 30m") && !menu.contains("· ack ·"),
            "{menu:?}"
        );
        tty.send("ack\n");
        let text = tty.until(MENU);
        assert!(
            text.contains("cannot answer") && !text.contains(CONFIRM),
            "{text:?}"
        );
        tty.send("skip\n");
    }
    tty.exit(0);
    for id in [approval, decision, options] {
        assert_eq!(count(&cli, &id), 1);
    }
    assert_eq!(remote_ref_oid(&remote), tip);
}

#[test]
fn a_pasted_snooze_cannot_defer_the_next_unseen_request() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    cli.init_named_board(sandbox.root(), "board", "ops", "msg");
    routine(&cli);
    routine(&cli);
    let mut tty = Terminal::start(triage(&cli, &[]), None);
    assert!(tty.until(MENU).contains("Request 1 of 2"));
    tty.send("skip\nsnooze 1h\n");
    assert!(tty.until(MENU).contains("Request 2 of 2"));
    tty.send("quit\n");
    tty.exit(0);
    assert_eq!(cli.expect_json(HIDDEN)["count"].as_i64(), Some(0));
}

#[test]
fn a_local_snooze_advances_to_the_next_request_without_answering_or_reading() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    let first = cli.init_named_board(sandbox.root(), "first", "ops", "msg");
    let id = question(&cli);
    let second = cli.init_named_board(sandbox.root(), "second", "other", "msg");
    cli.expect_json([
        "board",
        "post",
        "notes",
        "Other task",
        "--as",
        "alice",
        "--board",
        "other",
        "--ask",
        "bob",
    ]);
    let tips = [remote_ref_oid(&first), remote_ref_oid(&second)];
    let mut tty = Terminal::start(triage(&cli, &["--all-boards"]), None);
    let text = tty.until(MENU);
    assert!(text.contains("[ops]") && text.contains(&id), "{text:?}");
    for invalid in ["snooze", "snooze soon", "snooze 0", "snooze 30m now"] {
        tty.send(&format!("{invalid}\n"));
        let error = tty.until(MENU);
        assert!(
            error.contains("positive duration") && !error.contains("Snoozed"),
            "{error:?}"
        );
    }
    tty.send("snooze 100000000d\n");
    let error = tty.until(MENU);
    assert!(
        error.contains("supported calendar") && error.contains("shorter duration"),
        "{error:?}"
    );
    tty.send("snooze 1h30m\n");
    let next = tty.until(MENU);
    assert!(
        next.contains(&format!("Snoozed {id} locally for bob")) && next.contains("[other]"),
        "{next:?}"
    );
    assert!(
        !next.contains(CONFIRM) && !next.contains("publication"),
        "{next:?}"
    );
    tty.send("refresh\n");
    let refreshed = tty.until(MENU);
    assert!(
        refreshed.contains("Request 1 of 1") && refreshed.contains("Other task"),
        "{refreshed:?}"
    );
    tty.send("quit\n");
    tty.exit(0);
    let hidden = cli.expect_json(HIDDEN.into_iter().chain(["--all-boards"]));
    assert_eq!(hidden["count"].as_i64(), Some(1));
    assert_eq!(hidden["items"][0]["id"].as_str(), Some(id.as_str()));
    assert_eq!(hidden["items"][0]["board"].as_str(), Some("ops"));
    assert_eq!(count(&cli, &id), 1);
    assert_eq!([remote_ref_oid(&first), remote_ref_oid(&second)], tips);
    for alias in ["ops", "other"] {
        assert!(cursor_entries(&store_dir_for(&cli.home, alias)).is_empty());
    }
}

#[test]
fn local_and_stale_reviews_never_acknowledge_or_snooze() {
    let (sandbox, machine) = crate::fresh_this_build_machine("board");
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    let remote = cli.init_named_board(sandbox.root(), "board", "ops", "msg");
    let id = routine(&cli);
    let tip = remote_ref_oid(&remote);
    let stale = pinned_triage(&cli, &machine, "fetch.result=error(REMOTE_UNREACHABLE)");
    for cmd in [triage(&cli, &["--local"]), stale] {
        let mut tty = Terminal::start(cmd, None);
        let text = tty.until(MENU);
        assert!(
            !text.contains("· ack ·") && !text.contains("snooze 30m"),
            "{text:?}"
        );
        for input in ["ack\n", "snooze 30m\n"] {
            tty.send(input);
            let text = tty.until(MENU);
            assert!(
                text.contains("Review only") && !text.contains(CONFIRM),
                "{text:?}"
            );
        }
        tty.send("quit\n");
        tty.exit(0);
    }
    assert_eq!(count(&cli, &id), 1);
    assert_eq!(cli.expect_json(HIDDEN)["count"].as_i64(), Some(0));
    assert_eq!(remote_ref_oid(&remote), tip);
}

fn reject_changed_request(command: Command, action: &str, change: impl FnOnce()) {
    let mut tty = Terminal::start(command, None);
    tty.until(MENU);
    let send = if action == "ack" {
        tty.send("ack\n");
        tty.until(CONFIRM);
        "yes\n"
    } else {
        "snooze 30m\n"
    };
    change();
    tty.send(send);
    tty.until("no longer matches");
    tty.exit(1);
}

#[test]
fn both_actions_refresh_and_refuse_changed_remote_context() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    let remote = cli.init_named_board(sandbox.root(), "board", "ops", "msg");
    let id = routine(&cli);
    let writer = BoardCli::in_root(&sandbox, &sandbox.root().join("peer"));
    writer.expect_json(["board", "join", path_text(&remote), "--alias", "ops"]);
    for action in ["snooze", "ack"] {
        reject_changed_request(triage(&cli, &[]), action, || {
            writer.expect_json([
                "board",
                "reply",
                &id,
                "Revised",
                "--as",
                "alice",
                "--keep-awaiting",
            ]);
        });
        assert_eq!(cli.expect_json(HIDDEN)["count"].as_i64(), Some(0));
        assert_eq!(count(&cli, &id), count(&writer, &id));
    }
}

#[test]
fn an_overlapping_request_expires_the_review_before_snoozing() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    cli.init_named_board(sandbox.root(), "board", "ops", "msg");
    let id = routine(&cli);
    reject_changed_request(triage(&cli, &[]), "snooze", || {
        cli.expect_json([
            "board",
            "reply",
            &id,
            "One more question",
            "--as",
            "dana",
            "--ask",
            "bob",
        ]);
    });
    assert_eq!(cli.expect_json(HIDDEN)["count"].as_i64(), Some(0));
}

#[test]
fn both_actions_recheck_the_project_while_the_request_is_on_screen() {
    let (sandbox, machine) = crate::fresh_this_build_machine("reviewer");
    let cli = BoardCli::new(&sandbox, machine.checkout(), machine.home());
    let config = machine.checkout().join(".beadroll.json");
    let set = |project| {
        std::fs::write(
            &config,
            format!(r#"{{"workspace":"team","project":"{project}"}}"#),
        )
        .unwrap();
    };
    set("before");
    let remote = cli.init_named_board(sandbox.root(), "board", "ops", "msg");
    let id = routine(&cli);
    let tip = remote_ref_oid(&remote);
    for action in ["snooze", "ack"] {
        set("before");
        let mut command = triage(&cli, &[]);
        command.env_remove("BEAD_PROJECT");
        reject_changed_request(command, action, || set("after"));
    }
    set("before");
    let gate = Gate::new(&sandbox, "snooze-identity");
    let mut tty = paused_snooze(&cli, &machine, &gate, "snooze.before-lock");
    set("after");
    gate.open();
    tty.until("no longer matches");
    tty.exit(1);
    assert_eq!(count(&cli, &id), 1);
    assert_eq!(remote_ref_oid(&remote), tip);
    assert!(
        !store_dir_for(&cli.home, "ops")
            .join(layout::BOARD_SNOOZES)
            .exists()
    );
}

#[test]
fn a_failed_snooze_refresh_cannot_hide_a_cached_request() {
    let (sandbox, machine) = crate::fresh_this_build_machine("board");
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    cli.init_named_board(sandbox.root(), "board", "ops", "msg");
    routine(&cli);
    let cmd = pinned_triage(
        &cli,
        &machine,
        "fetch.result@nth(2)=error(REMOTE_UNREACHABLE);backoff@always=skip",
    );
    let mut tty = Terminal::start(cmd, None);
    assert!(tty.until(MENU).contains("snooze 30m"));
    tty.send("snooze 30m\n");
    tty.until("Could not refresh board ops for review");
    tty.exit(1);
    assert_eq!(cli.expect_json(HIDDEN)["count"].as_i64(), Some(0));
}

#[test]
fn ack_reports_a_local_receipt_and_stops_when_publication_fails() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    let remote = cli.init_named_board(sandbox.root(), "board", "ops", "msg");
    let ids = [routine(&cli), routine(&cli)];
    let tip = remote_ref_oid(&remote);
    let mut tty = Terminal::start(triage(&cli, &[]), None);
    let item = tty.until(MENU);
    tty.send("ack\n");
    tty.until(CONFIRM);
    executable(remote.join("hooks/pre-receive"), "#!/bin/sh\nexit 1\n");
    tty.send("yes\n");
    let output = tty.until("Publication unconfirmed");
    assert_eq!(output.matches("bead board sync --board ops").count(), 1);
    tty.exit(0);
    for id in ids {
        assert_eq!(count(&cli, &id), if item.contains(&id) { 2 } else { 1 });
    }
    assert_eq!(remote_ref_oid(&remote), tip);
}

#[test]
fn snooze_rechecks_registry_selection_under_the_store_lock() {
    let (sandbox, machine) = crate::fresh_this_build_machine("board");
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    cli.init_named_board(sandbox.root(), "board", "ops", "msg");
    routine(&cli);
    let gate = Gate::new(&sandbox, "snooze-check");
    let mut tty = paused_snooze(&cli, &machine, &gate, "snooze.before-lock");
    cli.expect_json(["board", "config", "--handle", "carol"]);
    gate.open();
    tty.until("no longer matches");
    tty.exit(1);
    assert_eq!(cli.expect_json(HIDDEN)["count"].as_i64(), Some(0));
}

#[test]
fn snooze_keeps_the_registry_selected_through_the_local_write() {
    use rustix::fs::{FlockOperation, flock};

    let (sandbox, machine) = crate::fresh_this_build_machine("board");
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    cli.init_named_board(sandbox.root(), "board", "ops", "msg");
    routine(&cli);
    let gate = Gate::new(&sandbox, "snooze-write");
    let mut tty = paused_snooze(&cli, &machine, &gate, "atomic-written:snoozes.json");
    let file = File::open(cli.store_path(layout::BOARD_REGISTRY_LOCK)).unwrap();
    let blocked = flock(&file, FlockOperation::NonBlockingLockExclusive);
    gate.open();
    tty.until("Review complete.");
    tty.exit(0);
    assert_eq!(blocked, Err(rustix::io::Errno::AGAIN));
    assert_eq!(cli.expect_json(HIDDEN)["count"].as_i64(), Some(1));
}

#[test]
fn ack_refuses_a_request_that_was_answered_while_confirming() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    cli.init_named_board(sandbox.root(), "board", "ops", "msg");
    let id = routine(&cli);
    let mut tty = Terminal::start(triage(&cli, &[]), None);
    tty.until(MENU);
    tty.send("ack\n");
    tty.until(CONFIRM);
    cli.expect_json(["board", "ack", &id, "--as", "bob"]);
    tty.send("yes\n");
    tty.until("no longer matches");
    tty.exit(1);
    assert_eq!(count(&cli, &id), 2);
}

#[test]
fn a_fork_warning_survives_a_snooze_refused_after_refresh() {
    use beadroll_test_support::board::rewrite_board_segments;

    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    let remote = cli.init_named_board(sandbox.root(), "board", "ops", "msg");
    let writer = BoardCli::in_root(&sandbox, &sandbox.root().join("peer"));
    let joined = writer.expect_json(["board", "join", path_text(&remote), "--alias", "ops"]);
    let replica = joined["replica"].as_str().unwrap();
    routine(&writer);
    let segment = store_dir_for(&writer.home, "ops")
        .join(layout::EVENTS)
        .join(replica)
        .join("000001.jsonl");
    let current = std::fs::read_to_string(segment).unwrap();
    let revised = current.replace("Read the report", "Check the revised report");
    let mut tty = Terminal::start(triage(&cli, &[]), None);
    assert!(tty.until(MENU).contains("Read the report"));
    rewrite_board_segments(
        &remote,
        "change the request on the foreign replica",
        &[(replica, &[revised.as_bytes()])],
    );
    tty.send("snooze 1h\n");
    let error = tty.until("no longer matches");
    assert_eq!(
        error.matches("Local copies were archived").count(),
        1,
        "{error}"
    );
    tty.exit(1);
    assert_eq!(cli.expect_json(HIDDEN)["count"].as_i64(), Some(0));
}

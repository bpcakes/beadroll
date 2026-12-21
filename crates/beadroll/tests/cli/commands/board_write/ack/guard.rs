use beadroll_test_support::git;

use super::*;

#[test]
fn a_rebind_after_refresh_cannot_acknowledge_a_request_on_the_new_remote() {
    let (sandbox, machine) = crate::fresh_this_build_machine("ack-rebind");
    let cli = board(&sandbox);
    let id = request(&cli, "bob");
    let original = sandbox.root().join("board.git");
    let mirror = sandbox.root().join("mirror.git");
    git(
        [
            "clone",
            "--mirror",
            path_text(&original),
            path_text(&mirror),
        ],
        Some(sandbox.root()),
    );
    let other = BoardCli::in_root(&sandbox, &sandbox.root().join("peer"));
    other.expect_json(["board", "join", path_text(&mirror), "--alias", "team"]);
    other.expect_json([
        "board", "escalate", &id, "--kind", "approval", "--as", "alice",
    ]);

    let gate = Gate::new(&sandbox, "rebind");
    let (run, _) = gate.run_at(
        "board.after-required-pull",
        cli.pinned(&machine, ["board", "ack", &id, "--as", "bob", "--json"]),
        || cli.expect_json(["board", "rebind", "team", path_text(&mirror)]),
    );
    run.assert_exit(1).assert_error_code("SYNC_CONFLICT");
    assert_eq!(thread(&cli, &id)["total_messages"].as_i64(), Some(1));
    cli.cmd(["board", "ack", &id, "--as", "bob"])
        .run_json()
        .assert_exit(1)
        .assert_error_code("VALIDATION");
    assert_eq!(thread(&cli, &id)["kind"].as_str(), Some("approval"));
    other.expect_json(["board", "sync"]);
    assert_eq!(thread(&other, &id)["total_messages"].as_i64(), Some(1));
}

#[test]
fn a_changed_registry_gives_tokenless_callers_a_retry_hint() {
    let (sandbox, machine) = crate::fresh_this_build_machine("ack-selection");
    let cli = board(&sandbox);
    let id = request(&cli, "bob");
    let gate = Gate::new(&sandbox, "registry-rewrite");
    let (run, _) = gate.run_at(
        "board.after-required-pull",
        cli.pinned(&machine, ["board", "ack", &id, "--as", "bob", "--json"]),
        || cli.expect_json(["board", "config", "--handle", "alice"]),
    );
    run.assert_exit(1).assert_error_code("EXPECTATION_MISMATCH");
    assert!(run.stderr.contains("retry"), "{run:?}");
    assert!(!run.stderr.contains("token"), "{run:?}");
    assert_eq!(thread(&cli, &id)["total_messages"].as_i64(), Some(1));
    assert_eq!(ack(&cli, &id, "bob")["changed"], Json::Bool(true));
}

#[test]
fn closed_threads_only_allow_no_op_receipts_if_the_request_is_gone() {
    let sandbox = crate::sandbox();
    let cli = board(&sandbox);
    for (command, status) in [("resolve", "resolved"), ("archive", "archived")] {
        let id = request(&cli, "bob");
        cli.expect_json(["board", command, &id, "--as", "alice"]);
        assert_eq!(ack(&cli, &id, "bob")["changed"], Json::Bool(false));
        cli.expect_json(["board", "ask", &id, "bob", "--as", "alice"]);
        let before = pending(&cli, "bob");
        assert_eq!(before["items"][0]["status"].as_str(), Some(status));
        let current = token(&cli, "bob");
        for extra in [&[][..], &["--expect-request", current.as_str()]] {
            let run = cli
                .cmd(
                    ["board", "ack", &id, "--as", "bob"]
                        .into_iter()
                        .chain(extra.iter().copied()),
                )
                .run_json();
            run.assert_exit(1).assert_error_code("VALIDATION");
            assert!(
                run.stderr.contains(status) && run.stderr.contains("reopen"),
                "{run:?}"
            );
        }
        assert_eq!(thread(&cli, &id)["total_messages"].as_i64(), Some(1));
        assert_eq!(pending(&cli, "bob"), before);
        cli.expect_json(["board", "ask", &id, "--clear", "--as", "alice"]);
    }
}

#[test]
fn a_routine_request_escalated_to_a_decision_stays_ineligible_after_a_kind_change() {
    let sandbox = crate::sandbox();
    let cli = board(&sandbox);
    for reason in ["decision", "approval"] {
        let id = request(&cli, "bob");
        for kind in [reason, "blocker"] {
            cli.expect_json(["board", "escalate", &id, "--kind", kind, "--as", "alice"]);
            reject_decision(&cli, &id);
        }
    }
}

#[test]
fn a_withdrawn_question_in_a_reply_still_rules_out_a_receipt() {
    let sandbox = crate::sandbox();
    let cli = board(&sandbox);
    let id = request(&cli, "bob");
    let question = cli.expect_json([
        "board",
        "reply",
        &id,
        "Release?",
        "--as",
        "alice",
        "--option",
        "a=Yes",
        "--option",
        "b=No",
        "--keep-awaiting",
    ]);
    reject_decision(&cli, &id);
    cli.expect_json([
        "board",
        "retract",
        question["id"].as_str().unwrap(),
        "--as",
        "alice",
    ]);
    assert_eq!(pending(&cli, "bob")["count"].as_i64(), Some(1));
    reject_decision(&cli, &id);
}

fn reject_decision(cli: &BoardCli<'_>, id: &str) {
    let before = thread(cli, id);
    let uid = before["uid"].as_str().unwrap();
    let run = cli.cmd(["board", "ack", id, "--as", "bob"]).run_json();
    run.assert_exit(1).assert_error_code("VALIDATION");
    assert!(run.stderr.contains(&format!(
        "bead board read --board team --thread {uid} --as bob"
    )));
    assert!(run.stderr.contains("--choose"));
    assert_eq!(thread(cli, id), before);
}

#[test]
fn a_standalone_ask_leaves_the_inbox_without_advancing_the_cursor() {
    let sandbox = crate::sandbox();
    let cli = board(&sandbox);
    let help = cli.run(["board", "ack", "--help"]);
    let text = help
        .assert_ok()
        .stdout
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        text.contains("does not advance your inbox cursor"),
        "{text}"
    );
    let opened = cli.expect_json(["board", "post", "notes", "Update", "--as", "alice"]);
    let id = opened["id"].as_str().unwrap();
    let request = cli.expect_json(["board", "ask", id, "bob", "--as", "alice"]);
    let visible = || {
        cli.expect_json(["board", "inbox", "--as", "bob", "--peek", "--local"])["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["uid"] == request["event_id"])
    };
    assert!(visible());
    let receipt = ack(&cli, id, "bob");
    assert_eq!(receipt["request_uid"], request["event_id"]);
    assert_eq!(receipt["thread_uid"], opened["uid"]);
    for key in [
        "reply_to_uid",
        "body",
        "reply_to",
        "await_added",
        "await_cleared",
    ] {
        assert!(receipt.get(key).is_none());
    }
    assert!(!visible());
    assert!(cursor_entries(&cli.store_path(&cli.board_dir_name("team"))).is_empty());
}

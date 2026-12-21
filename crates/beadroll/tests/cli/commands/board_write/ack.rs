mod guard;

use beadroll_test_support::{Gate, Json, Sandbox, json_find, parse_json, path_text};

use super::super::board_hook::cursor_entries;
use super::{BoardCli, init_board_env};

fn board(sandbox: &Sandbox) -> BoardCli<'_> {
    init_board_env(sandbox, sandbox.root(), "board", "team")
}

fn request(cli: &BoardCli<'_>, handles: &str) -> String {
    cli.expect_json([
        "board",
        "post",
        "general",
        "Read this",
        "--as",
        "alice",
        "--ask",
        handles,
    ])["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn ask_in_reply(cli: &BoardCli<'_>, id: &str, author: &str, handle: &str) -> Json {
    cli.expect_json([
        "board",
        "reply",
        id,
        "Follow up",
        "--as",
        author,
        "--keep-awaiting",
        "--ask",
        handle,
    ])
}

fn ack(cli: &BoardCli<'_>, id: &str, handle: &str) -> Json {
    cli.expect_json(["board", "ack", id, "--as", handle])
}

fn pending(cli: &BoardCli<'_>, handle: &str) -> Json {
    cli.expect_json(["board", "pending", "--as", handle, "--local"])
}

fn token(cli: &BoardCli<'_>, handle: &str) -> String {
    pending(cli, handle)["items"][0]["requests"][0]["token"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn thread(cli: &BoardCli<'_>, id: &str) -> Json {
    cli.expect_json(["board", "read", id, "--local"])["thread"].clone()
}

fn assert_receipts(after: &Json) {
    assert_eq!(after["status"].as_str(), Some("open"));
    let messages = after["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    for msg in &messages[1..] {
        assert_eq!(msg["body"].as_str(), Some("Acknowledged."));
        assert!(msg.get("choice").is_none());
    }
}

#[test]
fn one_receipt_per_local_handoff_leaves_the_thread_open_and_the_inbox_untouched() {
    let sandbox = crate::sandbox();
    let cli = board(&sandbox);
    let id = request(&cli, "bob");
    let inbox = ["board", "inbox", "--as", "bob", "--local", "--peek"];
    let unread = cli.expect_json(inbox);
    let original = thread(&cli, &id);
    assert_eq!(ack(&cli, &id, "carol")["changed"], Json::Bool(false));
    assert_eq!(thread(&cli, &id), original);
    let reviewed = token(&cli, "bob");
    let command = [
        "board",
        "ack",
        &id,
        "--as",
        "bob",
        "--expect-request",
        &reviewed,
    ];
    let saved = cli.expect_json(command);
    assert_eq!(saved["changed"], Json::Bool(true));
    assert_eq!(saved["publication"].as_str(), Some("confirmed"));
    assert_eq!(saved["await_answered"][0].as_str(), Some("explicit"));
    assert_eq!(saved["request_uid"], original["uid"]);
    assert_eq!(saved["reply_to_uid"], original["uid"]);
    let duplicate = cli.expect_json(command);
    assert_eq!(duplicate["changed"], Json::Bool(false));
    assert!(duplicate.get("uid").is_none());
    let receipt = ack(&cli, &id, "alice");
    assert_eq!(receipt["await_answered"][0].as_str(), Some("auto"));
    assert_eq!(receipt["reply_to_uid"], saved["uid"]);
    assert_eq!(ack(&cli, &id, "alice")["changed"], Json::Bool(false));
    assert_receipts(&thread(&cli, &id));
    let after_inbox = cli.expect_json(inbox);
    assert_eq!(after_inbox["items"][0]["uid"], unread["items"][0]["uid"]);
    assert_eq!(after_inbox["items"][1]["uid"], receipt["uid"]);
    assert!(cursor_entries(&cli.store_path(&cli.board_dir_name("team"))).is_empty());
}

#[test]
fn one_respondent_cannot_acknowledge_for_another_or_collapse_two_returns() {
    let sandbox = crate::sandbox();
    let cli = board(&sandbox);
    let id = request(&cli, "bob,carol");
    let first = cli.run(["board", "ack", &id, "--as", "bob", "--color", "never"]);
    assert!(
        first
            .assert_ok()
            .stdout
            .contains(&format!("Acknowledged {id} as bob"))
    );
    assert_eq!(pending(&cli, "bob")["count"].as_i64(), Some(0));
    assert_eq!(pending(&cli, "carol")["count"].as_i64(), Some(1));
    assert_eq!(ack(&cli, &id, "alice")["changed"], Json::Bool(false));
    ack(&cli, &id, "carol");
    let returned = pending(&cli, "alice");
    assert_eq!(
        returned["items"][0]["requests"].as_array().unwrap().len(),
        2
    );
    reject_ambiguous(&cli, &id, "alice");
}

fn reject_ambiguous(cli: &BoardCli<'_>, id: &str, handle: &str) {
    let before = thread(cli, id);
    let run = cli.cmd(["board", "ack", id, "--as", handle]).run_json();
    run.assert_exit(1).assert_error_code("AMBIGUOUS_TARGET");
    assert!(run.stderr.contains("--keep-awaiting"));
    assert_eq!(thread(cli, id), before);
}

#[test]
fn withdrawn_requests_are_ambiguous_until_permanently_replaced() {
    let sandbox = crate::sandbox();
    let cli = board(&sandbox);
    let root = cli.expect_json(["board", "post", "general", "Notes", "--as", "ann"]);
    let id = root["id"].as_str().unwrap();
    let a = ask_in_reply(&cli, id, "alice", "bob");
    ask_in_reply(&cli, id, "carol", "bob");
    reject_ambiguous(&cli, id, "bob");
    let withdraw = [
        "board",
        "retract",
        a["id"].as_str().unwrap(),
        "--as",
        "alice",
    ];
    cli.expect_json(withdraw);
    assert_eq!(
        pending(&cli, "bob")["items"][0]["requests"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    reject_ambiguous(&cli, id, "bob");
    let replacement = cli.expect_json(["board", "ask", id, "bob", "--as", "carol"]);
    let receipt = ack(&cli, id, "bob");
    assert_eq!(receipt["request_uid"], replacement["event_id"]);
    assert!(receipt.get("reply_to_uid").is_none());
    cli.expect_json(withdraw.into_iter().chain(["--undo"]));
    assert_eq!(pending(&cli, "alice")["count"].as_i64(), Some(0));
    assert_eq!(
        pending(&cli, "carol")["items"][0]["requests"][0]["message_uid"],
        receipt["uid"]
    );
    assert_eq!(pending(&cli, "bob")["count"].as_i64(), Some(0));
}

#[test]
fn acknowledging_a_return_leaves_an_unrelated_return_for_its_requester() {
    let sandbox = crate::sandbox();
    let cli = board(&sandbox);
    let id = request(&cli, "bob");
    let first = ack(&cli, &id, "bob");
    ask_in_reply(&cli, &id, "dana", "carol");
    let second = ack(&cli, &id, "carol");
    assert_eq!(ack(&cli, &id, "alice")["request_uid"], first["uid"]);
    assert_eq!(
        pending(&cli, "dana")["items"][0]["requests"][0]["message_uid"],
        second["uid"]
    );
    assert_eq!(ack(&cli, &id, "dana")["request_uid"], second["uid"]);
}

#[test]
fn an_automatic_receipt_cannot_cover_a_return_hidden_by_a_withdrawn_request() {
    let sandbox = crate::sandbox();
    let cli = board(&sandbox);
    let root = cli.expect_json(["board", "post", "general", "Notes", "--as", "alice"]);
    let id = root["id"].as_str().unwrap();
    let hidden = ask_in_reply(&cli, id, "alice", "bob");
    ack(&cli, id, "bob");
    let withdraw = [
        "board",
        "retract",
        hidden["id"].as_str().unwrap(),
        "--as",
        "alice",
    ];
    cli.expect_json(withdraw);
    ask_in_reply(&cli, id, "alice", "carol");
    ack(&cli, id, "carol");
    let reviewed = token(&cli, "alice");
    reject_ambiguous(&cli, id, "alice");
    cli.cmd([
        "board",
        "reply",
        id,
        "Reviewed",
        "--as",
        "alice",
        "--expect-request",
        &reviewed,
    ])
    .run_json()
    .assert_exit(1)
    .assert_error_code("AMBIGUOUS_TARGET");
    cli.expect_json(withdraw.into_iter().chain(["--undo"]));
    let requests = &pending(&cli, "alice")["items"][0]["requests"];
    assert_eq!(requests.as_array().unwrap().len(), 2);
    for name in ["bob", "carol"] {
        assert_eq!(
            json_find(requests, "requester", name)["handoff"].as_str(),
            Some("auto")
        );
    }
}

#[test]
fn a_new_ask_needs_a_fresh_token_and_retracting_a_receipt_reopens_the_request() {
    let sandbox = crate::sandbox();
    let cli = board(&sandbox);
    let id = request(&cli, "bob");
    let reviewed = token(&cli, "bob");
    let conditional = [
        "board",
        "ack",
        &id,
        "--as",
        "bob",
        "--expect-request",
        &reviewed,
    ];
    cli.expect_json(["board", "reply", &id, "More", "--as", "alice"]);
    cli.cmd(conditional)
        .run_json()
        .assert_exit(1)
        .assert_error_code("EXPECTATION_MISMATCH");
    let previous = token(&cli, "bob");
    let saved = ack(&cli, &id, "bob");
    cli.expect_json([
        "board",
        "retract",
        saved["id"].as_str().unwrap(),
        "--as",
        "bob",
    ]);
    assert_eq!(pending(&cli, "bob")["count"].as_i64(), Some(1));
    ack(&cli, &id, "bob");
    cli.expect_json(["board", "ask", &id, "bob", "--as", "alice"]);
    cli.cmd([
        "board",
        "ack",
        &id,
        "--as",
        "bob",
        "--expect-request",
        &previous,
    ])
    .run_json()
    .assert_exit(1)
    .assert_error_code("EXPECTATION_MISMATCH");
    let current = token(&cli, "bob");
    let saved = cli.expect_json([
        "board",
        "ack",
        &id,
        "--as",
        "bob",
        "--expect-request",
        &current,
    ]);
    assert_eq!(saved["changed"], Json::Bool(true));
    assert_eq!(ack(&cli, &id, "alice")["changed"], Json::Bool(true));
}

#[test]
fn decision_and_approval_history_exclude_receipts_even_after_escalating() {
    let sandbox = crate::sandbox();
    let cli = board(&sandbox);
    for extra in [
        &["--kind", "decision"][..],
        &["--kind", "Approval"],
        &["--option", "a=Yes", "--option", "b=No"],
    ] {
        let post = cli.expect_json(
            [
                "board", "post", "general", "Ship?", "--as", "alice", "--ask", "bob",
            ]
            .into_iter()
            .chain(extra.iter().copied()),
        );
        let id = post["id"].as_str().unwrap();
        for kind in [None, Some("approval"), Some("blocker")] {
            if let Some(kind) = kind {
                cli.expect_json(["board", "escalate", id, "--kind", kind, "--as", "alice"]);
            }
            let run = cli.cmd(["board", "ack", id, "--as", "bob"]).run_json();
            run.assert_exit(1).assert_error_code("VALIDATION");
            assert!(run.stderr.contains("--choose"));
        }
        assert_eq!(thread(&cli, id)["total_messages"].as_i64(), Some(1));
    }
}

#[test]
fn ack_requires_a_thread_and_only_accepts_a_review_token_and_identity_options() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    let schema = cli.expect_json(["schema", "board", "ack"]);
    let option = json_find(&schema["commands"][0]["args"], "name", "expect_request");
    assert_eq!(option["flags"][0].as_str(), Some("--expect-request"));
    for tail in [
        &[][..],
        &["thread", "--offline"],
        &["thread", "--ask", "bob"],
        &["thread", "text"],
        &["thread", "--expect-request", "--as", "bob"],
        &["thread", "--expect-request", "a", "--expect-request", "b"],
    ] {
        cli.cmd(["board", "ack"].into_iter().chain(tail.iter().copied()))
            .run_json()
            .assert_exit(2)
            .assert_error_code("USAGE");
    }
    assert!(!cli.home.exists());
}

fn peer<'s>(sandbox: &'s Sandbox) -> BoardCli<'s> {
    let cli = BoardCli::in_root(sandbox, &sandbox.root().join("peer"));
    let remote = sandbox.root().join("board.git");
    cli.expect_json(["board", "join", path_text(&remote), "--alias", "team"]);
    cli
}

#[test]
fn a_concurrent_unseen_ask_survives_the_receipt_and_only_the_observed_ask_returns() {
    let (sandbox, machine) = crate::fresh_this_build_machine("ack-race");
    let cli = board(&sandbox);
    let id = request(&cli, "bob");
    let other = peer(&sandbox);
    let gate = Gate::new(&sandbox, "after-local-receipt");
    let (run, later) = gate.run_at(
        "board.after-append",
        cli.pinned(&machine, ["board", "ack", &id, "--as", "bob", "--json"]),
        || ask_in_reply(&other, &id, "dana", "bob"),
    );
    assert_eq!(run.assert_json()["changed"], Json::Bool(true));
    cli.expect_json(["board", "sync"]);
    let due = pending(&cli, "bob");
    assert_eq!(due["items"][0]["requests"][0]["message_uid"], later["uid"]);
    assert_eq!(pending(&cli, "alice")["count"].as_i64(), Some(1));
    assert_eq!(pending(&cli, "dana")["count"].as_i64(), Some(0));
}

#[test]
fn two_replicas_can_send_concurrent_receipts_but_a_local_retry_adds_nothing() {
    let (sandbox, machine) = crate::fresh_this_build_machine("ack-pair");
    let cli = board(&sandbox);
    let id = request(&cli, "bob");
    let other = peer(&sandbox);
    let gate = Gate::new(&sandbox, "after-local-receipt");
    let (run, second) = gate.run_at(
        "board.after-append",
        cli.pinned(&machine, ["board", "ack", &id, "--as", "bob", "--json"]),
        || ack(&other, &id, "bob"),
    );
    let first = run.assert_json();
    assert_ne!(first["uid"], second["uid"]);
    assert_eq!(ack(&cli, &id, "bob")["changed"], Json::Bool(false));
    assert_eq!(thread(&cli, &id)["total_messages"].as_i64(), Some(3));
    reject_ambiguous(&cli, &id, "alice");
}

#[test]
fn acknowledgment_requires_a_successful_pull_and_preserves_a_locally_committed_receipt() {
    let (sandbox, machine) = crate::fresh_this_build_machine("ack-failure");
    let cli = board(&sandbox);
    let id = request(&cli, "bob");
    let args = ["board", "ack", &id, "--as", "bob", "--json"];
    cli.pinned(&machine, args)
        .failpoints("fetch.result=error(REMOTE_UNREACHABLE)")
        .run()
        .assert_exit(1)
        .assert_error_code("REMOTE_UNREACHABLE");
    assert_eq!(thread(&cli, &id)["total_messages"].as_i64(), Some(1));
    let result = cli
        .pinned(&machine, args)
        .failpoints("publish.result=error(REMOTE_REFUSED)")
        .run();
    let saved = result.assert_json();
    assert_eq!(saved["publication"].as_str(), Some("unconfirmed"));
    let warnings = parse_json(&result.stderr).unwrap();
    assert!(
        warnings["warning"]["message"]
            .as_str()
            .unwrap()
            .contains("bead board sync --board team")
    );
    assert_eq!(ack(&cli, &id, "bob")["changed"], Json::Bool(false));
    assert_eq!(thread(&cli, &id)["messages"][1]["uid"], saved["uid"]);
}

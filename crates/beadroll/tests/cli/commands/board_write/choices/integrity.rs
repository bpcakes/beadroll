use super::super::super::board_fixture::confirm_at_terminal;
use super::{choose, init_board_env, question, request, thread};
use beadroll_store::layout;
use beadroll_test_support::{Gate, ProcessGroup, Spawned, json_find, path_text};
use std::time::Duration;

#[test]
fn the_terminal_reviews_labels_and_requires_fresh_consent_for_the_selected_option() {
    let sandbox = crate::sandbox();
    let cli = init_board_env(&sandbox, sandbox.root(), "consent", "ops");
    let tid = &question(&cli, "bob");
    let args = [
        "board",
        "reply",
        tid.as_str(),
        "--as",
        "bob",
        "--choose",
        "ship",
    ];
    let (id, transcript) = confirm_at_terminal(&cli, &args, Some("no\n"), 1);
    assert!(id.is_empty());
    assert!(transcript.contains("Ship?"), "{transcript}");
    assert!(transcript.contains("2. [hold, recommended] Wait"));
    assert!(transcript.contains("as bob on ops with [ship] Release @all"));
    assert!(transcript.contains("choice not confirmed"));
    assert_eq!(thread(&cli, tid)["total_messages"].as_i64(), Some(1));
    let (id, _) = confirm_at_terminal(&cli, &args, Some("yes\n"), 0);
    let response = thread(&cli, tid);
    assert_eq!(response["messages"][1]["id"].as_str(), Some(id.as_str()));
    assert_eq!(
        response["messages"][1]["choice"]["key"].as_str(),
        Some("ship")
    );
}

#[test]
fn a_registry_replacement_after_selection_expires_the_response_before_append() {
    let (sandbox, machine) = crate::fresh_this_build_machine("choices");
    let cli = init_board_env(&sandbox, sandbox.root(), "rejoin", "ops");
    let tid = &question(&cli, "bob");
    let snapshot = cli
        .pinned(&machine, ["board", "pending", "--as", "bob", "--local"])
        .expect_json();
    let token = snapshot["items"][0]["requests"][0]["token"]
        .as_str()
        .unwrap();
    let limit = Duration::from_secs(10);
    let gate = Gate::new(&sandbox, "rejoin");
    let cmd = cli
        .pinned(
            &machine,
            choose(tid, "bob", "ship", token)
                .into_iter()
                .chain(["--json"]),
        )
        .failpoints(&gate.at("board.before-open"))
        .command();

    let mut child = Spawned::start(cmd, ProcessGroup::Inherited);
    child.wait_for(&gate.ready(), limit);
    cli.expect_json(["board", "leave", "ops"]);
    let remote = sandbox.root().join("rejoin.git");
    cli.expect_json(["board", "join", path_text(&remote), "--alias", "ops"]);
    gate.open();
    child
        .communicate(limit)
        .assert_exit(1)
        .assert_error_code("EXPECTATION_MISMATCH");
    assert_eq!(thread(&cli, tid)["total_messages"].as_i64(), Some(1));
}

#[test]
fn legacy_replay_cannot_transfer_an_answer_to_a_changed_question_or_recipient() {
    let sandbox = crate::sandbox();
    let cli = init_board_env(&sandbox, sandbox.root(), "history", "ops");
    let tid = &question(&cli, "bob");
    cli.expect_json(choose(tid, "bob", "ship", &request(&cli, tid, "bob")));
    let stores = cli.expect_json(["board", "list"]);
    let board = json_find(&stores["boards"], "alias", "ops");
    let replica = board["replica"].as_str().unwrap();
    let dir = cli.store_path(board["dir"].as_str().unwrap());
    let segment = dir.join("events").join(replica).join("000001.jsonl");
    let journal = std::fs::read_to_string(&segment).unwrap();
    for (old, new, recipient) in [
        ("Ship?", "Discard?", "bob"),
        ("recommend hold", "recommend ship", "bob"),
        (r#""awaiting":["bob"]"#, r#""awaiting":["carol"]"#, "carol"),
    ] {
        let changed = journal.replacen(old, new, 1);
        assert_ne!(changed, journal);
        std::fs::write(&segment, changed).unwrap();
        let _ = std::fs::remove_file(dir.join(layout::BOARD_PROJECTION));
        let state = thread(&cli, tid);
        assert_eq!(
            state["messages"][1]["choice_status"].as_str(),
            Some("mismatch")
        );
        assert!(state["messages"][1].get("choice").is_none());
        assert_eq!(state["awaiting"].as_array().unwrap().len(), 1);
        assert_eq!(state["awaiting"][0].as_str(), Some(recipient));
        assert_eq!(state, thread(&cli, tid));
    }
}

#[test]
fn a_malformed_choice_marker_keeps_the_ordinary_reply_semantics() {
    let sandbox = crate::sandbox();
    let cli = init_board_env(&sandbox, sandbox.root(), "literal", "ops");
    let tid = &question(&cli, "bob");
    let body = format!("Choice: ship unquoted\n[bead choice v1 {}]", "d".repeat(64));
    cli.expect_json(["board", "reply", tid, &body, "--as", "bob", "--to", tid]);
    let state = thread(&cli, tid);
    assert_eq!(state["awaiting"][0].as_str(), Some("alice"));
    assert!(state["messages"][1].get("choice_status").is_none());
    assert_eq!(state["messages"][1]["body"].as_str(), Some(body.as_str()));
}

#[test]
fn the_registry_selection_is_locked_through_a_guarded_append() {
    use rustix::fs::{FlockOperation, flock};

    let (sandbox, machine) = crate::fresh_this_build_machine("choices");
    let cli = init_board_env(&sandbox, sandbox.root(), "guard", "ops");
    let tid = &question(&cli, "bob");
    let token = &request(&cli, tid, "bob");
    let cmd = cli.pinned(
        &machine,
        choose(tid, "bob", "ship", token)
            .into_iter()
            .chain(["--json"]),
    );
    let (run, blocked) = Gate::new(&sandbox, "locked").run_at("board.after-append", cmd, || {
        let file = std::fs::File::open(cli.store_path(layout::BOARD_REGISTRY_LOCK)).unwrap();
        flock(&file, FlockOperation::NonBlockingLockExclusive)
    });
    run.assert_ok();
    assert_eq!(blocked, Err(rustix::io::Errno::AGAIN));
    assert_eq!(
        super::parse_json(&run.stdout).unwrap()["choice_status"].as_str(),
        Some("matches_question")
    );
}

#[test]
fn a_question_withdrawn_during_publication_does_not_confirm_a_handoff() {
    use rustix::fs::{FlockOperation, flock};

    let (sandbox, machine) = crate::fresh_this_build_machine("choices");
    let cli = init_board_env(&sandbox, sandbox.root(), "retry", "ops");
    let tid = &question(&cli, "bob");
    let reader = super::BoardCli::in_root(&sandbox, &sandbox.root().join("peer"));
    let remote = sandbox.root().join("retry.git");
    reader.expect_json([
        "board",
        "join",
        path_text(&remote),
        "--alias",
        "ops",
        "--default",
    ]);
    let token = &request(&reader, tid, "bob");
    let cmd = reader.pinned(
        &machine,
        choose(tid, "bob", "ship", token)
            .into_iter()
            .chain(["--json"]),
    );
    let (run, ()) = Gate::new(&sandbox, "publishing").run_at("push.before", cmd, || {
        let file = std::fs::File::open(reader.store_path(layout::BOARD_REGISTRY_LOCK)).unwrap();
        flock(&file, FlockOperation::NonBlockingLockExclusive).unwrap();
        cli.expect_json(["board", "retract", tid, "--as", "alice"]);
    });
    run.assert_ok();
    let doc = super::parse_json(&run.stdout).unwrap();
    assert_eq!(doc["publication"].as_str(), Some("confirmed"));
    assert_eq!(doc["choice_status"].as_str(), Some("unavailable"));
    assert!(doc.get("choice").is_none());
    assert!(doc["await_answered"].as_array().unwrap().is_empty());
    assert!(
        run.stderr.contains("EXPECTATION_MISMATCH"),
        "{}",
        run.stderr
    );
    let state = thread(&reader, tid);
    assert_eq!(state["total_messages"].as_i64(), Some(2));
    assert_eq!(state["messages"][1]["uid"], doc["uid"]);
}

#[test]
fn rekey_preserves_a_choice_on_a_reply_and_its_parent_chain() {
    let (sandbox, machine) = crate::fresh_this_build_machine("choices");
    let cli = init_board_env(&sandbox, sandbox.root(), "offline", "ops");
    let root = cli.expect_json([
        "board",
        "post",
        "release",
        "Plan",
        "--as",
        "alice",
        "--offline",
    ]);
    let tid = root["uid"].as_str().unwrap();
    cli.expect_json([
        "board",
        "reply",
        tid,
        "Release preview?",
        "--as",
        "alice",
        "--to",
        tid,
        "--ask",
        "bob",
        "--option",
        "ship=Release",
        "--option",
        "hold=Wait",
        "--offline",
    ]);
    let run = cli
        .pinned(
            &machine,
            choose(tid, "bob", "ship", &request(&cli, tid, "bob")),
        )
        .failpoints("publish.result=error(IO)")
        .run_json();
    run.assert_ok();
    assert_eq!(
        super::parse_json(&run.stdout).unwrap()["publication"].as_str(),
        Some("unconfirmed")
    );
    let before = thread(&cli, tid);
    assert_eq!(
        cli.expect_json(["board", "rekey"])["reemitted"].as_i64(),
        Some(3)
    );
    cli.expect_json(["board", "sync"]);
    let list = cli.expect_json(["board", "read", "release", "--local"]);
    let after = thread(&cli, list["threads"][0]["uid"].as_str().unwrap());
    let messages = &after["messages"];
    assert_eq!(messages.as_array().unwrap().len(), 3);
    for n in 0..3 {
        assert_ne!(before["messages"][n]["uid"], messages[n]["uid"]);
        assert_eq!(before["messages"][n]["body"], messages[n]["body"]);
    }
    assert_eq!(messages[1]["reply_to_uid"], messages[0]["uid"]);
    assert_eq!(messages[2]["choice"]["question_uid"], messages[1]["uid"]);
    assert_eq!(
        messages[2]["choice_status"].as_str(),
        Some("matches_question")
    );
}

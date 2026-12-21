mod effect;
mod integrity;
mod review;

use beadroll_test_support::{Json, parse_json};

use super::{BoardCli, init_board_env, publication::assert_publication_warning};

fn question(cli: &BoardCli<'_>, ask: &str) -> String {
    cli.expect_json([
        "board",
        "post",
        "release",
        "Ship?",
        "--as",
        "alice",
        "--kind",
        "decision",
        "--ask",
        ask,
        "--option",
        "ship=Release @all",
        "--option",
        "hold=Wait",
        "--recommend",
        "hold",
    ])["uid"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn thread(cli: &BoardCli<'_>, tid: &str) -> Json {
    cli.expect_json(["board", "read", tid, "--local"])["thread"].clone()
}

fn request(cli: &BoardCli<'_>, tid: &str, handle: &str) -> String {
    let doc = cli.expect_json(["board", "read", tid, "--as", handle, "--local"]);
    doc["thread"]["requests"][0]["token"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn choose<'a>(tid: &'a str, handle: &'a str, key: &'a str, token: &'a str) -> [&'a str; 9] {
    [
        "board",
        "reply",
        tid,
        "--as",
        handle,
        "--choose",
        key,
        "--expect-request",
        token,
    ]
}

#[test]
fn the_selected_key_answers_only_the_reviewed_request_and_never_resolves_the_thread() {
    let sandbox = crate::sandbox();
    let cli = init_board_env(&sandbox, sandbox.root(), "choose", "ops");
    let tid = &question(&cli, "bob,carol");
    let pending = cli.expect_json(["board", "pending", "--as", "bob", "--local"]);
    let token = pending["items"][0]["requests"][0]["token"]
        .as_str()
        .unwrap();
    let command = choose(tid, "bob", "ship", token);
    let response = cli.expect_json(command);
    assert_eq!(response["choice"]["key"].as_str(), Some("ship"));
    assert_eq!(response["choice"]["label"].as_str(), Some("Release @all"));
    assert_eq!(response["choice"]["question_uid"], Json::from(tid.as_str()));
    assert_eq!(response["reply_to_uid"], response["choice"]["question_uid"]);
    assert_eq!(response["await_answered"][0].as_str(), Some("explicit"));
    cli.cmd(command)
        .run_json()
        .assert_exit(1)
        .assert_error_code("EXPECTATION_MISMATCH");
    let first = thread(&cli, tid);
    assert_eq!(first["status"].as_str(), Some("open"));
    assert_eq!(first["total_messages"].as_i64(), Some(2));
    assert_eq!(
        first["awaiting"].as_array().unwrap(),
        &[Json::from("carol")]
    );
    let msg = &first["messages"][1];
    assert_eq!(msg["choice_status"].as_str(), Some("matches_question"));
    assert_eq!(msg["choice"], response["choice"]);
    assert!(msg["mentions"].as_array().unwrap().is_empty());
    assert!(msg["body"].as_str().unwrap().starts_with("Choice: ship "));
    assert!(
        cli.run(["board", "read", tid, "--local"])
            .assert_ok()
            .stdout
            .contains("Choice [ship] Release @all")
    );
    let other = cli.expect_json(choose(tid, "carol", "hold", &request(&cli, tid, "carol")));
    let second = thread(&cli, tid);
    for msg in &second["messages"].as_array().unwrap()[1..] {
        assert_eq!(msg["choice_status"].as_str(), Some("conflict"));
    }
    cli.expect_json([
        "board",
        "retract",
        other["id"].as_str().unwrap(),
        "--as",
        "carol",
    ]);
    let third = thread(&cli, tid);
    assert_eq!(
        third["messages"][1]["choice_status"].as_str(),
        Some("matches_question")
    );
    assert!(third["messages"][2].get("choice").is_none());
}

#[test]
fn ambiguous_withdrawn_or_changed_requests_require_fresh_review_before_answering() {
    let sandbox = crate::sandbox();
    let cli = init_board_env(&sandbox, sandbox.root(), "changed", "ops");
    let tid = &question(&cli, "bob,carol");
    let original = &request(&cli, tid, "bob");
    cli.cmd(choose(tid, "carol", "ship", original))
        .run_json()
        .assert_exit(1)
        .assert_error_code("EXPECTATION_MISMATCH");
    cli.expect_json(["board", "reply", tid, "New information", "--as", "dana"]);
    cli.cmd(choose(tid, "bob", "ship", original))
        .run_json()
        .assert_exit(1)
        .assert_error_code("EXPECTATION_MISMATCH");
    let other = cli.expect_json([
        "board",
        "reply",
        tid,
        "Second request",
        "--as",
        "dana",
        "--ask",
        "bob",
    ]);
    let retract = [
        "board",
        "retract",
        other["id"].as_str().unwrap(),
        "--as",
        "dana",
    ];
    for step in 0..3 {
        if step == 1 {
            cli.expect_json(retract);
        } else if step == 2 {
            cli.expect_json(retract.into_iter().chain(["--undo"]));
        }
        let current = &request(&cli, tid, "bob");
        cli.cmd(choose(tid, "bob", "ship", current))
            .run_json()
            .assert_exit(1)
            .assert_error_code("AMBIGUOUS_TARGET");
        assert_eq!(thread(&cli, tid)["total_messages"].as_i64(), Some(3));
    }
    cli.expect_json(["board", "ask", tid, "--clear", "--as", "alice"]);
    cli.expect_json(["board", "ask", tid, "bob", "--as", "alice"]);
    let response = cli.expect_json(choose(tid, "bob", "hold", &request(&cli, tid, "bob")));
    assert_eq!(response["reply_to_uid"].as_str(), Some(tid.as_str()));
    assert_eq!(
        thread(&cli, tid)["awaiting"].as_array().unwrap(),
        &[Json::from("alice")]
    );
}

#[test]
fn the_guard_requires_an_exact_source_key_and_current_request() {
    let sandbox = crate::sandbox();
    let cli = init_board_env(&sandbox, sandbox.root(), "source", "ops");
    let post = cli.expect_json(["board", "post", "qa", "Build", "--as", "dana"]);
    let tid = post["uid"].as_str().unwrap();
    let reply = cli.expect_json([
        "board",
        "reply",
        tid,
        "Ready?",
        "--as",
        "alice",
        "--ask",
        "bob",
        "--option",
        "go=Proceed",
        "--option",
        "stop=Stop",
    ]);
    let token = &request(&cli, tid, "bob");
    let command = choose(tid, "bob", "go", token);
    let incompatible = ["--offline", "--keep-awaiting", "--clear-awaiting", "text"];
    for flag in incompatible {
        cli.cmd(command.into_iter().chain([flag]))
            .run_json()
            .assert_exit(2)
            .assert_error_code("USAGE");
    }
    cli.cmd(&command[..7])
        .run_json()
        .assert_exit(2)
        .assert_error_code("USAGE");
    cli.cmd(choose(tid, "bob", "1", token))
        .run_json()
        .assert_exit(1)
        .assert_error_code("VALIDATION");
    cli.cmd(command.into_iter().chain(["--to", tid]))
        .run_json()
        .assert_exit(1)
        .assert_error_code("VALIDATION");
    cli.cmd([
        "board",
        "reply",
        tid,
        "agree",
        "--as",
        "bob",
        "--expect-request",
        token,
    ])
    .run_json()
    .assert_exit(1)
    .assert_error_code("VALIDATION");
    let mid = reply["id"].as_str().unwrap();
    let chosen = cli.expect_json(command.into_iter().chain(["--to", mid]));
    assert_eq!(chosen["choice"]["question_uid"], reply["uid"]);
    assert_eq!(chosen["reply_to_uid"], reply["uid"]);
    assert_eq!(thread(&cli, tid)["total_messages"].as_i64(), Some(3));
    let retract = ["board", "retract", mid, "--as", "alice"];
    cli.expect_json(retract);
    let hidden = thread(&cli, tid);
    assert_eq!(
        hidden["messages"][2]["choice_status"].as_str(),
        Some("unavailable")
    );
    assert!(hidden["messages"][2].get("choice").is_none());
    cli.expect_json(retract.into_iter().chain(["--undo"]));
    assert_eq!(
        thread(&cli, tid)["messages"][2]["choice_status"].as_str(),
        Some("matches_question")
    );
}

#[test]
fn a_prewrite_refresh_is_mandatory_and_a_lost_push_reply_keeps_one_durable_choice() {
    let (sandbox, machine) = crate::fresh_this_build_machine("choices");
    let cli = init_board_env(&sandbox, sandbox.root(), "lost", "ops");
    let tid = &question(&cli, "bob");
    let token = &request(&cli, tid, "bob");
    let command = choose(tid, "bob", "ship", token);
    let attempt = |injection| {
        cli.pinned(&machine, command)
            .failpoints(injection)
            .run_json()
    };
    attempt("fetch.result=error(REMOTE_UNREACHABLE)")
        .assert_exit(1)
        .assert_error_code("REMOTE_UNREACHABLE");
    assert_eq!(thread(&cli, tid)["total_messages"].as_i64(), Some(1));
    let lost = attempt("push.reply=fail-reply");
    assert_publication_warning(&lost, "unknown", "REMOTE_UNREACHABLE");
    let result = parse_json(&lost.stdout).unwrap();
    assert_eq!(result["choice"]["key"].as_str(), Some("ship"));
    cli.expect_json(["board", "sync"]);
    cli.cmd(command)
        .run_json()
        .assert_exit(1)
        .assert_error_code("EXPECTATION_MISMATCH");
    let state = thread(&cli, tid);
    assert_eq!(state["total_messages"].as_i64(), Some(2));
    assert_eq!(state["messages"][1]["uid"], result["uid"]);
}

#[test]
fn guarded_plain_replies_preserve_the_source_and_reject_a_stale_request() {
    let sandbox = crate::sandbox();
    let cli = init_board_env(&sandbox, sandbox.root(), "plain", "ops");
    let post = cli.expect_json(["board", "post", "qa", "Build", "--as", "dana"]);
    let tid = post["uid"].as_str().unwrap();
    let source = cli.expect_json([
        "board", "reply", tid, "Ready?", "--as", "alice", "--ask", "bob",
    ]);
    let token = &request(&cli, tid, "bob");
    let reply = [
        "board",
        "reply",
        tid,
        "Yes",
        "--as",
        "bob",
        "--expect-request",
        token,
    ];
    for flag in ["--offline", "--keep-awaiting", "--clear-awaiting"] {
        cli.cmd(reply.into_iter().chain([flag]))
            .run_json()
            .assert_exit(2)
            .assert_error_code("USAGE");
    }
    cli.cmd(reply.into_iter().chain(["--to", tid]))
        .run_json()
        .assert_exit(1)
        .assert_error_code("VALIDATION");
    let answered = cli.expect_json(reply);
    assert_eq!(answered["reply_to_uid"], source["uid"]);
    assert!(answered.get("choice").is_none());
    cli.cmd(reply)
        .run_json()
        .assert_exit(1)
        .assert_error_code("EXPECTATION_MISMATCH");
}

#[test]
fn multiple_questions_including_retracted_ones_cannot_be_chosen_by_accident() {
    let sandbox = crate::sandbox();
    let cli = init_board_env(&sandbox, sandbox.root(), "two", "ops");
    let tid = &question(&cli, "bob");
    let second = cli.expect_json([
        "board",
        "reply",
        tid,
        "Second?",
        "--as",
        "alice",
        "--option",
        "go=Proceed",
        "--option",
        "stop=Stop",
    ]);
    let respond = || {
        let token = &request(&cli, tid, "bob");
        cli.cmd(choose(tid, "bob", "ship", token))
            .run_json()
            .assert_exit(1)
            .assert_error_code("VALIDATION");
    };
    respond();
    cli.expect_json([
        "board",
        "retract",
        second["uid"].as_str().unwrap(),
        "--as",
        "alice",
    ]);
    respond();
}

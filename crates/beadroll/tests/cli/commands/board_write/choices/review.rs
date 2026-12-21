use std::process::Stdio;
use std::time::Duration;

use beadroll_test_support::{exited_within, parse_json};

use super::super::super::board_fixture::{ReapOnDrop, confirm_at_terminal};
use super::{BoardCli, choose, init_board_env, question, request, thread};

fn review(cli: &BoardCli<'_>, tid: &str, handle: &str) -> String {
    let args = ["board", "reply", tid, "--as", handle, "--choose", "ship"];
    let (id, transcript) = confirm_at_terminal(cli, &args, Some("no\n"), 1);
    assert!(id.is_empty());
    assert_eq!(transcript.matches("Type yes").count(), 1);
    transcript
}

#[test]
fn the_review_distinguishes_a_standalone_request_from_the_original_question() {
    let sandbox = crate::sandbox();
    let cli = init_board_env(&sandbox, sandbox.root(), "standalone", "ops");
    let tid = &question(&cli, "bob");
    cli.expect_json(["board", "ask", tid, "--clear", "--as", "alice"]);
    cli.expect_json(["board", "ask", tid, "bob", "--as", "dana"]);
    cli.expect_json(["board", "escalate", tid, "--as", "alice"]);
    let doc = cli.expect_json(["board", "read", tid, "--as", "bob", "--local"]);
    let event = doc["thread"]["requests"][0]["event_uid"].as_str().unwrap();
    assert_ne!(event, tid.as_str());
    let shown = review(&cli, tid, "bob");
    for expected in [
        "[blocker · open]",
        "Standalone ask by dana",
        &format!("Request event {event}"),
        "This answers dana",
        &format!("Reply to {tid} as bob on ops with [ship] Release @all"),
    ] {
        assert!(shown.contains(expected), "{shown}");
    }
    assert_eq!(thread(&cli, tid)["total_messages"].as_i64(), Some(1));
}

#[test]
fn the_review_identifies_a_reply_question_and_escapes_its_text_and_selected_label() {
    let sandbox = crate::sandbox();
    let cli = init_board_env(&sandbox, sandbox.root(), "source", "ops");
    let opened = cli.expect_json(["board", "post", "release", "Review", "--as", "dana"]);
    let tid = opened["uid"].as_str().unwrap();
    let reply = cli.expect_json([
        "board",
        "reply",
        tid,
        "Ship?\x1b[2J",
        "--as",
        "alice",
        "--ask",
        "bob",
        "--option",
        "ship=Release\x1b[31m",
        "--option",
        "hold=Wait",
    ]);
    let uid = reply["uid"].as_str().unwrap();
    let id = reply["id"].as_str().unwrap();
    let shown = review(&cli, tid, "bob");
    assert!(
        shown.contains(&format!("Requested by alice in {id}")),
        "{shown}"
    );
    assert!(shown.contains(&format!("Request event {uid}  Question {id}")));
    assert!(shown.contains("Ship?\\x1b[2J"));
    assert!(shown.contains(&format!(
        "Reply to {uid} as bob on ops with [ship] Release\\x1b[31m"
    )));
    assert!(!shown.contains("\x1b[2J"));
    assert!(!shown.contains("Release\x1b[31m"));
}

#[test]
fn earlier_conflicting_answers_and_the_direct_request_are_visible_before_consent() {
    let sandbox = crate::sandbox();
    let cli = init_board_env(&sandbox, sandbox.root(), "conflict", "ops");
    let tid = &question(&cli, "bob,carol,dana");
    for (handle, key) in [("bob", "ship"), ("carol", "hold")] {
        cli.expect_json(choose(tid, handle, key, &request(&cli, tid, handle)));
    }
    let shown = review(&cli, tid, "dana");
    for expected in [
        "Requested by alice in ",
        "Conflicting choices for this question",
        "Choice [ship] Release @all",
        "Choice [hold] Wait",
    ] {
        assert!(shown.contains(expected), "{shown}");
    }
    assert!(!shown.contains("[bead choice v1"));
}

#[test]
fn unverifiable_choices_keep_their_literal_text_alongside_the_warning() {
    let sandbox = crate::sandbox();
    let cli = init_board_env(&sandbox, sandbox.root(), "unverified", "ops");
    let first = &question(&cli, "bob");
    cli.expect_json(choose(first, "bob", "ship", &request(&cli, first, "bob")));
    let doc = thread(&cli, first);
    let body = doc["messages"][1]["body"].as_str().unwrap();
    let other = &question(&cli, "bob,carol");
    cli.expect_json(["board", "reply", other, body, "--as", "bob", "--to", other]);
    let check = |shown: &str, warning: &str| {
        assert!(shown.contains(warning), "{shown}");
        assert!(body.lines().all(|line| shown.contains(line)), "{shown}");
    };
    let mismatch = "This choice does not match the question.";
    check(&review(&cli, other, "carol"), mismatch);
    let read = cli.run(["board", "read", other, "--local"]);
    check(&read.assert_ok().stdout, mismatch);
    cli.expect_json(["board", "retract", first, "--as", "alice"]);
    let read = cli.run(["board", "read", first, "--local"]);
    check(&read.assert_ok().stdout, "The question is unavailable.");
}

#[test]
fn a_write_identity_and_a_successful_refresh_are_required_before_confirmation() {
    let sandbox = crate::sandbox();
    let cli = init_board_env(&sandbox, sandbox.root(), "refresh", "ops");
    let tid = &question(&cli, "bob");
    let args = [
        "board",
        "reply",
        tid.as_str(),
        "--actor",
        "Bob",
        "--choose",
        "ship",
    ];
    let (_, shown) = confirm_at_terminal(&cli, &args, None, 1);
    assert!(shown.contains("invalid board handle"), "{shown}");
    assert!(shown.contains("--actor"), "{shown}");
    assert!(!shown.contains("Ship?"));

    let root = sandbox.root();
    std::fs::rename(root.join("refresh.git"), root.join("away.git")).unwrap();
    let args = [
        "board",
        "reply",
        tid.as_str(),
        "--as",
        "bob",
        "--choose",
        "ship",
    ];
    let (_, shown) = confirm_at_terminal(&cli, &args, None, 1);
    assert!(
        shown.contains("Could not refresh board ops for review (CONFIG)")
            && shown.contains("local board remote path does not exist"),
        "{shown}"
    );
    assert!(!shown.contains("showing local state"));
    assert!(!shown.contains("Ship?"));
    assert_eq!(thread(&cli, tid)["total_messages"].as_i64(), Some(1));
}

#[test]
fn guarded_text_suggests_a_choice_only_for_a_single_eligible_question() {
    let sandbox = crate::sandbox();
    let cli = init_board_env(&sandbox, sandbox.root(), "eligibility", "ops");
    let tid = &question(&cli, "bob");
    let reply = || {
        let token = request(&cli, tid, "bob");
        let run = cli
            .cmd([
                "board",
                "reply",
                tid,
                "yes",
                "--as",
                "bob",
                "--expect-request",
                &token,
            ])
            .run_json();
        run.assert_exit(1).assert_error_code("VALIDATION");
        run.stderr
    };
    assert!(reply().contains("--choose KEY"));
    cli.expect_json([
        "board", "reply", tid, "Other?", "--as", "alice", "--option", "a=Yes", "--option", "b=No",
    ]);
    let error = reply();
    assert!(!error.contains("--choose"), "{error}");
    assert!(error.contains("--keep-awaiting"), "{error}");
}

#[test]
fn incompatible_guarded_replies_fail_before_file_input_link_lookup_or_stdin() {
    let sandbox = crate::sandbox();
    let cli = init_board_env(&sandbox, sandbox.root(), "flags", "ops");
    let tid = &question(&cli, "bob");
    let args = [
        "board",
        "reply",
        tid.as_str(),
        "--as",
        "bob",
        "--expect-request",
        "review",
    ];
    for flags in [
        &["--offline"][..],
        &["--keep-awaiting"],
        &["--clear-awaiting"],
        &["--ask", "carol"],
    ] {
        let run = cli
            .cmd(
                args.into_iter()
                    .chain(["--file", "missing.txt"])
                    .chain(flags.iter().copied()),
            )
            .run_json();
        run.assert_exit(2).assert_error_code("USAGE");
        assert!(run.stderr.contains("--expect-request"));
    }
    let linked: Vec<_> = args
        .into_iter()
        .chain(["yes", "--offline", "--issue", "app-123"])
        .collect();
    let (_, shown) = confirm_at_terminal(&cli, &linked, None, 2);
    assert!(shown.contains("--expect-request"), "{shown}");

    let (reader, writer) = std::io::pipe().unwrap();
    let child = cli
        .cmd(
            args.into_iter()
                .chain(["--file", "-", "--json", "--offline"]),
        )
        .command()
        .stdin(reader)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut child = ReapOnDrop::new(child);
    let status = exited_within(child.as_mut(), Duration::from_secs(5))
        .expect("guarded reply validation should not wait for EOF");
    drop(writer);
    assert_eq!(status.code(), Some(2));
    let stderr = std::io::read_to_string(child.as_mut().stderr.take().unwrap()).unwrap();
    let doc = parse_json(&stderr).unwrap();
    assert_eq!(doc["error"]["code"].as_str(), Some("USAGE"));
}

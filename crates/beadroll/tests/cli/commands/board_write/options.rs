use std::process::Stdio;
use std::time::Duration;

use beadroll_core::board::{BOARD_MAX_BODY_BYTES, INBOX_BODY_BUDGET_BYTES};
use beadroll_store::layout;
use beadroll_test_support::{Json, exited_within, json_find, parse_json, path_text};
use unicode_width::UnicodeWidthStr as _;

use super::super::board_fixture::ReapOnDrop;
use super::{BoardCli, init_board_env};

const OFFER: [&str; 6] = [
    "--option",
    "ship=Send to @all 👩‍💻 = 東京\x1b[31m",
    "--option",
    "hold=Wait\nfor QA",
    "--recommend",
    "hold",
];

#[test]
fn malformed_options_and_recommendations_do_not_append_any_messages() {
    let sandbox = crate::sandbox();
    let cli = init_board_env(&sandbox, sandbox.root(), "invalid", "team");
    let post = [
        "board",
        "post",
        "qa",
        "What next?",
        "--as",
        "alice",
        "--json",
    ];
    for args in [
        &["--option", "--offline"][..],
        &["--recommend", "later"],
        &["--option", "a=A", "--recommend", "--offline"],
        &[
            "--option",
            "a=A",
            "--option",
            "b=B",
            "--recommend",
            "b",
            "--recommend",
            "a",
        ],
    ] {
        cli.run(post.into_iter().chain(args.iter().copied()))
            .assert_exit(2)
            .assert_error_code("USAGE");
    }

    for args in [
        &["--option", "one"][..],
        &["--option", "one=A"],
        &["--option", "one=A", "--option", "one=B"],
        &["--option", "one=A", "--option", "=B"],
        &["--option", "one=A", "--option", "2=B"],
        &["--option", "one=A", "--option", "two=\t "],
        &[
            "--option",
            "one=A",
            "--option",
            "two=\u{200b}",
            "--recommend",
            "two",
        ],
        &["--option", "one=A", "--option", "two=A\u{202e}B"],
        &[
            "--option",
            "one=A",
            "--option",
            "two=B",
            "--recommend",
            "unknown",
        ],
    ] {
        cli.run(post.into_iter().chain(args.iter().copied()))
            .assert_exit(1)
            .assert_error_code("VALIDATION");
    }
    let read = cli.expect_json(["board", "read", "qa", "--local"]);
    assert_eq!(read["total"], Json::from(0));
}

#[test]
fn invalid_options_report_cli_advice_before_opening_a_file_or_waiting_for_stdin() {
    let sandbox = crate::sandbox();
    let cli = init_board_env(&sandbox, sandbox.root(), "input", "team");
    let post = cli.expect_json(["board", "post", "qa", "What next?", "--as", "amy", "--o"]);
    assert_eq!(post["publication"], Json::from("unconfirmed"));
    let uid = post["uid"].as_str().unwrap();
    for (command, target) in [("post", "qa"), ("reply", uid)] {
        let args = [
            "board", command, target, "--as", "amy", "--o", "--json", "--file",
        ];
        let missing = cli.run(args.into_iter().chain([
            "absent.txt",
            "--option",
            "a=A",
            "--option",
            "b=B",
            "--recommend",
            "missing",
        ]));
        missing.assert_exit(1).assert_error_code("VALIDATION");
        let doc = parse_json(&missing.stderr).unwrap();
        assert!(
            doc["error"]["hint"]
                .as_str()
                .unwrap()
                .contains("--recommend")
        );

        let (reader, writer) = std::io::pipe().unwrap();
        let child = cli
            .cmd(args.into_iter().chain(["-", "--op", "a=A"]))
            .command()
            .stdin(reader)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut child = ReapOnDrop::new(child);
        let status = exited_within(child.as_mut(), Duration::from_secs(5))
            .expect("option validation should not wait for EOF");
        drop(writer);
        assert_eq!(status.code(), Some(1));
        let stderr = std::io::read_to_string(child.as_mut().stderr.take().unwrap()).unwrap();
        let doc = parse_json(&stderr).unwrap();
        assert_eq!(doc["error"]["code"], Json::from("VALIDATION"));
        assert!(
            doc["error"]["hint"]
                .as_str()
                .unwrap()
                .contains("--option KEY=LABEL")
        );
    }
}

#[test]
fn short_and_long_structured_previews_signal_options_within_the_first_line_budget() {
    let sandbox = crate::sandbox();
    let cli = init_board_env(&sandbox, sandbox.root(), "previews", "team");
    let long = "漢".repeat(75);
    for text in ["Send?", long.as_str(), "Details\nnext line"] {
        let mut args = vec![
            "board",
            "post",
            "qa",
            text,
            "--ask",
            "bob",
            "--as",
            "amy",
            "--offline",
        ];
        args.extend(OFFER);
        cli.expect_json(args);
    }
    for args in [
        &["board", "read", "qa", "--local"][..],
        &["board", "pending", "--as", "bob", "--local"],
    ] {
        let output = cli.run(args);
        let lines: Vec<_> = output.assert_ok().stdout.lines().map(str::trim).collect();
        assert!(lines.contains(&"[2 options] Send?"), "{lines:?}");
        assert!(lines.contains(&"[2 options] Details..."), "{lines:?}");
        let wide = lines
            .iter()
            .find(|line| line.starts_with("[2 options] 漢"))
            .unwrap();
        assert!(wide.ends_with("...") && wide.width() <= 120);
        assert!(!output.stdout.contains("[bead board v1]"));
    }
}

#[test]
fn ordered_choices_keep_exact_labels_without_adding_mentions_or_accepting_a_recommendation() {
    let sandbox = crate::sandbox();
    let cli = init_board_env(&sandbox, sandbox.root(), "choices", "team");
    let post = [
        "board",
        "post",
        "qa",
        "Send?",
        "--as",
        "alice",
        "--ask",
        "bob",
        "--offline",
    ];
    let opened = cli.expect_json(post.into_iter().chain(OFFER));
    let uid = opened["uid"].as_str().unwrap();
    assert_eq!(opened["awaiting"], Json::from(vec!["bob"]));
    assert_eq!(opened["options"][0]["key"], Json::from("ship"));
    assert_eq!(
        opened["options"][0]["label"],
        Json::from("Send to @all 👩‍💻 = 東京\x1b[31m")
    );
    assert_eq!(opened["options"][1]["key"], Json::from("hold"));
    assert_eq!(opened["options"][1]["label"], Json::from("Wait\nfor QA"));
    assert_eq!(opened["recommend"], Json::from("hold"));

    let read = cli.expect_json(["board", "read", uid, "--local"]);
    let message = &read["thread"]["messages"][0];
    assert_eq!(message["mentions"].as_array().unwrap().len(), 0);
    assert!(!message["body"].as_str().unwrap().contains("@all"));
    assert_eq!(message["options"], opened["options"]);
    assert_eq!(message["recommend"], opened["recommend"]);
    assert_question_views(&cli, uid, &opened);
}

fn assert_question_views(cli: &BoardCli<'_>, uid: &str, opened: &Json) {
    for (command, key) in [
        (&["read", "qa"][..], "threads"),
        (&["pending", "--as", "bob"], "items"),
        (&["inbox", "--peek", "--as", "bob"], "items"),
    ] {
        let rows = cli.expect_json(["board"].into_iter().chain(command.iter().copied()).chain([
            "--local",
            "--fields",
            "options,recommend",
        ]));
        assert_eq!(rows[key][0]["options"], opened["options"]);
        assert_eq!(rows[key][0]["recommend"], opened["recommend"]);
    }

    let wait = [
        "board",
        "wait",
        "--inbox",
        "--as",
        "bob",
        "--local",
        "--timeout",
        "2s",
    ];
    let events = cli.expect_json(wait);
    assert_eq!(events["events"][0]["options"], opened["options"]);
    for command in [
        &["board", "read", uid, "--local"][..],
        &["board", "inbox", "--peek", "--as", "bob", "--local"],
        &wait,
    ] {
        let output = cli.run(command);
        output.assert_ok();
        assert!(!output.stdout.contains('\x1b'));
        assert!(!output.stdout.contains("[bead board v1]"));
        assert!(
            output
                .stdout
                .contains("1. [ship] Send to @all 👩‍💻 = 東京\\x1b[31m")
        );
        assert!(
            output
                .stdout
                .contains("2. [hold, recommended] Wait\\x0afor QA")
        );
    }
    let prime = cli
        .cmd(["board", "prime", "--local", "--as", "bob"])
        .run_json();
    assert!(!prime.assert_ok().stdout.contains("Send to"));
}

#[test]
fn rekey_and_cold_replay_preserve_post_and_reply_options_and_respect_retractions() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    let remote = cli.init_named_board(sandbox.root(), "questions", "team", "msg");
    let args = ["board", "post", "qa", "Send?", "--as", "alice", "--offline"];
    let opened = cli.expect_json(args.into_iter().chain(OFFER));
    let uid = opened["uid"].as_str().unwrap();
    let reply = cli.expect_json([
        "board",
        "reply",
        uid,
        "When?",
        "--to",
        uid,
        "--as",
        "bob",
        "--offline",
        "--option",
        "am=Morning",
        "--option",
        "pm=Afternoon",
    ]);
    assert!(reply.get("recommend").is_none());
    assert_eq!(reply["options"][1]["label"], Json::from("Afternoon"));
    let before = cli.expect_json(["board", "read", uid, "--local"]);
    let rekey = cli.expect_json(["board", "rekey"]);
    assert_eq!(rekey["reemitted"], Json::from(2));
    cli.expect_json(["board", "sync"]);
    let peer = BoardCli::in_root(&sandbox, &sandbox.root().join("peer"));
    peer.expect_json(["board", "join", path_text(&remote), "--alias", "other"]);
    peer.expect_json(["board", "sync"]);
    let list = peer.expect_json(["board", "read", "qa", "--local"]);
    let tid = list["threads"][0]["uid"].as_str().unwrap();
    assert_ne!(uid, tid);
    let read = || peer.expect_json(["board", "read", tid, "--local"]);
    let warm = read();
    let cache = peer
        .store_path(&peer.board_dir_name("other"))
        .join(layout::BOARD_PROJECTION);
    std::fs::remove_file(cache).unwrap();
    assert_eq!(warm, read());
    let messages = &warm["thread"]["messages"];
    for i in [0, 1] {
        for field in ["body", "options", "recommend"] {
            assert_eq!(messages[i][field], before["thread"]["messages"][i][field]);
        }
    }
    assert_eq!(messages[1]["reply_to_uid"], Json::from(tid));
    for (i, actor) in [(1, "bob"), (0, "alice")] {
        let mid = messages[i]["uid"].as_str().unwrap();
        let retract = ["board", "retract", mid, "--as", actor, "--offline"];
        peer.expect_json(retract);
        let hidden = read();
        let message = &hidden["thread"]["messages"][i];
        assert_eq!(message["body"], Json::Null);
        assert!(message.get("options").is_none() && message.get("recommend").is_none());
        peer.expect_json(retract.into_iter().chain(["--undo"]));
        assert_eq!(
            read()["thread"]["messages"][i]["options"],
            messages[i]["options"]
        );
    }
}

#[test]
fn full_body_limit_includes_choices_and_a_truncated_preview_never_implies_choices() {
    let sandbox = crate::sandbox();
    let cli = init_board_env(&sandbox, sandbox.root(), "limits", "team");
    let args = [
        "board",
        "post",
        "qa",
        "--file",
        "-",
        "--as",
        "alice",
        "--ask",
        "bob",
        "--offline",
    ];
    let options = ["--option", "a=A", "--option", "b=B"];
    let block = "\n\n[bead board v1]\noption a \"A\"\noption b \"B\"\n[/bead board]";
    let prose = "x".repeat(BOARD_MAX_BODY_BYTES - block.len());
    for invalid in [format!("{prose}x"), "\0".repeat(50_000)] {
        cli.cmd(args.into_iter().chain(options))
            .stdin(invalid)
            .run_json()
            .assert_exit(1)
            .assert_error_code("VALIDATION");
    }
    let post = cli
        .cmd(args.into_iter().chain(options))
        .stdin(prose.as_str())
        .expect_json();
    let uid = post["uid"].as_str().unwrap();
    let list = cli.expect_json(["board", "read", "qa", "--local"]);
    assert_eq!(list["total"], Json::from(1));
    assert_eq!(
        list["threads"][0]["body"],
        Json::from(format!("{prose}{block}"))
    );
    let inbox = ["board", "inbox", "--as", "bob", "--local"];
    let delivered = cli.expect_json(inbox);
    let item = json_find(&delivered["items"], "uid", uid);
    assert_eq!(item["truncated"], Json::Bool(true));
    assert!(item.get("options").is_none());
    assert_eq!(
        item["body"].as_str().unwrap().len(),
        INBOX_BODY_BUDGET_BYTES
    );
    let exact = "x".repeat(INBOX_BODY_BUDGET_BYTES - block.len()) + block;
    let plain = cli.cmd(args).stdin(format!("{exact}suffix")).expect_json();
    assert!(plain.get("options").is_none());
    let peek = cli.expect_json(inbox.into_iter().chain(["--peek"]));
    let item = &peek["items"][0];
    assert_eq!(item["body"], Json::from(exact));
    assert!(item.get("options").is_none());
    let human = cli.run(inbox.into_iter().chain(["--peek"]));
    assert!(human.assert_ok().stdout.contains("[bead board v1]"));
}

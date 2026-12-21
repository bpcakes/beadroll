mod requests;

use beadroll_test_support::{Json, Sandbox, json_find};

use super::board_fixture::BoardCli;

fn query_board(sandbox: &Sandbox) -> (BoardCli<'_>, String) {
    let cli = BoardCli::in_root(sandbox, sandbox.root());
    cli.init_named_board(sandbox.root(), "board", "team", "msg");
    let post = cli.expect_json([
        "board",
        "post",
        "general",
        "Ready?",
        "--as",
        "alice",
        "--ask",
        "bob",
        "--offline",
    ]);
    (cli, post["id"].as_str().unwrap().to_owned())
}

fn keys(item: &Json) -> Vec<&str> {
    item.as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect()
}

#[test]
fn board_schema_lists_the_children_and_describes_field_targets() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    let human = cli.run(["schema", "board"]);
    human.assert_ok();
    let schema = cli.expect_json(["schema", "board"]);
    let children = &schema["commands"][0]["subcommands"];
    let commands = children.as_array().unwrap();
    assert!(
        human
            .stdout
            .contains(&format!("{} subcommands", commands.len()))
    );
    assert_eq!(human.stdout.lines().count(), commands.len() + 1);
    for spec in commands {
        let name = spec["name"].as_str().unwrap();
        let prefix = format!("  board {name} ");
        assert!(
            human.stdout.lines().any(|line| line.starts_with(&prefix)),
            "{name}"
        );
    }

    for (name, key, field) in [
        ("pending", "items", "requesters"),
        ("pending", "items", "requests"),
        ("read", "threads", "requests"),
        ("inbox", "items", "priority"),
        ("channels", "channels", "open"),
        ("read", "threads", "replies"),
    ] {
        let spec = json_find(children, "name", name);
        let arg = json_find(&spec["args"], "name", "fields");
        assert_eq!(arg["role"].as_str(), Some("presentation"));
        assert_eq!(arg["action"].as_str(), Some("append"));
        assert_eq!(arg["format"].as_str(), Some("field_list"));
        let target = &spec["project_target"];
        assert_eq!(target["kind"].as_str(), Some("array_key"));
        assert_eq!(target["key"].as_str(), Some(key));
        assert!(
            target["fields"]
                .as_array()
                .unwrap()
                .contains(&Json::from(field))
        );
    }
    let read = json_find(children, "name", "read");
    let detail = json_find(&read["project_target"]["variants"], "when", "thread");
    assert_eq!(detail["kind"].as_str(), Some("object_key"));
    assert_eq!(detail["key"].as_str(), Some("thread"));
    assert!(
        detail["fields"]
            .as_array()
            .unwrap()
            .contains(&Json::from("messages"))
    );
    let list = &json_find(children, "name", "list")["project_target"];
    assert_eq!(list["kind"].as_str(), Some("array_keys"));
    assert_eq!(
        list["keys"].as_array().unwrap(),
        &[Json::from("boards"), Json::from("retained")]
    );
    let inbox = json_find(children, "name", "inbox");
    let fields = json_find(&inbox["args"], "name", "fields");
    assert_eq!(fields["requires"].as_str(), Some("peek"));
    assert!(!cli.home.exists());
}

#[test]
fn read_projects_summaries_or_thread_details_after_resolving_the_target() {
    let sandbox = crate::sandbox();
    let (cli, tid) = query_board(&sandbox);
    let read = ["board", "read", "--local"];
    for target in [&[][..], &["general"], &["--channel", "general"]] {
        let args = read.into_iter().chain(target.iter().copied());
        let list = cli.expect_json(
            args.clone()
                .chain(["--fields", "body,id", "--fields", "id,kind"]),
        );
        assert_eq!(list["mode"].as_str(), Some("list"));
        assert_eq!(list["total"].as_i64(), Some(1));
        assert_eq!(keys(&list["threads"][0]), ["body", "id", "kind"]);
        assert_eq!(list["threads"][0]["body"].as_str(), Some("Ready?"));
        cli.cmd(args.chain(["--fields", "messages"]))
            .run_json()
            .assert_exit(1)
            .assert_error_code("VALIDATION");
    }
    for target in [&[tid.as_str()][..], &["--thread", tid.as_str()]] {
        let args = read.into_iter().chain(target.iter().copied());
        let detail = cli.expect_json(
            args.clone()
                .chain(["--fields", "status_reason,messages,id"]),
        );
        assert_eq!(detail["mode"].as_str(), Some("thread"));
        assert_eq!(detail["board"].as_str(), Some("team"));
        assert_eq!(keys(&detail["thread"]), ["messages", "id"]);
        assert_eq!(
            detail["thread"]["messages"][0]["body"].as_str(),
            Some("Ready?")
        );
        cli.cmd(args.chain(["--fields", "body"]))
            .run_json()
            .assert_exit(1)
            .assert_error_code("VALIDATION");
    }
    let human = cli.run(read);
    let filtered = cli.run(read.into_iter().chain(["--fields", "id"]));
    assert_eq!(filtered.assert_ok().stdout, human.assert_ok().stdout);
    assert!(human.stdout.contains("Ready?"));
    cli.expect_json([
        "board",
        "resolve",
        &tid,
        "Done",
        "--as",
        "alice",
        "--offline",
    ]);
    let resolved =
        cli.expect_json(
            read.into_iter()
                .chain([tid.as_str(), "--fields", "status_reason,status"]),
        );
    assert_eq!(keys(&resolved["thread"]), ["status_reason", "status"]);
    assert_eq!(resolved["thread"]["status_reason"].as_str(), Some("Done"));
}

#[test]
fn read_projection_preserves_ambiguous_target_recovery() {
    let sandbox = crate::sandbox();
    let (cli, tid) = query_board(&sandbox);
    cli.expect_json(["board", "post", &tid, "Topic", "--as", "alice", "--offline"]);
    let read = ["board", "read", &tid, "--local", "--fields", "id"];
    let error = cli.cmd(read).run_json();
    error.assert_exit(1).assert_error_code("AMBIGUOUS_TARGET");
    let doc = beadroll_test_support::parse_json(&error.stderr).unwrap();
    assert_eq!(
        doc["error"]["details"]["threads"][0].as_str(),
        Some(tid.as_str())
    );
    assert!(
        doc["error"]["message"]
            .as_str()
            .unwrap()
            .contains("and 1 thread ID.")
    );
    let detail = cli.expect_json([
        "board", "read", "--thread", &tid, "--fields", "id", "--local",
    ]);
    assert_eq!(keys(&detail["thread"]), ["id"]);
    assert_eq!(detail["thread"]["id"].as_str(), Some(tid.as_str()));
}

#[test]
fn json_viewer_projection_has_no_effect_on_human_reads() {
    let sandbox = crate::sandbox();
    let (cli, tid) = query_board(&sandbox);
    for target in ["general", &tid] {
        for actor in ["bob", "!!"] {
            let args = ["board", "read", target, "--local", "--actor", actor];
            let baseline = cli.run(args);
            for field in ["awaiting_you", "requests"] {
                let projected = cli.run(args.into_iter().chain(["--fields", field]));
                assert_eq!(projected.assert_ok().stdout, baseline.assert_ok().stdout);
            }
        }
    }
}

#[test]
fn read_marks_requests_awaiting_the_selected_handle_until_answered() {
    let sandbox = crate::sandbox();
    let (cli, tid) = query_board(&sandbox);
    for (target, key) in [("general", "threads"), (tid.as_str(), "thread")] {
        let read = ["board", "read", target, "--local", "--actor", "alice"];
        let item = |doc: Json| {
            if key == "threads" {
                doc[key][0].clone()
            } else {
                doc[key].clone()
            }
        };
        assert!(!keys(&item(cli.expect_json(read))).contains(&"awaiting_you"));
        for (handle, expected) in [("bob", true), ("alice", false)] {
            let args = read.into_iter().chain(["--as", handle]);
            let human = cli.run(args.clone());
            assert_eq!(
                human.assert_ok().stdout.contains("[awaiting you]"),
                expected
            );
            let row = item(cli.expect_json(args));
            assert_eq!(row["awaiting_you"], Json::Bool(expected));
            assert_eq!(row["awaiting"][0].as_str(), Some("bob"));
        }
        let projected = item(cli.expect_json([
            "board",
            "read",
            target,
            "--local",
            "--actor",
            "bob",
            "--fields",
            "awaiting_you,id",
        ]));
        assert_eq!(keys(&projected), ["awaiting_you", "id"]);
        assert_eq!(projected["awaiting_you"], Json::Bool(true));
    }

    cli.expect_json(["board", "reply", &tid, "Ready", "--as", "bob", "--offline"]);
    let answered = cli.expect_json(["board", "read", &tid, "--local", "--as", "bob"]);
    assert_eq!(answered["thread"]["awaiting_you"], Json::Bool(false));
}

#[test]
fn board_list_projects_both_joined_and_retained_store_rows() {
    let sandbox = crate::sandbox();
    let (cli, _) = query_board(&sandbox);
    cli.init_named_board(sandbox.root(), "extra", "extra", "ext");
    let left = cli.expect_json(["board", "leave", "extra"]);
    let list = cli.expect_json(["board", "list", "--all", "--fields", "dir,alias,handle"]);
    assert_eq!(list["default"].as_str(), Some("team"));
    assert_eq!(keys(&list["boards"][0]), ["dir", "alias", "handle"]);
    assert_eq!(list["boards"][0]["handle"], Json::Null);
    assert_eq!(keys(&list["retained"][0]), ["dir"]);
    assert_eq!(list["retained"][0]["dir"], left["dir"]);
}

#[test]
fn channels_and_pending_keep_envelope_metadata_and_project_each_row() {
    let sandbox = crate::sandbox();
    let (cli, tid) = query_board(&sandbox);
    let channels = cli.expect_json(["board", "channels", "--local", "--fields", "open,channel"]);
    assert_eq!(keys(&channels["channels"][0]), ["open", "channel"]);
    assert_eq!(channels["channels"][0]["open"].as_i64(), Some(1));
    assert_eq!(channels["board"].as_str(), Some("team"));
    assert_eq!(channels["stale"], Json::Bool(false));
    for command in ["pending", "queue"] {
        let doc = cli.expect_json([
            "board",
            command,
            "--local",
            "--as",
            "bob",
            "--all-boards",
            "--fields",
            "requesters,id",
        ]);
        assert_eq!(keys(&doc["items"][0]), ["requesters", "id"]);
        assert_eq!(doc["items"][0]["id"].as_str(), Some(tid.as_str()));
        assert_eq!(doc["count"].as_i64(), Some(1));
        assert_eq!(doc["boards"][0].as_str(), Some("team"));
    }
}

#[test]
fn inbox_fields_require_peek_and_never_advance_the_cursor() {
    let sandbox = crate::sandbox();
    let (cli, tid) = query_board(&sandbox);
    let inbox = ["board", "inbox", "--local", "--as", "bob"];
    let missing = cli
        .cmd(inbox.into_iter().chain(["--fields", "id"]))
        .run_json();
    missing.assert_exit(2).assert_error_code("USAGE");
    assert!(missing.stderr.contains("--peek"));
    cli.cmd(inbox.into_iter().chain(["--peek", "--fields", "unknown"]))
        .run_json()
        .assert_exit(1)
        .assert_error_code("VALIDATION");
    let peek = cli.expect_json(
        inbox
            .into_iter()
            .chain(["--fields", "priority,id", "--peek"]),
    );
    assert_eq!(peek["peek"], Json::Bool(true));
    assert_eq!(peek["delivered"].as_i64(), Some(1));
    assert_eq!(keys(&peek["items"][0]), ["priority", "id"]);
    assert_eq!(peek["items"][0]["id"].as_str(), Some(tid.as_str()));
    let delivery = cli.expect_json(inbox);
    assert_eq!(delivery["items"][0]["body"].as_str(), Some("Ready?"));
    assert_eq!(cli.expect_json(inbox)["delivered"].as_i64(), Some(0));
}

#[test]
fn invalid_board_fields_are_rejected_before_touching_the_store() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    for args in [
        &["list", "--fields", ""][..],
        &["channels", "--fields=--local"],
        &["pending", "--fields", "id,typo"],
        &["inbox", "--peek", "--fields", "threads"],
        &["read", "--thread", "msg-abcdefg", "--fields", "body"],
        &["read", "general", "--fields", "unknown"],
        &["read", "general", "--fields", "body,messages"],
    ] {
        let result = cli
            .cmd(["board"].into_iter().chain(args.iter().copied()))
            .run_json();
        result.assert_exit(1).assert_error_code("VALIDATION");
        assert!(result.stdout.is_empty());
        if args[0] == "list" {
            assert!(result.stderr.contains("alias,workspace,store_id"));
        }
    }
    cli.run(["board", "queue", "--fields", "--json"])
        .assert_exit(2)
        .assert_error_code("USAGE");
    assert!(!cli.home.exists());
}

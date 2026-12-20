use std::collections::BTreeSet;

use beadroll_store::layout;
use beadroll_test_support::{Json, json_find, path_text};

use super::{BoardCli, keys, query_board};

#[test]
fn pending_and_read_locate_every_request_in_a_thread_without_consuming_the_inbox() {
    let sandbox = crate::sandbox();
    let (cli, tid) = query_board(&sandbox);
    let response = cli.expect_json([
        "board",
        "reply",
        &tid,
        "Ready for review?",
        "--as",
        "dana",
        "--ask",
        "bob",
        "--offline",
    ]);
    let ask = cli.expect_json(["board", "ask", &tid, "bob", "--as", "carol", "--offline"]);
    let inbox = ["board", "inbox", "--as", "bob", "--local"];
    let unread = cli.expect_json(inbox.into_iter().chain(["--peek"]));
    let pending = cli.expect_json([
        "board",
        "pending",
        "--as",
        "bob",
        "--local",
        "--all-boards",
        "--fields",
        "board,uid,requests",
    ]);
    assert_eq!(pending["count"].as_i64(), Some(1));
    assert_eq!(pending["boards"][0].as_str(), Some("team"));
    assert_eq!(pending["stale"], Json::Bool(false));
    let item = &pending["items"][0];
    assert_eq!(keys(item), ["board", "uid", "requests"]);
    let uid = item["uid"].as_str().unwrap();
    let requests = &item["requests"];
    check_request_sources(item, &response["uid"], &ask["event_id"]);

    let read = ["board", "read", "--thread", uid, "--as", "bob", "--local"];
    let full = cli.expect_json(read);
    assert_eq!(&full["thread"]["requests"], requests);
    let message = json_find(
        &full["thread"]["messages"],
        "uid",
        response["uid"].as_str().unwrap(),
    );
    assert_eq!(message["body"].as_str(), Some("Ready for review?"));
    let list = cli.expect_json([
        "board", "read", "--actor", "bob", "--local", "--fields", "requests",
    ]);
    assert_eq!(keys(&list["threads"][0]), ["requests"]);
    assert_eq!(&list["threads"][0]["requests"], requests);

    let human = cli.run(read);
    let mid = message["id"].as_str().unwrap();
    assert!(
        human
            .assert_ok()
            .stdout
            .contains(&format!("Requested by dana in {mid}"))
    );
    assert!(human.stdout.contains("Standalone ask by carol"));
    let first = requests[0]["token"].as_str().unwrap();
    assert!(!human.stdout.contains(first));
    assert_eq!(cli.expect_json(inbox)["items"], unread["items"]);
}

fn check_request_sources(item: &Json, reply_uid: &Json, ask_uid: &Json) {
    let requests = &item["requests"];
    let tags = requests.as_array().unwrap();
    assert_eq!(tags.len(), 3);
    let mut tokens = BTreeSet::new();
    for tag in tags {
        assert_eq!(tag["handoff"].as_str(), Some("explicit"));
        assert!(tag["at"].as_str().is_some());
        assert!(tag["at_ms"].as_i64().is_some());
        let token = tag["token"].as_str().unwrap();
        assert!(!token.is_empty() && tokens.insert(token));
    }
    let root = json_find(requests, "requester", "alice");
    assert_eq!(root["event_uid"], item["uid"]);
    assert_eq!(root["message_uid"], item["uid"]);
    let reply = json_find(requests, "requester", "dana");
    assert_eq!(reply["event_uid"], *reply_uid);
    assert_eq!(reply["message_uid"], *reply_uid);
    let standalone = json_find(requests, "requester", "carol");
    assert_eq!(standalone["event_uid"], *ask_uid);
    assert_eq!(standalone["message_uid"], Json::Null);
}

#[test]
fn a_reciprocal_reply_has_separate_explicit_and_automatic_requests_until_retracted() {
    let sandbox = crate::sandbox();
    let (cli, tid) = query_board(&sandbox);
    let reply = cli.expect_json([
        "board",
        "reply",
        &tid,
        "What time?",
        "--as",
        "bob",
        "--ask",
        "alice",
        "--offline",
    ]);
    let pending = |handle| cli.expect_json(["board", "pending", "--as", handle, "--local"]);
    let before = pending("alice");
    let requests = before["items"][0]["requests"].as_array().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["handoff"].as_str(), Some("explicit"));
    assert_eq!(requests[1]["handoff"].as_str(), Some("auto"));
    assert_ne!(requests[0]["token"], requests[1]["token"]);
    for tag in requests {
        assert_eq!(tag["event_uid"], reply["uid"]);
        assert_eq!(tag["message_uid"], reply["uid"]);
    }
    let read = ["board", "read", &tid, "--as", "alice", "--local"];
    assert!(cli.run(read).assert_ok().stdout.contains("Returned by bob"));
    let id = reply["id"].as_str().unwrap();
    let retract = ["board", "retract", id, "--as", "bob", "--offline"];
    cli.expect_json(retract);
    let hidden = cli.expect_json(read);
    assert!(hidden["thread"]["requests"].as_array().unwrap().is_empty());
    assert_eq!(hidden["thread"]["messages"][1]["body"], Json::Null);
    assert_eq!(pending("alice")["count"].as_i64(), Some(0));
    assert_eq!(pending("bob")["count"].as_i64(), Some(1));

    cli.expect_json(retract.into_iter().chain(["--undo"]));
    let restored = pending("alice");
    let visible = restored["items"][0]["requests"].as_array().unwrap();
    assert_eq!(visible.len(), 2);
    assert_ne!(visible[0]["token"], requests[0]["token"]);
    assert_ne!(visible[1]["token"], requests[1]["token"]);
}

#[test]
fn request_tokens_distinguish_sessions_even_for_an_explicit_shared_handle() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    cli.init_named_board(sandbox.root(), "board", "team", "msg");
    cli.expect_json([
        "board",
        "post",
        "general",
        "Confirm?",
        "--as",
        "alice",
        "--ask",
        "codex-demo",
        "--offline",
    ]);
    let token = |session: &str, extra: &[&str]| {
        let doc = cli
            .cmd(
                ["board", "pending", "--local"]
                    .into_iter()
                    .chain(extra.iter().copied()),
            )
            .env_remove("BEAD_ACTOR")
            .env("BEAD_AGENT", "codex")
            .env("BEAD_THREAD", session)
            .env("BEAD_PROJECT", "demo")
            .expect_json();
        assert_eq!(doc["handle"].as_str(), Some("codex-demo"));
        doc["items"][0]["requests"][0]["token"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let explicit = ["--as", "codex-demo"];
    assert_eq!(token("a", &[]), token("a", &[]));
    assert_ne!(token("a", &[]), token("b", &[]));
    assert_ne!(token("a", &explicit), token("b", &explicit));
    assert_ne!(token("a", &explicit), token("a", &[]));
    let nested = |child, project| {
        cli.cmd(["board", "pending", "--local", "--as", "codex-demo"])
            .env_remove("BEAD_AGENT")
            .env_remove("BEAD_THREAD")
            .env("BEAD_PROJECT", project)
            .env("CODEX_THREAD_ID", "parent")
            .env("CLAUDE_CODE_SESSION_ID", child)
            .expect_json()["items"][0]["requests"][0]["token"]
            .clone()
    };
    assert_eq!(nested("one", "demo"), nested("one", "demo"));
    assert_ne!(nested("one", "demo"), nested("two", "demo"));
    assert_ne!(nested("one", "demo"), nested("one", "other"));
}

fn pending_token(cli: &BoardCli<'_>) -> Json {
    cli.expect_json([
        "board", "pending", "--board", "team", "--as", "bob", "--local",
    ])["items"][0]["requests"][0]["token"]
        .clone()
}

#[test]
fn request_reviews_expire_on_thread_changes_but_survive_unrelated_appends_and_sync() {
    let sandbox = crate::sandbox();
    let (cli, tid) = query_board(&sandbox);
    let initial = pending_token(&cli);
    cli.expect_json([
        "board",
        "post",
        "general",
        "Other topic",
        "--as",
        "alice",
        "--offline",
    ]);
    cli.expect_json(["board", "sync"]);
    assert_eq!(pending_token(&cli), initial);

    cli.expect_json([
        "board",
        "reply",
        &tid,
        "Update",
        "--as",
        "alice",
        "--offline",
    ]);
    let after_reply = pending_token(&cli);
    assert_ne!(after_reply, initial);
    cli.expect_json(["board", "escalate", &tid, "--as", "alice", "--offline"]);
    let after_escalation = pending_token(&cli);
    assert_ne!(after_escalation, after_reply);
    cli.expect_json(["board", "retract", &tid, "--as", "alice", "--offline"]);
    let hidden = cli.expect_json(["board", "read", &tid, "--as", "bob", "--local"]);
    assert!(hidden["thread"]["requests"].as_array().unwrap().is_empty());
}

#[test]
fn rejoining_a_retained_alias_rekeying_and_rebinding_each_expire_reviews() {
    let sandbox = crate::sandbox();
    let (cli, _) = query_board(&sandbox);
    cli.expect_json(["board", "sync"]);
    let initial = pending_token(&cli);
    let left = cli.expect_json(["board", "leave", "team"]);
    let remote = sandbox.root().join("board.git");
    let joined = cli.expect_json(["board", "join", path_text(&remote), "--alias", "team"]);
    assert_eq!(left["dir"], joined["dir"]);
    let after_join = pending_token(&cli);
    assert_ne!(after_join, initial);
    cli.expect_json(["board", "rekey", "--board", "team"]);
    let after_rekey = pending_token(&cli);
    assert_ne!(after_rekey, after_join);
    cli.expect_json([
        "board",
        "config",
        "--board",
        "team",
        "--ssh-command",
        "ssh -F /dev/null",
    ]);
    assert_ne!(pending_token(&cli), after_rekey);
}

#[test]
fn identical_request_ids_are_bound_to_the_selected_board_and_transitive_history() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    cli.init_named_board(sandbox.root(), "board", "team", "msg");
    cli.init_named_board(sandbox.root(), "second", "other", "msg");
    cli.expect_json([
        "board",
        "post",
        "notes",
        "Context",
        "--as",
        "alice",
        "--offline",
    ]);
    cli.expect_json([
        "board",
        "post",
        "general",
        "Confirm?",
        "--as",
        "alice",
        "--ask",
        "bob",
        "--offline",
    ]);
    let stores = cli.expect_json(["board", "list"]);
    let team = json_find(&stores["boards"], "alias", "team");
    let replica = team["replica"].as_str().unwrap();
    let team_dir = cli.store_path(team["dir"].as_str().unwrap());
    let segment = team_dir.join("events").join(replica).join("000001.jsonl");
    let other = cli
        .store_path(&cli.board_dir_name("other"))
        .join("events")
        .join(replica);
    std::fs::create_dir_all(&other).unwrap();
    std::fs::copy(&segment, other.join("000001.jsonl")).unwrap();

    let pending = cli.expect_json(["board", "pending", "--as", "bob", "--local", "--all-boards"]);
    let a = json_find(&pending["items"], "board", "team");
    let b = json_find(&pending["items"], "board", "other");
    assert_eq!(a["uid"], b["uid"]);
    assert_eq!(a["id"], b["id"]);
    let token = &a["requests"][0]["token"];
    assert_ne!(*token, b["requests"][0]["token"]);
    assert_eq!(*token, pending_token(&cli));

    let journal = std::fs::read_to_string(&segment).unwrap();
    let replace = |old: &str, new: &str| {
        let changed = journal.replace(old, new);
        assert_ne!(changed, journal);
        std::fs::write(&segment, changed).unwrap();
        let _ = std::fs::remove_file(team_dir.join(layout::BOARD_PROJECTION));
        pending_token(&cli)
    };
    assert_ne!(*token, replace("Context", "Revised"));
    assert_ne!(*token, replace("Confirm?", "Proceed?"));
}

#[test]
fn rejoining_during_board_selection_invalidates_inflight_tokens_but_plain_ids_need_no_token() {
    use beadroll_test_support::{Gate, ProcessGroup, Spawned, parse_json};
    use std::time::Duration;
    let (sandbox, machine) = crate::fresh_this_build_machine("reviews");
    let (cli, tid) = query_board(&sandbox);
    cli.expect_json(["board", "sync"]);
    let remote = sandbox.root().join("board.git");
    let limit = Duration::from_secs(10);
    for fields in ["requests", "id"] {
        let current = || {
            cli.pinned(
                &machine,
                ["board", "pending", "--as", "bob", "--local", "--all-boards"],
            )
            .expect_json()["items"][0]["requests"][0]["token"]
                .clone()
        };
        let initial = current();
        let gate = Gate::new(&sandbox, fields);
        let command = cli
            .pinned(
                &machine,
                [
                    "board",
                    "pending",
                    "--as",
                    "bob",
                    "--local",
                    "--all-boards",
                    "--fields",
                    fields,
                    "--json",
                ],
            )
            .failpoints(&gate.at("board.before-open"))
            .command();
        let mut child = Spawned::start(command, ProcessGroup::Inherited);
        child.wait_for(&gate.ready(), limit);
        cli.expect_json(["board", "leave", "team"]);
        cli.expect_json(["board", "join", path_text(&remote), "--alias", "team"]);
        gate.open();
        let run = child.communicate(limit);
        run.assert_ok();
        let data = parse_json(&run.stdout).unwrap();
        if fields == "requests" {
            let issued = &data["items"][0]["requests"][0]["token"];
            assert!(issued.as_str().is_some());
            assert_eq!(*issued, initial);
            assert_ne!(*issued, current());
        } else {
            assert_eq!(data["items"][0]["id"].as_str(), Some(tid.as_str()));
        }
    }
}

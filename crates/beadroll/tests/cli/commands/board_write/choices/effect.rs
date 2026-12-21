use std::fs;
use std::path::PathBuf;

use beadroll_test_support::{Gate, Invocation, Json, Machine, Sandbox, parse_json, path_text};

use super::{
    BoardCli, assert_publication_warning, choose, init_board_env, question, request, thread,
};

fn join<'a>(sandbox: &'a Sandbox, name: &str) -> BoardCli<'a> {
    let cli = BoardCli::in_root(sandbox, &sandbox.root().join(name));
    let remote = sandbox.root().join("ops.git");
    cli.expect_json([
        "board",
        "join",
        path_text(&remote),
        "--alias",
        "ops",
        "--default",
    ]);
    cli
}

fn answer<'a>(cli: &BoardCli<'_>, machine: &'a Machine, tid: &str) -> Invocation<'a> {
    let token = request(cli, tid, "bob");
    cli.pinned(
        machine,
        choose(tid, "bob", "ship", &token)
            .into_iter()
            .chain(["--json"]),
    )
}

fn assert_no_handoff(doc: &Json) {
    assert!(doc.get("choice").is_none(), "{doc:?}");
    assert!(doc.get("choice_status").is_none(), "{doc:?}");
    assert!(doc["await_answered"].as_array().unwrap().is_empty());
}

fn unavailable_reply(cli: &BoardCli<'_>, tid: &str) -> Json {
    let state = thread(cli, tid);
    assert_eq!(state["root_retracted"].as_bool(), Some(true));
    assert_eq!(state["total_messages"].as_i64(), Some(2));
    let saved = &state["messages"][1];
    assert_eq!(saved["choice_status"].as_str(), Some("unavailable"));
    saved["uid"].clone()
}

#[test]
fn a_published_reply_retained_across_rekey_cannot_answer_a_withdrawn_question() {
    let (sandbox, machine) = crate::fresh_this_build_machine("choices");
    let cli = init_board_env(&sandbox, sandbox.root(), "ops", "ops");
    let tid = &question(&cli, "bob");
    let (run, published) = Gate::new(&sandbox, "rekey").run_at(
        "board.before-required-exchange",
        answer(&cli, &machine, tid),
        || {
            cli.expect_json(["board", "retract", tid, "--as", "alice"]);
            let uid = unavailable_reply(&join(&sandbox, "reader"), tid);
            let result = cli.expect_json(["board", "rekey"]);
            assert_ne!(result["old_replica"], result["new_replica"]);
            assert_eq!(result["reemitted"].as_i64(), Some(0));
            uid
        },
    );
    let doc = run.assert_json();
    assert_eq!(doc["publication"].as_str(), Some("unknown"));
    let warning = parse_json(&run.stderr).unwrap();
    assert_eq!(warning["warning"]["code"].as_str(), Some("SYNC_CONFLICT"));
    assert_eq!(doc["uid"], published);
    assert_eq!(doc["uid"], unavailable_reply(&cli, tid));
    assert_no_handoff(&doc);
}

#[test]
fn a_metadata_failure_after_merging_a_withdrawal_invalidates_the_initial_choice() {
    let (sandbox, machine) = crate::fresh_this_build_machine("choices");
    let cli = init_board_env(&sandbox, sandbox.root(), "ops", "ops");
    let tid = &question(&cli, "bob");
    let peer = join(&sandbox, "peer");
    let gate = Gate::new(&sandbox, "push");
    // The pre-write pull writes metadata once. A new replica adds a segment on retry
    // without pruning a previous digest, so the second write follows the merge.
    let points = format!(
        "{};atomic-write:meta.json@nth(2)=errno(EIO);backoff@always=skip",
        gate.at("push.before")
    );
    let (run, ()) = gate.run_paused(answer(&cli, &machine, tid).failpoints(&points), || {
        peer.expect_json(["board", "retract", tid, "--as", "alice"]);
    });
    assert_publication_warning(&run, "unconfirmed", "IO");
    let warning = parse_json(&run.stderr).unwrap();
    assert!(
        warning["warning"]["message"]
            .as_str()
            .unwrap()
            .contains("meta.json")
    );
    let doc = run.assert_json();
    assert_eq!(doc["uid"], unavailable_reply(&cli, tid));
    assert_no_handoff(&doc);
    cli.expect_json(["board", "sync"]);
    assert_eq!(
        doc["uid"],
        unavailable_reply(&join(&sandbox, "reader"), tid)
    );
}

fn segment(cli: &BoardCli<'_>, replica: Option<&str>) -> PathBuf {
    let list = cli.expect_json(["board", "list"]);
    let board = &list["boards"][0];
    cli.store_path(board["dir"].as_str().unwrap())
        .join("events")
        .join(replica.unwrap_or_else(|| board["replica"].as_str().unwrap()))
        .join("000001.jsonl")
}

enum QuestionReplica {
    Local,
    Foreign,
}

#[test]
fn a_foreign_question_collision_blocks_publication_and_invalidates_the_initial_choice() {
    colliding_question(QuestionReplica::Foreign);
}

#[test]
fn a_published_but_inert_reply_does_not_confirm_a_handoff_on_a_quarantined_question() {
    colliding_question(QuestionReplica::Local);
}

fn colliding_question(replica: QuestionReplica) {
    let (sandbox, machine) = crate::fresh_this_build_machine("choices");
    let owner = init_board_env(&sandbox, sandbox.root(), "ops", "ops");
    let root = owner.expect_json(["board", "post", "release", "Plan", "--as", "alice"]);
    let tid = root["uid"].as_str().unwrap();
    let peer = join(&sandbox, "peer");
    let source = owner.expect_json([
        "board",
        "reply",
        tid,
        "Ship?",
        "--as",
        "alice",
        "--ask",
        "bob",
        "--option",
        "ship=Release",
        "--option",
        "hold=Wait",
    ]);
    let other = peer.expect_json([
        "board",
        "reply",
        tid,
        "Different",
        "--as",
        "dana",
        "--offline",
    ]);
    let path = segment(&peer, None);
    let event = fs::read_to_string(&path).unwrap();
    assert_eq!(parse_json(&event).unwrap()["id"], other["uid"]);
    let original = other["uid"].as_str().unwrap();
    let collision = source["uid"].as_str().unwrap();
    fs::write(&path, event.replacen(original, collision, 1)).unwrap();

    let writer = match replica {
        QuestionReplica::Foreign => join(&sandbox, "writer"),
        QuestionReplica::Local => owner,
    };
    let (run, ()) =
        Gate::new(&sandbox, "push").run_at("push.before", answer(&writer, &machine, tid), || {
            let sync = peer.expect_json(["board", "sync"]);
            assert_eq!(sync["publication"].as_str(), Some("confirmed"));
        });
    let doc = run.assert_json();
    assert_no_handoff(&doc);
    let journal = fs::read_to_string(segment(&writer, None)).unwrap();
    let saved = parse_json(journal.lines().next_back().unwrap()).unwrap();
    assert_eq!(saved["id"], doc["uid"]);
    assert_eq!(saved["data"]["reply_to"], source["uid"]);
    let reader = join(&sandbox, "reader");
    assert_eq!(thread(&reader, tid)["total_messages"].as_i64(), Some(1));
    let published = segment(&reader, Some(saved["replica"].as_str().unwrap()));
    let local = thread(&writer, tid);
    if matches!(replica, QuestionReplica::Foreign) {
        assert_publication_warning(&run, "unconfirmed", "JOURNAL_FORK");
        assert!(!published.try_exists().unwrap());
        assert_eq!(local["messages"][2]["uid"], doc["uid"]);
        assert_eq!(
            local["messages"][2]["choice_status"].as_str(),
            Some("matches_question")
        );
    } else {
        assert_eq!(doc["publication"].as_str(), Some("confirmed"));
        assert_eq!(fs::read_to_string(published).unwrap(), journal);
        assert_eq!(local["total_messages"].as_i64(), Some(1));
        let warning = parse_json(&run.stderr).unwrap();
        assert_eq!(
            warning["warning"]["code"].as_str(),
            Some("EXPECTATION_MISMATCH")
        );
    }
}

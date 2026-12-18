use std::path::Path;
use std::time::Duration;

use beadroll_core::board::BoardCaller;
use beadroll_store::{cursor_file_name, layout};
use beadroll_test_support::Json;
use rustix::process::Signal;

use super::{StreamChild, board_dir, init_board, join_board, post_msg, reply_msg};

const STREAM_TIMEOUT: Duration = Duration::from_secs(20);

fn run_dev2(work: &Path, home: &Path, args: &[&str]) -> Json {
    crate::sandbox()
        .cmd(args)
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json()
}

fn verify_await_transitions(work2: &Path, home2: &Path, child: &StreamChild, tid: &str) {
    // Own answer on device 2 discharges georg's actionable tag.
    reply_msg(work2, home2, "alpha", tid, "Approved from dev2", "georg");
    let own_answer_ev = child.next_matching(STREAM_TIMEOUT, |e| {
        e["type"].as_str() == Some("await")
            && e["thread_id"].as_str() == Some(tid)
            && e["caller_actionable"] == Json::Bool(false)
    });
    assert_eq!(
        own_answer_ev["previous_caller_actionable"],
        Json::Bool(true)
    );
    let awaiting_after: Vec<&str> = own_answer_ev["awaiting"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Json::as_str)
        .collect();
    assert!(
        !awaiting_after.contains(&"georg"),
        "georg must be discharged after own answer on dev2: {own_answer_ev:?}"
    );
    assert!(
        awaiting_after.contains(&"alice"),
        "answer must auto-return to requester alice: {own_answer_ev:?}"
    );

    // Newly asked again -> replaced by bob -> cleared.
    run_dev2(
        work2,
        home2,
        &[
            "board", "ask", tid, "georg", "--board", "alpha", "--as", "alice",
        ],
    );
    let reask_ev = child.next_matching(STREAM_TIMEOUT, |e| {
        e["type"].as_str() == Some("await") && e["caller_actionable"] == Json::Bool(true)
    });
    assert_eq!(reask_ev["previous_caller_actionable"], Json::Bool(false));

    run_dev2(
        work2,
        home2,
        &[
            "board", "ask", tid, "bob", "--board", "alpha", "--as", "alice",
        ],
    );
    let replace_ev = child.next_matching(STREAM_TIMEOUT, |e| {
        e["type"].as_str() == Some("await")
            && e["caller_actionable"] == Json::Bool(false)
            && e["awaiting"]
                .as_array()
                .is_some_and(|a| a.iter().any(|h| h.as_str() == Some("bob")))
    });
    assert_eq!(replace_ev["previous_caller_actionable"], Json::Bool(true));

    run_dev2(
        work2,
        home2,
        &[
            "board", "ask", tid, "--board", "alpha", "--clear", "--as", "alice",
        ],
    );
    let clear_ev = child.next_matching(STREAM_TIMEOUT, |e| {
        e["type"].as_str() == Some("await")
            && e["awaiting"].as_array().is_some_and(|list| list.is_empty())
    });
    assert_eq!(clear_ev["caller_actionable"], Json::Bool(false));
}

fn verify_retract_and_restore(work2: &Path, home2: &Path, child: &StreamChild, tid: &str) {
    let bob_reply = reply_msg(work2, home2, "alpha", tid, "temp reply", "bob");
    let reply_id = bob_reply["id"].as_str().unwrap().to_owned();
    let _ = child.next_matching(STREAM_TIMEOUT, |e| {
        e["type"].as_str() == Some("message") && e["id"].as_str() == Some(reply_id.as_str())
    });

    run_dev2(
        work2,
        home2,
        &[
            "board", "retract", &reply_id, "mistake", "--board", "alpha", "--as", "bob",
        ],
    );
    let reply_retract = child.next_matching(STREAM_TIMEOUT, |e| {
        e["type"].as_str() == Some("retract") && e["id"].as_str() == Some(reply_id.as_str())
    });
    assert_eq!(reply_retract["is_root"], Json::Bool(false));
    assert_eq!(reply_retract["body"], Json::Null);
    assert_eq!(reply_retract["root_retracted"], Json::Bool(false));
    assert_eq!(reply_retract["reason"].as_str(), Some("mistake"));

    run_dev2(
        work2,
        home2,
        &[
            "board", "retract", &reply_id, "--undo", "--board", "alpha", "--as", "bob",
        ],
    );
    let reply_restore = child.next_matching(STREAM_TIMEOUT, |e| {
        e["type"].as_str() == Some("restore") && e["id"].as_str() == Some(reply_id.as_str())
    });
    assert_eq!(reply_restore["is_root"], Json::Bool(false));
    assert_eq!(reply_restore["body"].as_str(), Some("temp reply"));

    // Root retraction + root restore.
    run_dev2(
        work2,
        home2,
        &[
            "board",
            "retract",
            tid,
            "redact root",
            "--board",
            "alpha",
            "--as",
            "alice",
        ],
    );
    let root_retract = child.next_matching(STREAM_TIMEOUT, |e| {
        e["type"].as_str() == Some("retract") && e["is_root"] == Json::Bool(true)
    });
    assert_eq!(root_retract["id"].as_str(), Some(tid));
    assert_eq!(root_retract["body"], Json::Null);
    assert_eq!(root_retract["root_retracted"], Json::Bool(true));

    run_dev2(
        work2,
        home2,
        &[
            "board", "retract", tid, "--undo", "--board", "alpha", "--as", "alice",
        ],
    );
    let root_restore = child.next_matching(STREAM_TIMEOUT, |e| {
        e["type"].as_str() == Some("restore") && e["is_root"] == Json::Bool(true)
    });
    assert_eq!(root_restore["id"].as_str(), Some(tid));
    assert_eq!(root_restore["body"].as_str(), Some("Approve release?"));
    assert_eq!(root_restore["root_retracted"], Json::Bool(false));
}

fn verify_escalate_and_status(work2: &Path, home2: &Path, child: &StreamChild, tid: &str) {
    run_dev2(
        work2,
        home2,
        &[
            "board", "escalate", tid, "--board", "alpha", "--kind", "blocker", "--as", "alice",
        ],
    );
    let esc_ev = child.next_matching(STREAM_TIMEOUT, |e| e["type"].as_str() == Some("escalate"));
    assert_eq!(esc_ev["previous_kind"].as_str(), Some("question"));
    assert_eq!(esc_ev["kind"].as_str(), Some("blocker"));

    run_dev2(
        work2,
        home2,
        &[
            "board", "resolve", tid, "done", "--board", "alpha", "--as", "alice",
        ],
    );
    let res_ev = child.next_matching(STREAM_TIMEOUT, |e| {
        e["type"].as_str() == Some("status") && e["status"].as_str() == Some("resolved")
    });
    assert_eq!(res_ev["previous_status"].as_str(), Some("open"));
    assert_eq!(res_ev["reason"].as_str(), Some("done"));

    run_dev2(
        work2,
        home2,
        &["board", "reopen", tid, "--board", "alpha", "--as", "alice"],
    );
    let reopen_ev = child.next_matching(STREAM_TIMEOUT, |e| {
        e["type"].as_str() == Some("status") && e["status"].as_str() == Some("open")
    });
    assert_eq!(reopen_ev["previous_status"].as_str(), Some("resolved"));

    run_dev2(
        work2,
        home2,
        &["board", "archive", tid, "--board", "alpha", "--as", "alice"],
    );
    let arch_ev = child.next_matching(STREAM_TIMEOUT, |e| {
        e["type"].as_str() == Some("status") && e["status"].as_str() == Some("archived")
    });
    assert_eq!(arch_ev["previous_status"].as_str(), Some("open"));
}

#[test]
fn board_wait_stream_emits_ndjson_and_all_six_invalidation_event_types() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-stream-all-six");
    let dev1 = init_board(&root, "alpha", "alp");
    let work2 = root.join("dev2-work");
    let home2 = root.join("dev2-home");
    join_board(&dev1.remote, &work2, &home2, "alpha");

    // Start streaming WITHOUT `--json` to verify `--stream` always writes compact NDJSON.
    let cmd = sandbox
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--board",
            "alpha",
            "--stream",
            "--interval",
            "50ms",
            "--timeout",
            "120s",
            "--as",
            "georg",
        ])
        .cwd(&dev1.work)
        .env("BEAD_HOME", &dev1.home)
        .command();
    let child = StreamChild::spawn(cmd);

    let opened = run_dev2(
        &work2,
        &home2,
        &[
            "board",
            "post",
            "eng",
            "Approve release?",
            "--board",
            "alpha",
            "--kind",
            "question",
            "--ask",
            "georg",
            "--as",
            "alice",
        ],
    );
    let tid = opened["id"].as_str().unwrap().to_owned();

    let msg_ev = child.next_matching(STREAM_TIMEOUT, |e| {
        e["type"].as_str() == Some("message") && e["thread_id"].as_str() == Some(tid.as_str())
    });
    assert_eq!(msg_ev["is_root"], Json::Bool(true), "{msg_ev:?}");
    assert_eq!(msg_ev["body"].as_str(), Some("Approve release?"));
    assert_eq!(msg_ev["caller_actionable"], Json::Bool(true));

    verify_await_transitions(&work2, &home2, &child, &tid);
    verify_retract_and_restore(&work2, &home2, &child, &tid);
    verify_escalate_and_status(&work2, &home2, &child, &tid);

    child.send_signal(Signal::INT);
    let (status, _) = child.wait_exit(STREAM_TIMEOUT);
    assert_eq!(status.code(), Some(130));
}

#[test]
fn board_wait_inbox_never_mutates_shared_board_cursors() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-no-cursor-mutation");
    let env = init_board(&root, "alpha", "alp");
    let dir = board_dir(&env.work, &env.home, "alpha");
    let cursors_dir = env
        .home
        .join(".boards")
        .join(&dir)
        .join(layout::BOARD_CURSORS);
    let caller = BoardCaller::by_handle("georg").unwrap();
    let shared_cursor = cursors_dir.join(cursor_file_name(&caller));

    post_msg(
        &env.work,
        &env.home,
        "alpha",
        "eng",
        "first @georg",
        "alice",
    );

    let batch = sandbox
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--board",
            "alpha",
            "--local",
            "--timeout",
            "5s",
            "--as",
            "georg",
        ])
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .expect_json();
    assert_eq!(batch["count"].as_i64(), Some(1), "{batch:?}");
    assert!(
        !shared_cursor.exists(),
        "wait --inbox must never create shared cursor file"
    );

    sandbox
        .cmd(["board", "inbox", "--board", "alpha", "--as", "georg"])
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .expect_json();
    let before_bytes = std::fs::read(&shared_cursor).unwrap();

    post_msg(
        &env.work,
        &env.home,
        "alpha",
        "eng",
        "second @georg",
        "alice",
    );

    let cmd = sandbox
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--board",
            "alpha",
            "--local",
            "--stream",
            "--interval",
            "50ms",
            "--timeout",
            "30s",
            "--as",
            "georg",
        ])
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .command();
    let child = StreamChild::spawn(cmd);
    let ev = child.next_json(STREAM_TIMEOUT);
    assert_eq!(ev["body"].as_str(), Some("second @georg"));
    child.send_signal(Signal::INT);
    let (status, _) = child.wait_exit(STREAM_TIMEOUT);
    assert_eq!(status.code(), Some(130));

    let after_bytes = std::fs::read(&shared_cursor).unwrap();
    assert_eq!(
        before_bytes, after_bytes,
        "wait --inbox --stream must never mutate shared board cursors"
    );
}

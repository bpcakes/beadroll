use std::path::Path;
use std::time::Duration;

use beadroll_core::board::{BoardEvent, BoardOp, ClearAwaiting, RetractState, ThreadAwaitDelta};
use beadroll_core::id::{EventId, ReplicaId};
use beadroll_test_support::{Json, code, parse_json, path_text, within};
use rustix::process::Signal;

use super::regressions_monotonic::{
    alice_actor, append_raw_events, fixed_event_id, spawn_paused_thread_wait, wait_thread_cursor,
};
use super::{StreamChild, board_dir, init_board, post_msg, reply_msg};

fn run_cmd(work: &Path, home: &Path, args: &[&str]) -> Json {
    crate::sandbox()
        .cmd(args)
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json()
}

fn retract_event(
    id: EventId,
    replica: ReplicaId,
    dep: EventId,
    msg_uid: EventId,
    state: RetractState,
    reason: Option<&str>,
) -> BoardEvent {
    BoardEvent {
        id,
        replica,
        deps: vec![dep],
        actor: alice_actor(),
        op: BoardOp::MessageRetract {
            message_uid: msg_uid,
            state,
            reason: reason.map(str::to_owned),
        },
    }
}

fn wait_cursor(
    work: &Path,
    home: &Path,
    mode_flag: Option<&str>,
    cursor_path: &Path,
    timeout: &str,
) -> beadroll_test_support::Run {
    let mut args = vec!["board", "wait"];
    if let Some(flag) = mode_flag {
        args.push(flag);
    }
    args.extend([
        "--board",
        "alpha",
        "--local",
        "--cursor-file",
        path_text(cursor_path),
        "--interval",
        "50ms",
        "--timeout",
        timeout,
        "--as",
        "georg",
    ]);
    crate::sandbox()
        .cmd(args)
        .cwd(work)
        .env("BEAD_HOME", home)
        .run_json()
}

#[test]
fn board_wait_unread_previously_restored_reply_still_emits_later_retract_after_restart() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-unread-restored-retract");
    let env = init_board(&root, "alpha", "alp");
    let inbox_cursor = root.join("inbox-cursor.json");
    let all_cursor = root.join("all-cursor.json");

    // Baseline empty default (`all`) cursor file before the thread exists.
    assert_eq!(
        code(&wait_cursor(&env.work, &env.home, None, &all_cursor, "1s")),
        "TIMEOUT"
    );

    // Alice opens a thread, posts reply M, retracts M, and restores M BEFORE Georg sees M.
    let opened = post_msg(&env.work, &env.home, "alpha", "eng", "root @georg", "alice");
    let tid = opened["id"].as_str().unwrap().to_owned();
    let rep = reply_msg(
        &env.work,
        &env.home,
        "alpha",
        &tid,
        "restored reply",
        "alice",
    );
    let rep_id = rep["id"].as_str().unwrap().to_owned();
    run_cmd(
        &env.work,
        &env.home,
        &[
            "board", "retract", &rep_id, "oops", "--board", "alpha", "--as", "alice",
        ],
    );
    run_cmd(
        &env.work,
        &env.home,
        &[
            "board", "retract", &rep_id, "--undo", "--board", "alpha", "--as", "alice",
        ],
    );

    // Deliver M in both `--inbox` and default (`all`) cursor-file modes.
    let inbox_run = wait_cursor(&env.work, &env.home, Some("--inbox"), &inbox_cursor, "5s");
    assert_eq!(inbox_run.returncode(), 0, "{inbox_run:?}");
    let inbox_first: Json = parse_json(&inbox_run.stdout).unwrap();
    assert_eq!(inbox_first["count"].as_i64(), Some(2), "{inbox_first:?}");

    let all_run = wait_cursor(&env.work, &env.home, None, &all_cursor, "5s");
    assert_eq!(all_run.returncode(), 0, "{all_run:?}");
    let all_first: Json = parse_json(&all_run.stdout).unwrap();
    assert_eq!(all_first["count"].as_i64(), Some(2), "{all_first:?}");

    // Now Alice retracts M again: BOTH resumed watchers MUST emit `retract` for M!
    run_cmd(
        &env.work,
        &env.home,
        &[
            "board", "retract", &rep_id, "final", "--board", "alpha", "--as", "alice",
        ],
    );

    let all_retract_run = wait_cursor(&env.work, &env.home, None, &all_cursor, "5s");
    assert_eq!(all_retract_run.returncode(), 0, "{all_retract_run:?}");
    let all_retract: Json = parse_json(&all_retract_run.stdout).unwrap();
    assert_eq!(
        all_retract["events"][0]["type"].as_str(),
        Some("retract"),
        "{all_retract:?}"
    );
    assert_eq!(
        all_retract["events"][0]["id"].as_str(),
        Some(rep_id.as_str()),
        "{all_retract:?}"
    );

    let stream_cmd = sandbox
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--board",
            "alpha",
            "--local",
            "--stream",
            "--cursor-file",
            path_text(&inbox_cursor),
            "--interval",
            "50ms",
            "--timeout",
            "15s",
            "--as",
            "georg",
        ])
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .command();
    let child = StreamChild::spawn(stream_cmd);
    let ev = child.next_json(Duration::from_secs(10));
    assert_eq!(ev["type"].as_str(), Some("retract"), "{ev:?}");
    assert_eq!(ev["id"].as_str(), Some(rep_id.as_str()), "{ev:?}");
    assert_eq!(ev["reason"].as_str(), Some("final"), "{ev:?}");
    child.send_signal(Signal::INT);
    let (status, _) = child.wait_exit(Duration::from_secs(10));
    assert_eq!(status.code(), Some(130));
}

#[test]
fn board_wait_concurrent_branch_restore_retracted_before_persist_preserves_later_retract() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-concurrent-retract-flip");
    let env = init_board(&root, "alpha", "alp");
    let cursor_path = root.join("concurrent-retract-cursor.json");

    let opened = post_msg(&env.work, &env.home, "alpha", "eng", "root", "alice");
    let tid = opened["id"].as_str().unwrap().to_owned();
    let rep = reply_msg(&env.work, &env.home, "alpha", &tid, "reply", "alice");
    let rep_uid = EventId::parse(rep["uid"].as_str().unwrap()).unwrap();
    let dir = board_dir(&env.work, &env.home, "alpha");

    // Branch A retracts M at ts=15; seed cursor file at frontier [15].
    let rep_a = ReplicaId::parse("aaaaaaaa").unwrap();
    let rep_b = ReplicaId::parse("bbbbbbbb").unwrap();
    let r_a = fixed_event_id(1_700_000_015_000, 1);
    append_raw_events(
        &env.home,
        &dir,
        rep_a,
        &[retract_event(
            r_a,
            rep_a,
            rep_uid,
            rep_uid,
            RetractState::Retracted,
            Some("branch-a"),
        )],
    );
    assert_eq!(
        code(&wait_thread_cursor(
            &env.work,
            &env.home,
            &tid,
            &cursor_path,
            "1s"
        )),
        "TIMEOUT"
    );

    // Branch B independently retracts (ts=5) then restores (ts=20) -> frontier [15, 20], winner 20.
    let r_b = fixed_event_id(1_700_000_005_000, 1);
    let u_b = fixed_event_id(1_700_000_020_000, 1);
    append_raw_events(
        &env.home,
        &dir,
        rep_b,
        &[
            retract_event(
                r_b,
                rep_b,
                rep_uid,
                rep_uid,
                RetractState::Retracted,
                Some("b1"),
            ),
            retract_event(u_b, rep_b, r_b, rep_uid, RetractState::Active, None),
        ],
    );

    let gate = root.join("concurrent-persist-gate");
    let gate_ready = root.join("concurrent-persist-gate.ready");
    let gate_go = root.join("concurrent-persist-gate.go");
    let child = spawn_paused_thread_wait(&env.work, &env.home, &tid, &cursor_path, &gate);
    within(Duration::from_secs(10), || gate_ready.exists());

    // Before persist completes, Branch B adds clock-skewed retract (ts=10, dep=20) so fresh_heads
    // becomes {10, 15} (winner 15, retracted again) while 15 stays live and 20 is superseded!
    let r_b2 = fixed_event_id(1_700_000_010_000, 1);
    append_raw_events(
        &env.home,
        &dir,
        rep_b,
        &[retract_event(
            r_b2,
            rep_b,
            u_b,
            rep_uid,
            RetractState::Retracted,
            Some("b2"),
        )],
    );
    std::fs::write(&gate_go, b"").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let first: Json = parse_json(&String::from_utf8(out.stdout).unwrap()).unwrap();
    assert_eq!(
        first["events"][0]["type"].as_str(),
        Some("restore"),
        "{first:?}"
    );

    // Resuming MUST emit `retract` (never swallowed by stale branch-A survival)!
    let next = wait_thread_cursor(&env.work, &env.home, &tid, &cursor_path, "5s");
    assert_eq!(next.returncode(), 0, "{next:?}");
    let next_doc: Json = parse_json(&next.stdout).unwrap();
    assert_eq!(
        next_doc["events"][0]["type"].as_str(),
        Some("retract"),
        "{next_doc:?}"
    );
}

fn ask_handle_event(
    id: EventId,
    replica: ReplicaId,
    dep: EventId,
    thread_uid: EventId,
    handle: &str,
) -> BoardEvent {
    BoardEvent {
        id,
        replica,
        deps: vec![dep],
        actor: alice_actor(),
        op: BoardOp::ThreadAwait {
            thread_uid,
            delta: ThreadAwaitDelta {
                await_replace: None,
                await_add: vec![handle.to_owned()],
                await_clear: ClearAwaiting::Keep,
                kind: None,
            },
        },
    }
}

#[test]
fn board_wait_await_frontier_includes_all_retract_heads_under_clock_skew_without_repeating() {
    let sandbox = crate::sandbox();
    let root = sandbox
        .root()
        .join("board-wait-await-frontier-retract-heads");
    let env = init_board(&root, "alpha", "alp");
    let cursor_path = root.join("await-frontier-cursor.json");

    let opened = run_cmd(
        &env.work,
        &env.home,
        &[
            "board",
            "post",
            "eng",
            "please approve",
            "--board",
            "alpha",
            "--ask",
            "georg",
            "--as",
            "alice",
        ],
    );
    let tid = opened["id"].as_str().unwrap().to_owned();
    let thread_uid = EventId::parse(opened["uid"].as_str().unwrap()).unwrap();
    let ans = reply_msg(&env.work, &env.home, "alpha", &tid, "approved", "georg");
    let ans_uid = EventId::parse(ans["uid"].as_str().unwrap()).unwrap();
    let dir = board_dir(&env.work, &env.home, "alpha");

    // Branch A retracts georg's answer (ts=15) then adds an await op (ts=25).
    // Branch B independently retracts (ts=5) then restores (ts=20) so M is active (winner 20).
    let rep_a = ReplicaId::parse("aaaaaaaa").unwrap();
    let rep_b = ReplicaId::parse("bbbbbbbb").unwrap();
    let r_a = fixed_event_id(1_700_000_015_000, 1);
    let ask_carol = fixed_event_id(1_700_000_025_000, 1);
    let r_b = fixed_event_id(1_700_000_005_000, 1);
    let u_b = fixed_event_id(1_700_000_020_000, 1);
    append_raw_events(
        &env.home,
        &dir,
        rep_a,
        &[
            retract_event(r_a, rep_a, ans_uid, ans_uid, RetractState::Retracted, None),
            ask_handle_event(ask_carol, rep_a, r_a, thread_uid, "carol"),
        ],
    );
    append_raw_events(
        &env.home,
        &dir,
        rep_b,
        &[
            retract_event(r_b, rep_b, ans_uid, ans_uid, RetractState::Retracted, None),
            retract_event(u_b, rep_b, r_b, ans_uid, RetractState::Active, None),
        ],
    );
    assert_eq!(
        code(&wait_thread_cursor(
            &env.work,
            &env.home,
            &tid,
            &cursor_path,
            "1s"
        )),
        "TIMEOUT"
    );

    // Branch B adds clock-skewed retract (ts=10, dep=20) so M retracts again (heads {10, 15})
    // and georg's ask reactivates. Wait must emit `await` ONCE and NOT repeat on next poll!
    let r_b2 = fixed_event_id(1_700_000_010_000, 1);
    append_raw_events(
        &env.home,
        &dir,
        rep_b,
        &[retract_event(
            r_b2,
            rep_b,
            u_b,
            ans_uid,
            RetractState::Retracted,
            None,
        )],
    );

    let batch = wait_thread_cursor(&env.work, &env.home, &tid, &cursor_path, "5s");
    assert_eq!(batch.returncode(), 0, "{batch:?}");
    let doc: Json = parse_json(&batch.stdout).unwrap();
    assert!(
        doc["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["type"].as_str() == Some("await")
                && e["caller_actionable"] == Json::Bool(true)),
        "reactivated await must emit: {doc:?}"
    );

    let after = wait_thread_cursor(&env.work, &env.home, &tid, &cursor_path, "1s");
    assert_eq!(
        code(&after),
        "TIMEOUT",
        "await frontier including all retract heads must not repeat on subsequent polls: {after:?}"
    );
}

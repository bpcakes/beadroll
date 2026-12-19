use std::path::Path;

use beadroll_core::board::{ActorMeta, BoardEvent, BoardOp, ThreadAwaitDelta};
use beadroll_core::id::{EventId, ReplicaId};
use beadroll_test_support::{Json, Sandbox, code};

use super::super::regressions_monotonic::fixed_event_id;
use super::{
    BoardEnv, append_raw_events, board_replica, init_board, interrupt_after_escalation,
    wait_inbox_cursor,
};

fn post_question(env: &BoardEnv<'_>) -> Json {
    env.run_cmd(&[
        "board",
        "post",
        "eng",
        "request",
        "--kind",
        "question",
        "--as",
        "georg",
        "--offline",
    ])
}

fn escalate(env: &BoardEnv<'_>, tid: &str, actor: &str, kind: &str) {
    env.run_cmd(&[
        "board",
        "escalate",
        tid,
        "--kind",
        kind,
        "--as",
        actor,
        "--offline",
    ]);
}

fn check_escalation(event: &Json, previous: &str, kind: &str) {
    assert_eq!(event["type"].as_str(), Some("escalate"), "{event:?}");
    assert_eq!(event["previous_kind"].as_str(), Some(previous), "{event:?}");
    assert_eq!(event["kind"].as_str(), Some(kind), "{event:?}");
}

#[test]
fn fresh_inbox_watch_seeds_the_last_read_kind_even_after_it_was_superseded() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("kind-history");
    let env = init_board(&sandbox, &root, "alpha", "alp");
    let opened = post_question(&env);
    let tid = opened["id"].as_str().unwrap();
    escalate(&env, tid, "alice", "decision");
    let first = wait_inbox_cursor(&env, &root.join("first.json"), "3s").assert_json();
    check_escalation(&first["events"][0], "question", "decision");
    env.run_cmd(&["board", "inbox", "--local", "--as", "georg"]);
    escalate(&env, tid, "alice", "approval");
    escalate(&env, tid, "alice", "blocker");
    let resumed = wait_inbox_cursor(&env, &root.join("second.json"), "3s").assert_json();
    assert_eq!(resumed["count"].as_i64(), Some(1), "{resumed:?}");
    check_escalation(&resumed["events"][0], "decision", "blocker");
}

#[test]
fn fresh_and_resumed_inbox_watches_agree_on_the_callers_own_kind_changes() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("own-kinds");
    let env = init_board(&sandbox, &root, "alpha", "alp");
    let before_open = root.join("before-open.json");
    let after_open = root.join("after-open.json");
    env.post_msg("alpha", "eng", "earlier", "alice");
    wait_inbox_cursor(&env, &before_open, "3s").assert_json();
    let opened = post_question(&env);
    let tid = opened["id"].as_str().unwrap();
    wait_inbox_cursor(&env, &after_open, "3s").assert_json();
    env.run_cmd(&["board", "inbox", "--local", "--as", "georg"]);
    escalate(&env, tid, "georg", "decision");
    escalate(&env, tid, "alice", "blocker");

    for cursor in [root.join("fresh.json"), before_open, after_open.clone()] {
        let batch = wait_inbox_cursor(&env, &cursor, "3s").assert_json();
        assert_eq!(batch["count"].as_i64(), Some(1), "{cursor:?} {batch:?}");
        check_escalation(&batch["events"][0], "decision", "blocker");
    }

    escalate(&env, tid, "alice", "approval");
    let next = wait_inbox_cursor(&env, &after_open, "3s").assert_json();
    check_escalation(&next["events"][0], "blocker", "approval");
}

fn concurrent_escalations<'s>(
    sandbox: &'s Sandbox,
    root: &Path,
    own_kind: Option<&str>,
) -> BoardEnv<'s> {
    let env = init_board(sandbox, root, "alpha", "alp");
    let prior = root.join("prior.json");
    env.post_msg("alpha", "eng", "earlier", "alice");
    wait_inbox_cursor(&env, &prior, "3s").assert_json();
    let opened = post_question(&env);
    let thread_uid = EventId::parse(opened["uid"].as_str().unwrap()).unwrap();
    let dir = env.board_dir("alpha");
    let local = board_replica(&env.home, &dir);
    let local_number = u32::from_str_radix(local.as_str(), 16).unwrap();
    let add = |offset: u32, by: &str, kind: &str, parent| {
        let replica = ReplicaId::from_u32(local_number ^ offset);
        let id = fixed_event_id(thread_uid.millis() + u64::from(offset), 1);
        append_raw_events(
            &env.home,
            &dir,
            replica,
            &[BoardEvent {
                id,
                replica,
                deps: vec![parent],
                actor: ActorMeta::named(by),
                op: BoardOp::ThreadAwait {
                    thread_uid,
                    delta: ThreadAwaitDelta {
                        kind: Some(kind.to_owned()),
                        ..ThreadAwaitDelta::default()
                    },
                },
            }],
        );
        id
    };
    add(1, "alice", "decision", thread_uid);
    let parent = own_kind.map_or(thread_uid, |kind| add(2, "georg", kind, thread_uid));
    add(3, "alice", "blocker", parent);
    env
}

#[test]
fn concurrent_escalations_step_their_own_kinds_in_delivery_order() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("concurrent-kinds");
    let env = concurrent_escalations(&sandbox, &root, None);
    let cursor = root.join("prior.json");
    let first = wait_inbox_cursor(&env, &cursor, "3s").assert_json();
    assert_eq!(first["count"].as_i64(), Some(2), "{first:?}");
    check_escalation(&first["events"][0], "question", "decision");
    check_escalation(&first["events"][1], "decision", "blocker");
    assert_eq!(code(&wait_inbox_cursor(&env, &cursor, "300ms")), "TIMEOUT");
}

#[test]
fn interrupted_concurrent_escalations_resume_from_the_kind_actually_flushed() {
    for own_kind in [None, Some("approval")] {
        let (sandbox, machine) = crate::fresh_this_build_machine("watcher");
        let root = sandbox.root().join("interrupted-kinds");
        let env = concurrent_escalations(&sandbox, &root, own_kind);
        let cursor = root.join("prior.json");
        let first = interrupt_after_escalation(&machine, &env, &cursor);
        let resumed = wait_inbox_cursor(&env, &cursor, "3s").assert_json();
        assert_eq!(resumed["count"].as_i64(), Some(1), "{resumed:?}");
        check_escalation(&resumed["events"][0], "decision", "blocker");
        check_escalation(&first, own_kind.unwrap_or("question"), "decision");
    }
}

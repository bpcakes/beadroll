use std::path::Path;

use beadroll_core::board::{ActorMeta, BoardEvent, BoardOp, ThreadAwaitDelta};
use beadroll_core::id::{EventId, ReplicaId};
use beadroll_test_support::{Json, code};

use super::super::regressions_monotonic::fixed_event_id;
use super::{
    BoardEnv, append_raw_events, board_dir, board_replica, init_board, interrupt_after_escalation,
    post_msg, run_cmd, wait_inbox_cursor,
};

fn post_question(env: &BoardEnv) -> Json {
    run_cmd(
        &env.work,
        &env.home,
        &[
            "board",
            "post",
            "eng",
            "request",
            "--kind",
            "question",
            "--as",
            "georg",
            "--offline",
        ],
    )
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
    let env = init_board(&root, "alpha", "alp");
    let opened = post_question(&env);
    let tid = opened["id"].as_str().unwrap();
    let escalate = |kind| {
        run_cmd(
            &env.work,
            &env.home,
            &[
                "board",
                "escalate",
                tid,
                "--kind",
                kind,
                "--as",
                "alice",
                "--offline",
            ],
        )
    };
    escalate("decision");
    let first = wait_inbox_cursor(&env, &root.join("first.json"), "3s").assert_json();
    check_escalation(&first["events"][0], "question", "decision");
    run_cmd(
        &env.work,
        &env.home,
        &["board", "inbox", "--local", "--as", "georg"],
    );
    escalate("approval");
    escalate("blocker");
    let resumed = wait_inbox_cursor(&env, &root.join("second.json"), "3s").assert_json();
    assert_eq!(resumed["count"].as_i64(), Some(1), "{resumed:?}");
    check_escalation(&resumed["events"][0], "decision", "blocker");
}

fn concurrent_escalations(root: &Path) -> BoardEnv {
    let env = init_board(root, "alpha", "alp");
    let prior = root.join("prior.json");
    post_msg(&env.work, &env.home, "alpha", "eng", "earlier", "alice");
    wait_inbox_cursor(&env, &prior, "3s").assert_json();
    let opened = post_question(&env);
    let thread_uid = EventId::parse(opened["uid"].as_str().unwrap()).unwrap();
    let dir = board_dir(&env.work, &env.home, "alpha");
    let local = board_replica(&env.home, &dir);
    let local_number = u32::from_str_radix(local.as_str(), 16).unwrap();
    for (offset, kind) in [(1, "decision"), (2, "blocker")] {
        let replica = ReplicaId::from_u32(local_number ^ offset);
        let id = fixed_event_id(thread_uid.millis() + u64::from(offset), 1);
        append_raw_events(
            &env.home,
            &dir,
            replica,
            &[BoardEvent {
                id,
                replica,
                deps: vec![thread_uid],
                actor: ActorMeta::named("alice"),
                op: BoardOp::ThreadAwait {
                    thread_uid,
                    delta: ThreadAwaitDelta {
                        kind: Some(kind.to_owned()),
                        ..ThreadAwaitDelta::default()
                    },
                },
            }],
        );
    }
    env
}

#[test]
fn concurrent_escalations_step_their_own_kinds_in_delivery_order() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("concurrent-kinds");
    let env = concurrent_escalations(&root);
    let cursor = root.join("prior.json");
    let first = wait_inbox_cursor(&env, &cursor, "3s").assert_json();
    assert_eq!(first["count"].as_i64(), Some(2), "{first:?}");
    check_escalation(&first["events"][0], "question", "decision");
    check_escalation(&first["events"][1], "decision", "blocker");
    assert_eq!(code(&wait_inbox_cursor(&env, &cursor, "300ms")), "TIMEOUT");
}

#[test]
fn interrupted_concurrent_escalations_resume_from_the_kind_actually_flushed() {
    let (sandbox, machine) = crate::fresh_this_build_machine("watcher");
    let root = sandbox.root().join("interrupted-kinds");
    let env = concurrent_escalations(&root);
    let cursor = root.join("prior.json");
    let first = interrupt_after_escalation(&machine, &env, &cursor);
    let resumed = wait_inbox_cursor(&env, &cursor, "3s").assert_json();
    assert_eq!(resumed["count"].as_i64(), Some(1), "{resumed:?}");
    check_escalation(&resumed["events"][0], "decision", "blocker");
    check_escalation(&first, "question", "decision");
}

use std::path::Path;

use beadroll_core::board::{ActorMeta, BoardEvent, BoardOp, ClearAwaiting, MessageAwaitDelta};
use beadroll_core::id::{EventId, ReplicaId};
use beadroll_test_support::{Gate, Json, Machine, code, parse_json};

use super::super::regressions_monotonic::{append_raw_events, fixed_event_id};
use super::{
    BoardEnv, append_compound_ask_and_blocker, board_replica, hidden_compound_ask, inbox_args,
    inbox_stream, new_thread_after_inbox, replace_escalation, retract_clearing_reply,
    wait_inbox_cursor,
};

fn replace_during_delivery(
    machine: &Machine,
    env: &BoardEnv<'_>,
    cursor: &Path,
    on_replaced: impl FnOnce(),
) -> Json {
    let cmd = machine
        .cmd(inbox_args(cursor, "10s").chain(["--json"]))
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home);
    let gate = Gate::from_path(cursor.with_extension("replace"));
    let (run, ()) = gate.run_at("wait.cursor.before-persist", cmd, || {
        replace_escalation(env);
        on_replaced();
    });
    let batch = run.assert_json();
    let first = &batch["events"][0];
    assert_eq!(first["type"].as_str(), Some("escalate"));
    assert_eq!(first["kind"].as_str(), Some("blocker"));
    batch
}

#[test]
fn replacing_a_first_escalation_preserves_visibility_of_an_independent_delivered_reply() {
    let (sandbox, machine) = crate::fresh_this_build_machine("watcher");
    let (env, cursor, opened) =
        new_thread_after_inbox(&sandbox, &sandbox.root().join("concurrent-reply"));
    let root = EventId::parse(opened["uid"].as_str().unwrap()).unwrap();
    let dir = env.board_dir("alpha");
    let ask = append_compound_ask_and_blocker(&env.home, &dir, root, root);
    let local = board_replica(&env.home, &dir);
    let replica = ReplicaId::from_u32(u32::from_str_radix(local.as_str(), 16).unwrap() ^ 1);
    let reply = fixed_event_id(ask.millis() + 1, 1);
    append_raw_events(
        &env.home,
        &dir,
        replica,
        &[BoardEvent {
            id: reply,
            replica,
            deps: vec![root],
            actor: ActorMeta::named("bob"),
            op: BoardOp::MessageAdd {
                thread_uid: root,
                reply_to: None,
                body: "independent reply".to_owned(),
                await_delta: MessageAwaitDelta {
                    await_clear: ClearAwaiting::Clear,
                    ..MessageAwaitDelta::default()
                },
            },
        }],
    );

    let batch = replace_during_delivery(&machine, &env, &cursor, || {});
    let events = batch["events"].as_array().unwrap();
    assert_eq!(events[1]["type"].as_str(), Some("await"));
    assert_eq!(events[2]["uid"].as_str(), Some(reply.to_string().as_str()));
    retract_clearing_reply(&env, &events[2]);
    let resumed = inbox_stream(&machine, &env, &cursor, "1s").run_json();
    assert_eq!(code(&resumed), "TIMEOUT", "{resumed:?}");
    let rows: Vec<_> = resumed
        .stdout
        .lines()
        .map(|line| parse_json(line).unwrap())
        .collect();
    let kinds: Vec<_> = rows.iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["escalate", "await", "retract"]);
    assert_eq!(rows[0]["kind"].as_str(), Some("question"));
    assert_eq!(rows[2]["uid"], events[2]["uid"]);
}

#[test]
fn stale_first_escalation_cannot_replace_a_newer_delivery_receipt() {
    let (sandbox, machine) = crate::fresh_this_build_machine("watcher");
    let (env, cursor, reply) =
        hidden_compound_ask(&sandbox, &sandbox.root().join("concurrent-receipt"));
    let original = replace_during_delivery(&machine, &env, &cursor, || {
        let current = wait_inbox_cursor(&env, &cursor, "3s").assert_json();
        assert_eq!(current["events"][0]["kind"].as_str(), Some("question"));
    });
    assert_eq!(code(&wait_inbox_cursor(&env, &cursor, "300ms")), "TIMEOUT");
    retract_clearing_reply(&env, &reply);
    let resumed = wait_inbox_cursor(&env, &cursor, "3s").assert_json();
    assert_eq!(resumed["count"].as_i64(), Some(1), "{resumed:?}");
    assert_eq!(resumed["events"][0]["type"].as_str(), Some("await"));
    assert_eq!(resumed["events"][0]["uid"], original["events"][0]["uid"]);
}

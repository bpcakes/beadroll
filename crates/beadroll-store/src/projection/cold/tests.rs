use std::path::Path;

use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, MAX_DEPTH, Object, Value};
use beadroll_core::projection::{project, project_with};
use beadroll_core::replay::replay;
use beadroll_core::state::{Issue, State};
use beadroll_test_support::events::{Event, creation, ordered_id as id, titled, writer_id};

use super::{WORKER_STACK_BYTES, last_workers, prepare, prepare_up_to, reset_workers};
use crate::journal::{append_events, load_journal};
use crate::projection::{projection, read_texts, texts_path};
use crate::settings::Settings;
use crate::workspace::Workspace;

const HERE: &str = "0000aa01";
const PARALLEL_THRESHOLD: usize = 10_240;

fn workspace(home: &Path, workers: usize) -> Workspace {
    let mut settings = Settings::at_home(home, None);
    settings.build = Some("test-build".to_owned());
    settings.prepare_workers = workers;
    let ws = crate::testing::workspace(settings, "store");
    std::fs::create_dir_all(ws.events_dir.join(HERE)).unwrap();
    ws
}

fn event(n: u128, deps: &[u128], op: &str, issue: u128, data: Object) -> Value {
    let deps: Vec<String> = deps.iter().map(|dep| id(*dep)).collect();
    Event::new(&id(n), op)
        .replica(HERE)
        .deps(&deps)
        .issue(&id(issue))
        .data(Value::from(data))
        .json()
}

fn nested_value(depth: usize) -> Value {
    let mut value = Value::from(0);
    for _ in 0..depth {
        let mut obj = Object::new();
        obj.insert("a".into(), value);
        value = Value::from(obj);
    }
    value
}

fn large_events(count: usize) -> Vec<Value> {
    let issue_count: u128 = 32;
    let mut events = Vec::with_capacity(count);
    events.push(event(
        1,
        &[],
        "init",
        1,
        Fields::new()
            .with("prefix", "pr")
            .with("name", "cold")
            .into_object(),
    ));
    for n in 2..=(issue_count + 1) {
        let mut data = creation(&format!("pr-{n}"));
        if n <= 9 {
            data.insert(
                "extra".into(),
                Fields::new()
                    .with("deep", nested_value(MAX_DEPTH - 6))
                    .into_value(),
            );
        }
        events.push(event(n, &[n - 1], "create", n, data));
    }
    for n in (issue_count + 2)..=(count as u128) {
        let issue = 2 + (n * 7) % issue_count;
        let (op, data) = match n % 5 {
            0 => ("set", titled(&format!("title {n}"))),
            1 => (
                "comment",
                Fields::new()
                    .with("text", format!("comment {n}"))
                    .into_object(),
            ),
            2 => (
                "dep_add",
                Fields::new()
                    .with("to", id(2 + (n % issue_count)))
                    .with("type", "parent-child")
                    .into_object(),
            ),
            3 => ("close", Object::new()),
            _ => ("reopen", Fields::new().with("reason", "next").into_object()),
        };
        events.push(event(n, &[n - 1], op, issue, data));
    }
    events
}

fn summary(state: &State) -> String {
    let issues: Vec<String> = (state.issues_by_key().iter())
        .map(|issue| format!("{issue:?}"))
        .collect();
    format!("{issues:?} {:?} {:?}", state.integrity(), state.renames())
}

fn hydrated(ws: &Workspace) -> State {
    let mut state = projection(ws).unwrap().into_state();
    let uids: Vec<EventId> = state.issues().map(Issue::uid).collect();
    assert!(read_texts(ws, &mut state, uids));
    state
}

#[test]
fn cold_rebuild_with_workers_matches_serial_projection_cache_and_extension() {
    let events = large_events(PARALLEL_THRESHOLD + 64);

    let serial_home = tempfile::tempdir().unwrap();
    let serial_ws = workspace(serial_home.path(), 0);
    append_events(&serial_ws, writer_id(HERE), &events).unwrap();
    reset_workers();
    let serial_proj = projection(&serial_ws).unwrap();
    assert_eq!(last_workers(), 0);

    let parallel_home = tempfile::tempdir().unwrap();
    let parallel_ws = workspace(parallel_home.path(), 3);
    append_events(&parallel_ws, writer_id(HERE), &events).unwrap();
    reset_workers();
    let parallel_proj = projection(&parallel_ws).unwrap();
    assert!(last_workers() > 0, "expected replay workers to run");

    let (serial_enc, _) = serial_proj.encode(0);
    let (parallel_enc, _) = parallel_proj.encode(0);
    assert_eq!(serial_enc.state, parallel_enc.state);
    assert_eq!(serial_enc.index, parallel_enc.index);
    let serial_texts = std::fs::read(texts_path(&serial_ws)).unwrap();
    let parallel_texts = std::fs::read(texts_path(&parallel_ws)).unwrap();
    assert!(!serial_texts.is_empty());
    assert_eq!(serial_texts, parallel_texts);

    // Reload from the saved cache without triggering another cold rebuild.
    reset_workers();
    let reloaded = hydrated(&parallel_ws);
    assert_eq!(last_workers(), 0);
    assert_eq!(
        summary(&reloaded),
        summary(&replay(load_journal(&parallel_ws).unwrap()).unwrap())
    );

    // Extend the cached projection incrementally and verify against serial replay.
    let next = (events.len() as u128) + 1;
    let tail = [
        event(next, &[next - 1], "set", 2, titled("after rebuild")),
        event(
            next + 1,
            &[next],
            "comment",
            3,
            Fields::new().with("text", "extended").into_object(),
        ),
    ];
    append_events(&parallel_ws, writer_id(HERE), &tail).unwrap();
    reset_workers();
    let extended = hydrated(&parallel_ws);
    assert_eq!(last_workers(), 0);
    assert_eq!(
        summary(&extended),
        summary(&replay(load_journal(&parallel_ws).unwrap()).unwrap())
    );
}

#[test]
fn prepare_handles_deep_nested_json_across_worker_lanes() {
    const { assert!(WORKER_STACK_BYTES >= 4 * 1024 * 1024) };
    let home = tempfile::tempdir().unwrap();
    let ws = workspace(home.path(), 3);
    let events = large_events(PARALLEL_THRESHOLD + 32);
    append_events(&ws, writer_id(HERE), &events).unwrap();
    let journal = load_journal(&ws).unwrap();
    let expected = project(journal.clone()).unwrap();

    reset_workers();
    let actual = project_with(journal, 3, prepare).unwrap();
    assert!(last_workers() > 0);
    let (exp_enc, exp_places) = expected.encode(0);
    let (act_enc, act_places) = actual.encode(0);
    assert_eq!(exp_enc.state, act_enc.state);
    assert_eq!(exp_enc.index, act_enc.index);
    assert_eq!(exp_enc.texts, act_enc.texts);
    assert_eq!(exp_places, act_places);
}

#[test]
fn prepare_completes_unspawned_groups_locally_while_workers_run() {
    fn limited_prepare(groups: &[beadroll_core::replay::Group<'_>]) {
        prepare_up_to(groups, 1);
    }

    let home = tempfile::tempdir().unwrap();
    let ws = workspace(home.path(), 3);
    let events = large_events(PARALLEL_THRESHOLD * 2 + 32);
    append_events(&ws, writer_id(HERE), &events).unwrap();
    let journal = load_journal(&ws).unwrap();
    let expected = project(journal.clone()).unwrap();

    reset_workers();
    let actual = project_with(journal, 3, limited_prepare).unwrap();
    assert_eq!(last_workers(), 1);
    let (exp_enc, exp_places) = expected.encode(0);
    let (act_enc, act_places) = actual.encode(0);
    assert_eq!(exp_enc.state, act_enc.state);
    assert_eq!(exp_enc.index, act_enc.index);
    assert_eq!(exp_enc.texts, act_enc.texts);
    assert_eq!(exp_places, act_places);
}

use beadroll_core::id::EventId;
use beadroll_core::json::{Int, Value};
use beadroll_core::replay::replay;
use beadroll_test_support::events::{Event, id_at, journal};
use beadroll_test_support::json;

use super::{ClaimActivity, claims};
use crate::commands::{Context, OutputMode};
use crate::testing::{actor, tracker, workspace};

#[test]
fn thread_activity_clamps_future_timestamps_and_tracks_last_event() {
    let init_id = id_at(1_790_000_000_000, 1);
    let create_id = id_at(1_790_000_060_000, 2);
    let later_id = id_at(1_790_000_180_000, 3);
    let st = replay(journal(&[
        Event::new(&init_id, "init").replica("0000aa01").json(),
        Event::new(&create_id, "create")
            .replica("0000aa01")
            .deps(&[&init_id])
            .data(json!({"key": "ex-1", "fields": {"title": "Task"}}))
            .json(),
        Event::new(&later_id, "comment")
            .replica("0000aa01")
            .actor(json!({"agent": "codex", "thread": "t-1"}))
            .deps(&[&create_id])
            .issue(&create_id)
            .data(json!({"text": "note"}))
            .json(),
    ]))
    .unwrap();
    let fallback = EventId::parse(&create_id).unwrap();
    let expected_last = EventId::parse(&later_id).unwrap();

    let recorded = ClaimActivity::for_thread(&st, "0000aa01", Some("codex"), Some("t-1"), fallback);
    assert_eq!(recorded.millis(), expected_last.millis());
    assert_eq!(recorded.idle_minutes(1_790_000_000.0), 0.0);
    assert_eq!(
        recorded.view(1_790_000_000.0).idle_minutes,
        Some(Int::from(0))
    );
    assert_eq!(recorded.idle_minutes(1_790_000_330.0), 2.0);
    assert_eq!(
        recorded.view(1_790_000_330.0).idle_minutes,
        Some(Int::from(2))
    );

    let unseen = ClaimActivity::for_thread(&st, "0000aa01", Some("codex"), Some("other"), fallback);
    assert_eq!(unseen.millis(), fallback.millis());
}

#[test]
fn claims_clamps_idle_minutes_and_shows_idle_span_only_from_one_hour() {
    let (sandbox, machine) = tracker();
    let created = machine.expect_json(["create", "Skewed claim"]);
    let key = created
        .get("id")
        .and_then(Value::as_str)
        .unwrap()
        .to_owned();
    machine.bead(["claim", &key]);

    let ws = workspace(&machine, sandbox.origin(), &[]);
    let who = actor(&machine);
    let ctx_json = Context::new(&ws, &who, OutputMode::Json);
    let outcome = claims(&ctx_json, 0.0).expect("claims succeeds");
    let result = outcome.result();
    let listed = result.get("claims").and_then(Value::as_array).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].get("idle_minutes"), Some(&Value::from(0)));

    let st = ctx_json.tracker_outline().unwrap();
    let claim_secs = st.resolve(&key).unwrap().claim().unwrap().id.millis() as f64 / 1000.0;
    let ctx_human = Context::new(&ws, &who, OutputMode::Human);

    let fresh = claims(&ctx_human, claim_secs + 30.0 * 60.0).expect("fresh");
    assert!(
        !fresh.lines[0].text().contains("idle "),
        "{}",
        fresh.lines[0].text()
    );

    let hours = claims(&ctx_human, claim_secs + 130.0 * 60.0).expect("hours");
    assert!(
        hours.lines[0].text().ends_with("  idle 2h"),
        "{}",
        hours.lines[0].text()
    );

    let days = claims(&ctx_human, claim_secs + 4.0 * 86_400.0).expect("days");
    assert!(
        days.lines[0].text().ends_with("  idle 4d"),
        "{}",
        days.lines[0].text()
    );
}

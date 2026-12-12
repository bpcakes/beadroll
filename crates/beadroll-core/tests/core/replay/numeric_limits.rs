use beadroll_core::id::EventId;
use beadroll_core::journal::{Journal, JournalOrder, Problem};
use beadroll_core::json::Int;
use beadroll_core::projection::{Extended, Record, project};
use beadroll_core::replay::replay;
use beadroll_test_support::events::{Event, id, journal};
use beadroll_test_support::{Json, json};

#[test]
fn a_long_key_written_by_the_old_importer_still_replays() {
    let mut journal = Journal::new();
    journal.add_segment(
        include_bytes!("numeric_limits/legacy-import.jsonl"),
        "e28233b5",
        "events/e28233b5/000001.jsonl",
    );
    let state = replay(journal).unwrap();
    assert!(state.integrity().is_empty(), "{:?}", state.integrity());
    let key = format!("x.{}", "1".repeat(40));
    let issue = state.resolve(&key).unwrap();
    assert_eq!(issue.key(), key);
    assert_eq!(state.issues().count(), 1);
}

fn next(n: u64, op: &str, data: Json) -> Json {
    Event::new(&id(n), op)
        .deps(&[&id(n - 1)])
        .issue(&id(2))
        .data(data)
        .json()
}

fn claimed(generation: i128) -> Vec<Json> {
    vec![
        Event::new(&id(1), "init")
            .data(json!({"prefix": "ex"}))
            .json(),
        next(
            2,
            "create",
            json!({"key": "ex-1", "fields": {"title": "kept"}}),
        ),
        next(
            3,
            "claim",
            json!({"generation": (Json::Int(Int::from_i128(generation)))}),
        ),
    ]
}

#[test]
fn exhausted_reclaim_reports_integrity_without_changing_the_issue() {
    let mut events = claimed(i128::MAX);
    events.push(next(4, "release", json!({"claim": (id(3))})));
    let before = replay(journal(&events)).unwrap();
    let saved = project(journal(&events)).unwrap();
    events.push(next(5, "claim", json!({})));
    let after = replay(journal(&events)).unwrap();
    let uid = EventId::parse(&id(2)).unwrap();
    assert_eq!(
        before.detail(before.issue(uid).unwrap().hydrated().unwrap()),
        after.detail(after.issue(uid).unwrap().hydrated().unwrap())
    );
    assert_eq!(after.integrity().len(), 1);
    assert_eq!(after.integrity()[0].event, EventId::parse(&id(5)));
    assert_eq!(
        after.integrity()[0].problem,
        "claim generation is beyond what bead counts"
    );
    if let Extended::Applied(extended) = saved
        .prepare_extension(vec![Record {
            value: events[4].clone(),
            replica: "a".into(),
            origin: "native".into(),
            order: JournalOrder::Sequenced,
        }])
        .apply()
        .unwrap()
    {
        assert_eq!(extended.state().integrity(), after.integrity());
        assert_eq!(
            extended
                .state()
                .detail(extended.state().issue(uid).unwrap().hydrated().unwrap()),
            after.detail(after.issue(uid).unwrap().hydrated().unwrap())
        );
    }
}

#[test]
fn reported_exhaustion_does_not_refuse_a_valid_takeover() {
    let mut events = claimed(i128::MAX - 1);
    let takeover = Event::new(&id(4), "claim")
        .replica("b")
        .deps(&[&id(3)])
        .issue(&id(2))
        .data(json!({"takeover": (id(3)), "reason": "handoff"}))
        .json();
    events.push(takeover.clone());
    let mut journal = journal(&events);
    let expected = replay(journal.clone()).unwrap();
    let uid = EventId::parse(&id(2)).unwrap();
    let claim = expected.issue(uid).unwrap().claim().unwrap();
    assert_eq!(claim.id, EventId::parse(&id(4)).unwrap());
    assert_eq!(claim.generation, Int::from_i128(i128::MAX));

    let problem = "claim generation is beyond what bead counts";
    journal.report(Problem {
        event: Some(claim.id),
        origin: "reader".into(),
        problem: problem.into(),
    });
    journal.add(takeover, "b", "copy", JournalOrder::Sequenced);
    let state = replay(journal).unwrap();
    assert_eq!(state.issue(uid).unwrap().claim(), Some(claim));
    assert_eq!(state.integrity().len(), 1);
    let report = &state.integrity()[0];
    assert_eq!(report.event, Some(claim.id));
    assert_eq!(report.origin.as_deref(), Some("reader"));
    assert_eq!(report.problem, problem);
}

#[test]
fn exhausted_takeover_keeps_the_owner_and_does_not_silence_its_release() {
    for direct in [true, false] {
        let mut events = claimed(if direct { i128::MAX } else { i128::MAX - 1 });
        let claim = if direct {
            3
        } else {
            events.push(next(4, "release", json!({"claim": (id(3))})));
            events.push(next(5, "claim", json!({})));
            5
        };
        let before = replay(journal(&events)).unwrap();
        let takeover = Event::new(&id(claim + 1), "claim")
            .replica("b")
            .deps(&[&id(claim)])
            .issue(&id(2))
            .data(json!({"takeover": (id(claim)), "reason": "handoff"}))
            .json();
        events.push(takeover);
        let after = replay(journal(&events)).unwrap();
        let uid = EventId::parse(&id(2)).unwrap();
        assert_eq!(
            before.detail(before.issue(uid).unwrap().hydrated().unwrap()),
            after.detail(after.issue(uid).unwrap().hydrated().unwrap())
        );
        assert_eq!(after.integrity().len(), 1);
        events.push(
            Event::new(&id(claim + 2), "release")
                .deps(&[&id(claim)])
                .issue(&id(2))
                .data(json!({"claim": (id(claim))}))
                .json(),
        );
        let released = replay(journal(&events)).unwrap();
        let issue = released.issue(uid).unwrap();
        assert!(issue.claim().is_none());
        assert_eq!(issue.status(), "open");
        assert_eq!(
            issue
                .hydrated()
                .unwrap()
                .claim_history()
                .last()
                .unwrap()
                .how,
            beadroll_core::state::ClaimEnding::Release
        );
        assert_eq!(released.integrity().len(), 1);
        assert_eq!(
            released.integrity()[0].event,
            EventId::parse(&id(claim + 1))
        );

        let mut reported = journal(&events);
        reported.add_segment(b"not-json\n", "a", "reader");
        let retried = replay(reported).unwrap();
        assert_eq!(
            retried.detail(retried.issue(uid).unwrap().hydrated().unwrap()),
            released.detail(issue.hydrated().unwrap())
        );
        let (report, failures) = retried.integrity().split_first().unwrap();
        assert_eq!(report.origin.as_deref(), Some("reader:1"));
        assert_eq!(failures, released.integrity());
    }
}

#[test]
fn exhaustion_retry_keeps_a_missing_takeover_target_unsettled() {
    let mut events = claimed(i128::MAX);
    events.push(next(4, "claim", json!({"takeover": (id(3))})));
    events.push(next(5, "claim", json!({"takeover": (id(99))})));
    let saved = project(journal(&events)).unwrap();
    assert!(!saved.extendable());
    let problem = |state: &beadroll_core::state::State| {
        state
            .integrity()
            .iter()
            .find(|entry| entry.event == EventId::parse(&id(5)))
            .unwrap()
            .problem
            .clone()
    };
    assert_eq!(
        problem(saved.state()),
        "takeover names a claim that is not a claim on this issue"
    );
    let arrived = Event::new(&id(99), "claim")
        .deps(&[&id(5)])
        .issue(&id(2))
        .json();
    events.push(arrived.clone());
    let full = replay(journal(&events)).unwrap();
    assert_eq!(
        problem(&full),
        "takeover of a claim its writer had not seen"
    );
    assert!(matches!(
        saved
            .prepare_extension(vec![Record {
                value: arrived,
                replica: "a".into(),
                origin: "native".into(),
                order: JournalOrder::Sequenced,
            }])
            .apply()
            .unwrap(),
        Extended::Replay
    ));
}

use beadroll_core::event::Field;
use beadroll_core::journal::JournalOrder;
use beadroll_core::projection::{Extended, Projection, Record, project};
use beadroll_core::state::WorkTip;
use beadroll_test_support::events::{Event, id, journal, state, uid};
use beadroll_test_support::{Json, json};

use crate::fixtures::{chained, init};

fn at(branch: &str, commit: &str) -> Json {
    json!({"branch": branch, "commit": commit})
}

fn placed(event: Event, place: Option<Json>) -> Json {
    match place {
        Some(place) => event.with("where", place).json(),
        None => event.json(),
    }
}

fn base_events() -> Vec<Json> {
    vec![
        init(0).json(),
        placed(
            chained(1, "create").data(json!({"key": "ex-one", "fields": {"title": "one"}})),
            Some(at("main", "m0")),
        ),
    ]
}

fn ev(n: u64, replica: &str, thread: &str, deps: &[u64], op: &str, data: Json) -> Event {
    let dep_ids: Vec<String> = deps.iter().map(|d| id(*d)).collect();
    let dep_refs: Vec<&str> = dep_ids.iter().map(String::as_str).collect();
    Event::new(&id(n), op)
        .replica(replica)
        .deps(&dep_refs)
        .actor(json!({"agent": "test", "thread": thread}))
        .issue(&id(1))
        .data(data)
}

fn online() -> Json {
    json!({"mode": "online", "generation": 1})
}

fn offline() -> Json {
    json!({"mode": "offline", "generation": 1})
}

fn extend_with(proj: Projection, texts: &[u8], extra: &[(&str, Json)]) -> Projection {
    let records: Vec<Record> = extra
        .iter()
        .map(|(replica, value)| Record {
            value: value.clone(),
            replica: (*replica).to_owned(),
            origin: "extra".to_owned(),
            order: JournalOrder::Sequenced,
        })
        .collect();
    let mut extension = proj.prepare_extension(records);
    let wanted: Vec<_> = extension.wanted_texts().to_vec();
    for (uid, place) in wanted {
        extension
            .read_texts(uid, place, place.bytes_in(texts).unwrap())
            .unwrap();
    }
    match extension.apply().unwrap() {
        Extended::Applied(next) => *next,
        Extended::Replay => panic!("expected incremental projection extension"),
    }
}

#[test]
fn unplaced_release_preserves_tip_provenance_across_reopen_and_follow_up_comments() {
    let fresh = WorkTip {
        branch: Some("feat/fresh"),
        commit: "fresh",
    };
    for (o, r) in [(3u64, 4u64), (4, 3)] {
        let mut events = base_events();
        events.extend([
            placed(
                ev(2, "a", "p", &[1], "claim", offline()),
                Some(at("feat/old", "old")),
            ),
            placed(
                ev(o, "b", "other", &[2], "reopen", json!({})),
                Some(at("main", "m1")),
            ),
            placed(ev(r, "a", "p", &[2], "release", json!({})), None),
        ]);
        let st = state(&events);
        let issue = st.issue(uid(1)).unwrap();
        assert_eq!(issue.status(), "open");
        assert!(!st.disputed(issue, Field::Status));
        assert_eq!(issue.released_work_tip(), None, "order O={o}, R={r}");

        events.push(placed(
            ev(5, "a", "p", &[o, r], "comment", json!({"text": "new work"})),
            Some(at("feat/fresh", "fresh")),
        ));
        assert_eq!(
            state(&events).issue(uid(1)).unwrap().released_work_tip(),
            Some(fresh)
        );
    }

    let mut before = base_events();
    before.extend([
        placed(
            ev(2, "a", "p", &[1], "claim", offline()),
            Some(at("feat/old", "old")),
        ),
        placed(ev(3, "a", "p", &[2], "release", json!({})), None),
        placed(
            ev(
                4,
                "b",
                "bystander",
                &[3],
                "comment",
                json!({"text": "seen"}),
            ),
            Some(at("main", "m1")),
        ),
    ]);
    let proj = project(journal(&before)).unwrap();
    assert!(proj.retains(uid(2)));
    let (encoded, _) = proj.encode(0);
    let texts = encoded.texts.clone();
    let reopen_ev = placed(
        ev(5, "b", "other", &[4], "reopen", json!({})),
        Some(at("main", "m2")),
    );
    let extended = extend_with(
        Projection::decode(encoded).unwrap(),
        &texts,
        &[("b", reopen_ev)],
    );
    assert_eq!(
        extended.state().issue(uid(1)).unwrap().released_work_tip(),
        None
    );

    let mut after = base_events();
    after.extend([
        placed(
            ev(2, "a", "p", &[1], "claim", offline()),
            Some(at("feat/old", "old")),
        ),
        placed(
            ev(3, "b", "other", &[2], "reopen", json!({})),
            Some(at("main", "m1")),
        ),
        placed(
            ev(
                4,
                "a",
                "p",
                &[3],
                "comment",
                json!({"text": "after reopen"}),
            ),
            Some(at("feat/fresh", "fresh")),
        ),
        placed(ev(5, "a", "p", &[4], "release", json!({})), None),
    ]);
    assert_eq!(
        state(&after).issue(uid(1)).unwrap().released_work_tip(),
        Some(fresh)
    );
}

#[test]
fn holder_comment_commutes_with_concurrent_reopen_and_retains_provenance_on_compaction() {
    let old = WorkTip {
        branch: Some("feat/old"),
        commit: "old",
    };
    for (m, o) in [(3u64, 4u64), (4, 3)] {
        let mut events = base_events();
        events.extend([
            placed(
                ev(2, "a", "p", &[1], "claim", offline()),
                Some(at("feat/wip", "wip")),
            ),
            placed(
                ev(m, "a", "p", &[2], "comment", json!({"text": "progress"})),
                Some(at("feat/old", "old")),
            ),
            placed(
                ev(o, "b", "other", &[2], "reopen", json!({})),
                Some(at("main", "m1")),
            ),
            placed(ev(5, "a", "p", &[m, o], "release", json!({})), None),
        ]);
        assert_eq!(
            state(&events).issue(uid(1)).unwrap().released_work_tip(),
            Some(old),
            "order M={m}, O={o}"
        );
    }

    let mut before = base_events();
    before.extend([
        placed(
            ev(2, "a", "p", &[1], "claim", offline()),
            Some(at("feat/wip", "wip")),
        ),
        placed(
            ev(3, "a", "p", &[2], "comment", json!({"text": "progress"})),
            Some(at("feat/old", "old")),
        ),
        placed(
            ev(
                4,
                "b",
                "bystander",
                &[3],
                "comment",
                json!({"text": "seen"}),
            ),
            Some(at("main", "m1")),
        ),
    ]);
    let proj = project(journal(&before)).unwrap();
    assert!(proj.retains(uid(3)));
    let (encoded, _) = proj.encode(0);
    let texts = encoded.texts.clone();
    let reopen_ev = placed(
        ev(5, "b", "other", &[4], "reopen", json!({})),
        Some(at("main", "m2")),
    );
    let release_ev = placed(ev(6, "a", "p", &[5], "release", json!({})), None);
    let extended = extend_with(
        Projection::decode(encoded).unwrap(),
        &texts,
        &[("b", reopen_ev), ("a", release_ev)],
    );
    assert_eq!(
        extended.state().issue(uid(1)).unwrap().released_work_tip(),
        None
    );
}

#[test]
fn same_branch_updates_and_confirmed_release_commute_with_concurrent_reopen() {
    for (s, o) in [(3u64, 4u64), (4, 3)] {
        let mut events = base_events();
        events.extend([
            placed(
                ev(2, "a", "p", &[1], "claim", offline()),
                Some(at("feat/old", "c1")),
            ),
            placed(
                ev(s, "a", "p", &[2], "set", json!({"fields": {"title": "t2"}})),
                Some(at("feat/old", "c2")),
            ),
            placed(
                ev(o, "b", "other", &[2], "reopen", json!({})),
                Some(at("main", "m1")),
            ),
            placed(ev(5, "a", "p", &[s, o], "release", json!({})), None),
        ]);
        assert_eq!(
            state(&events).issue(uid(1)).unwrap().released_work_tip(),
            None
        );
    }

    for release_place in [None, Some(at("feat/old", "old2"))] {
        for (o, ra) in [(3u64, 4u64), (4, 3)] {
            let mut events = base_events();
            events.extend([
                placed(
                    ev(2, "a", "a", &[1], "claim", online()),
                    Some(at("feat/old", "old")),
                ),
                placed(
                    ev(o, "b", "other", &[2], "reopen", json!({})),
                    Some(at("main", "m1")),
                ),
                placed(
                    ev(ra, "a", "a", &[2], "release", json!({"claim": (id(2))})),
                    release_place.clone(),
                ),
            ]);
            assert_eq!(
                state(&events).issue(uid(1)).unwrap().released_work_tip(),
                None
            );
        }
    }
}

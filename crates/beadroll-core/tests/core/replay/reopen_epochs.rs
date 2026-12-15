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
fn reopen_preserves_confirmed_epoch_against_concurrent_offline_release_after_close() {
    for release_place in [None, Some(at("feat/old", "old"))] {
        for (a, x, o, p, r, r_deps) in [
            (2u64, 4u64, 6u64, 3u64, 5u64, &[3u64][..]),
            (2, 4, 5, 3, 6, &[3][..]),
            (4, 5, 6, 2, 3, &[2][..]),
            (2, 3, 4, 5, 6, &[5][..]),
            (2, 4, 5, 3, 6, &[3, 5][..]),
        ] {
            let mut events = base_events();
            events.extend([
                placed(
                    ev(a, "a", "a", &[1], "claim", online()),
                    Some(at("feat/wip", "wip")),
                ),
                placed(
                    ev(
                        x,
                        "a",
                        "a",
                        &[a],
                        "close",
                        json!({"claim": (id(a)), "reason": "done"}),
                    ),
                    Some(at("main", "m1")),
                ),
                placed(
                    ev(o, "a", "a", &[x], "reopen", json!({})),
                    Some(at("main", "m2")),
                ),
                placed(
                    ev(p, "b", "p", &[1], "claim", offline()),
                    Some(at("feat/old", "old")),
                ),
                placed(
                    ev(r, "b", "p", r_deps, "release", json!({})),
                    release_place.clone(),
                ),
            ]);
            let st = state(&events);
            let issue = st.issue(uid(1)).unwrap();
            assert_eq!(issue.status(), "open");
            assert!(!st.disputed(issue, Field::Status));
            assert!(issue.claim().is_none());
            assert_eq!(issue.released_work_tip(), None);
        }
    }
}

#[test]
fn reopen_retains_confirmed_epoch_across_release_before_close_compaction_and_fresh_claim() {
    let mut before = base_events();
    before.extend([
        placed(
            ev(2, "a", "a", &[1], "claim", online()),
            Some(at("feat/wip", "wip")),
        ),
        placed(
            ev(3, "b", "p", &[1], "claim", offline()),
            Some(at("feat/old", "old")),
        ),
        placed(
            ev(4, "a", "a", &[2], "release", json!({"claim": (id(2))})),
            Some(at("feat/wip", "wip")),
        ),
        placed(
            ev(5, "a", "a", &[4], "close", json!({"reason": "done"})),
            Some(at("main", "m1")),
        ),
        placed(
            ev(6, "a", "a", &[5], "reopen", json!({})),
            Some(at("main", "m2")),
        ),
    ]);
    let synced_cleanup = placed(
        ev(7, "b", "p", &[3, 6], "release", json!({})),
        Some(at("feat/old", "old")),
    );

    let proj = project(journal(&before)).unwrap();
    assert!(proj.retains(uid(4)));
    let (encoded, _) = proj.encode(0);
    let texts = encoded.texts.clone();
    let after_cleanup = extend_with(
        Projection::decode(encoded).unwrap(),
        &texts,
        &[("b", synced_cleanup.clone())],
    );
    assert_eq!(
        after_cleanup
            .state()
            .issue(uid(1))
            .unwrap()
            .released_work_tip(),
        None
    );

    let fresh_claim = placed(
        ev(8, "b", "p2", &[7], "claim", offline()),
        Some(at("feat/fresh", "f1")),
    );
    let fresh_release = placed(
        ev(9, "b", "p2", &[8], "release", json!({})),
        Some(at("feat/fresh", "f2")),
    );
    let expected = Some(WorkTip {
        branch: Some("feat/fresh"),
        commit: "f2",
    });
    let after_fresh = extend_with(
        after_cleanup,
        &texts,
        &[("b", fresh_claim.clone()), ("b", fresh_release.clone())],
    );
    assert_eq!(
        after_fresh
            .state()
            .issue(uid(1))
            .unwrap()
            .released_work_tip(),
        expected
    );

    before.extend([synced_cleanup, fresh_claim, fresh_release]);
    assert_eq!(
        state(&before).issue(uid(1)).unwrap().released_work_tip(),
        expected
    );
}

#[test]
fn confirmed_close_and_reopen_endings_block_concurrent_offline_claims_that_observed_claim() {
    for release_place in [None, Some(at("feat/old", "old"))] {
        for (x, o, p, r, r_deps) in [
            (5u64, 6u64, 3u64, 4u64, &[3u64][..]),
            (4, 6, 3, 5, &[3][..]),
            (4, 5, 3, 6, &[3][..]),
            (3, 4, 5, 6, &[5][..]),
            (4, 5, 3, 6, &[3, 5][..]),
        ] {
            let mut events = base_events();
            events.extend([
                placed(
                    ev(2, "a", "a", &[1], "claim", online()),
                    Some(at("feat/wip", "wip")),
                ),
                placed(
                    ev(
                        x,
                        "a",
                        "a",
                        &[2],
                        "close",
                        json!({"claim": (id(2)), "reason": "done"}),
                    ),
                    Some(at("main", "m1")),
                ),
                placed(
                    ev(o, "a", "a", &[x], "reopen", json!({})),
                    Some(at("main", "m2")),
                ),
                placed(
                    ev(p, "b", "p", &[2], "claim", offline()),
                    Some(at("feat/old", "old")),
                ),
                placed(
                    ev(r, "b", "p", r_deps, "release", json!({})),
                    release_place.clone(),
                ),
            ]);
            assert_eq!(
                state(&events).issue(uid(1)).unwrap().released_work_tip(),
                None
            );
        }
    }

    for (o, p, r, r_deps) in [
        (5u64, 3u64, 4u64, &[3u64][..]),
        (4, 3, 5, &[3][..]),
        (3, 4, 5, &[4][..]),
        (4, 3, 5, &[3, 4][..]),
    ] {
        let mut events = base_events();
        events.extend([
            placed(
                ev(2, "a", "a", &[1], "claim", online()),
                Some(at("feat/wip", "wip")),
            ),
            placed(
                ev(o, "a", "a", &[2], "reopen", json!({})),
                Some(at("main", "m1")),
            ),
            placed(
                ev(p, "b", "p", &[2], "claim", offline()),
                Some(at("feat/old", "old")),
            ),
            placed(
                ev(r, "b", "p", r_deps, "release", json!({})),
                Some(at("feat/old", "old")),
            ),
        ]);
        assert_eq!(
            state(&events).issue(uid(1)).unwrap().released_work_tip(),
            None
        );
    }

    for (x, o, r) in [(3u64, 4u64, 5u64), (4, 5, 3)] {
        let mut events = base_events();
        events.extend([
            placed(
                ev(2, "b", "p", &[1], "claim", offline()),
                Some(at("feat/old", "old")),
            ),
            placed(
                ev(x, "a", "a", &[2], "close", json!({"reason": "done"})),
                Some(at("main", "m1")),
            ),
            placed(
                ev(o, "a", "a", &[x], "reopen", json!({})),
                Some(at("main", "m2")),
            ),
            placed(
                ev(r, "b", "p", &[2], "release", json!({})),
                Some(at("feat/old", "old2")),
            ),
        ]);
        assert_eq!(
            state(&events).issue(uid(1)).unwrap().released_work_tip(),
            None
        );
    }
}

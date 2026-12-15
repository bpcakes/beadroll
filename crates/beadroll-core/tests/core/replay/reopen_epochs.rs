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

fn assert_compacted_conflict(mut before: Vec<Json>, r2: Json, retained: &[u64]) {
    let old = Some(WorkTip {
        branch: Some("feat/old"),
        commit: "old",
    });
    let proj = project(journal(&before)).unwrap();
    for &event in retained {
        assert!(proj.retains(uid(event)));
    }
    assert_eq!(proj.state().issue(uid(1)).unwrap().released_work_tip(), old);
    let (encoded, _) = proj.encode(0);
    let texts = encoded.texts.clone();
    let warm = extend_with(
        Projection::decode(encoded).unwrap(),
        &texts,
        &[("r2", r2.clone())],
    );
    let warm_issue = warm.state().issue(uid(1)).unwrap();
    assert_eq!(warm_issue.status(), "open");
    assert!(!warm.state().disputed(warm_issue, Field::Status));
    assert!(warm_issue.claim().is_none());
    assert_eq!(warm_issue.released_work_tip(), None);

    before.push(r2);
    let cold = state(&before);
    let cold_issue = cold.issue(uid(1)).unwrap();
    assert_eq!(cold_issue.status(), "open");
    assert!(!cold.disputed(cold_issue, Field::Status));
    assert!(cold_issue.claim().is_none());
    assert_eq!(cold_issue.released_work_tip(), None);
}

#[test]
fn concurrent_reopens_preserve_both_endings_and_conflict_on_independent_releases() {
    for (o1, o2) in [(3u64, 4u64), (4, 3)] {
        let mut before = base_events();
        before.extend([
            placed(
                ev(2, "r1", "a", &[1], "claim", online()),
                Some(at("feat/a", "a1")),
            ),
            placed(ev(o1, "r1", "a", &[2], "reopen", json!({})), None),
            placed(ev(o2, "r2", "b", &[2], "reopen", json!({})), None),
            placed(
                ev(5, "r1", "p1", &[o1], "claim", offline()),
                Some(at("feat/old", "old")),
            ),
            placed(
                ev(6, "r2", "p2", &[o2], "claim", offline()),
                Some(at("feat/wip", "wip")),
            ),
            placed(ev(7, "r1", "p1", &[5], "release", json!({})), None),
        ]);
        let r2 = placed(ev(8, "r2", "p2", &[6, 7], "release", json!({})), None);
        assert_compacted_conflict(before, r2, &[2, o1, o2]);

        let mut stale_events = base_events();
        stale_events.extend([
            placed(
                ev(2, "r1", "a", &[1], "claim", online()),
                Some(at("feat/a", "a1")),
            ),
            placed(ev(o1, "r1", "a", &[2], "reopen", json!({})), None),
            placed(ev(o2, "r2", "b", &[2], "reopen", json!({})), None),
            placed(
                ev(5, "r3", "p0", &[2], "claim", offline()),
                Some(at("feat/stale", "stale")),
            ),
            placed(ev(6, "r3", "p0", &[5, o1, o2], "release", json!({})), None),
        ]);
        assert_eq!(
            state(&stale_events)
                .issue(uid(1))
                .unwrap()
                .released_work_tip(),
            None
        );
    }
}

#[test]
fn concurrent_release_and_reopen_preserve_both_endings_across_orders() {
    for (ra, o) in [(3u64, 4u64), (4, 3)] {
        let mut before = base_events();
        before.extend([
            placed(
                ev(2, "r1", "a", &[1], "claim", online()),
                Some(at("feat/a", "a1")),
            ),
            placed(
                ev(ra, "r1", "a", &[2], "release", json!({"claim": (id(2))})),
                Some(at("feat/a", "a2")),
            ),
            placed(ev(o, "r2", "b", &[2], "reopen", json!({})), None),
            placed(
                ev(5, "r1", "p1", &[ra], "claim", offline()),
                Some(at("feat/old", "old")),
            ),
            placed(
                ev(6, "r2", "p2", &[o], "claim", offline()),
                Some(at("feat/wip", "wip")),
            ),
            placed(ev(7, "r1", "p1", &[5], "release", json!({})), None),
        ]);
        let r2 = placed(ev(8, "r2", "p2", &[6, 7], "release", json!({})), None);
        assert_compacted_conflict(before, r2, &[2, ra, o]);
    }

    for (x, o1, o2) in [(3u64, 5u64, 4u64), (4, 5, 3)] {
        let mut before = base_events();
        before.extend([
            placed(
                ev(2, "r1", "a", &[1], "claim", online()),
                Some(at("feat/a", "a1")),
            ),
            placed(
                ev(
                    x,
                    "r1",
                    "a",
                    &[2],
                    "close",
                    json!({"claim": (id(2)), "reason": "done"}),
                ),
                Some(at("main", "m1")),
            ),
            placed(ev(o1, "r1", "a", &[x], "reopen", json!({})), None),
            placed(ev(o2, "r2", "b", &[2], "reopen", json!({})), None),
            placed(
                ev(6, "r1", "p1", &[o1], "claim", offline()),
                Some(at("feat/old", "old")),
            ),
            placed(
                ev(7, "r2", "p2", &[o2], "claim", offline()),
                Some(at("feat/wip", "wip")),
            ),
            placed(ev(8, "r1", "p1", &[6], "release", json!({})), None),
        ]);
        let r2 = placed(ev(9, "r2", "p2", &[7, 8], "release", json!({})), None);
        assert_compacted_conflict(before, r2, &[2, x, o2]);
    }

    for (o1, b, ob, o2, p2, r2) in [
        (3u64, 4u64, 5u64, 6u64, 7u64, 8u64),
        (6, 7, 8, 3, 4, 5),
        (3, 5, 7, 4, 6, 8),
    ] {
        let mut events = base_events();
        events.extend([
            placed(
                ev(2, "r1", "a", &[1], "claim", online()),
                Some(at("feat/a", "a1")),
            ),
            placed(ev(o1, "r1", "a", &[2], "reopen", json!({})), None),
            placed(
                ev(b, "r1", "b", &[o1], "claim", online()),
                Some(at("feat/b", "b1")),
            ),
            placed(ev(ob, "r1", "b", &[b], "reopen", json!({})), None),
            placed(ev(o2, "r2", "c", &[2], "reopen", json!({})), None),
            placed(
                ev(p2, "r2", "p2", &[o2], "claim", offline()),
                Some(at("feat/old", "old")),
            ),
            placed(ev(r2, "r2", "p2", &[p2], "release", json!({})), None),
        ]);
        assert_eq!(
            state(&events).issue(uid(1)).unwrap().released_work_tip(),
            None
        );
    }
}

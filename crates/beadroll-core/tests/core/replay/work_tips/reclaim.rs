use beadroll_core::journal::JournalOrder;
use beadroll_core::projection::{Projection, project};
use beadroll_core::state::WorkTip;
use beadroll_test_support::events::{id, journal, uid};
use beadroll_test_support::{Json, json};

use crate::replay::builders::tips::{
    at, base_events, claim_offline, claim_online, event, extend_with, placed, takeover,
};

fn operator() -> Json {
    json!({"agent": "test", "name": "operator"})
}

fn unplaced_reclaim(events: &[Json], take: u64, release: u64) -> beadroll_core::state::State {
    let mut input = journal(events);
    for action in [
        event(take, "b", "op", &[2], "claim", takeover(&id(2), 2)),
        event(
            release,
            "b",
            "op",
            &[take],
            "release",
            json!({"claim": (id(take)), "reason": "continuing"}),
        ),
    ] {
        input.add(
            action.actor(operator()).json(),
            "b",
            "reclaim",
            JournalOrder::Attempt,
        );
    }
    beadroll_core::replay::replay(input).unwrap()
}

#[test]
fn operator_activity_during_an_unplaced_reclaim_never_becomes_the_holders_work() {
    for prior in [None, Some(at("feat/old", "worked"))] {
        let mut events = base_events();
        events.push(placed(
            event(2, "a", "holder", &[1], "claim", claim_online(1)),
            prior.clone(),
        ));
        events.push(placed(
            event(4, "c", "op", &[2], "comment", json!({"text": "note"})).actor(operator()),
            Some(at("main", "operator")),
        ));
        events.push(placed(
            event(
                5,
                "c",
                "op",
                &[4],
                "set",
                json!({"fields": {"title": "updated"}}),
            )
            .actor(operator()),
            Some(at("feat/old", "operator")),
        ));
        let st = unplaced_reclaim(&events, 3, 6);
        let issue = st.issue(uid(1)).unwrap();
        assert!(st.integrity().is_empty());
        assert_eq!(issue.hydrated().unwrap().comments().len(), 1);
        assert_eq!(issue.title(), "updated");
        assert_eq!(issue.status(), "open");
        assert_eq!(
            issue.released_work_tip(),
            prior.as_ref().and_then(WorkTip::of)
        );
    }
}

#[test]
fn concurrent_offline_work_by_the_operator_survives_the_reclaim_pair() {
    for (offline, take, release) in [(3, 4, 5), (4, 3, 5), (5, 3, 4)] {
        let mut events = base_events();
        events.push(event(2, "a", "holder", &[1], "claim", claim_online(1)).json());
        events.push(placed(
            event(offline, "c", "op", &[1], "claim", claim_offline(1)).actor(operator()),
            Some(at("feat/offline", "provisional")),
        ));
        let st = unplaced_reclaim(&events, take, release);
        let issue = st.issue(uid(1)).unwrap();
        assert!(st.integrity().is_empty());
        assert!(issue.claim().is_none());
        assert_eq!(issue.provisional_claims().len(), 1);
        assert_eq!(issue.provisional_claims()[0].id, uid(offline));
        assert_eq!(
            issue.provisional_work_tip(uid(offline)).unwrap().commit,
            "provisional"
        );
        assert!(issue.released_work_tip().is_none());
    }
}

#[test]
fn reclaim_supersedes_an_offline_ending_on_either_side_of_the_pair() {
    for ending in ["close", "release"] {
        for (old, take, release) in [(3, 4, 5), (4, 3, 5), (5, 3, 4)] {
            let mut events = base_events();
            let place = at("feat/old", "worked");
            events.push(placed(
                event(2, "a", "holder", &[1], "claim", claim_online(1)),
                Some(place.clone()),
            ));
            events.push(event(old, "a", "holder", &[2], ending, json!({"claim": (id(2))})).json());
            let mut input = journal(&events);
            input.add(
                event(take, "b", "operator", &[2], "claim", takeover(&id(2), 2)).json(),
                "b",
                "reclaim",
                JournalOrder::Attempt,
            );
            input.add(
                placed(
                    event(
                        release,
                        "b",
                        "operator",
                        &[take],
                        "release",
                        json!({"claim": (id(take)), "reason": "continuing"}),
                    ),
                    Some(place),
                ),
                "b",
                "reclaim",
                JournalOrder::Attempt,
            );
            let st = beadroll_core::replay::replay(input).unwrap();
            let issue = st.issue(uid(1)).unwrap();
            assert!(issue.hydrated().unwrap().is_stale(uid(old)));
            assert_eq!(issue.status(), "open");
            assert!(issue.claim().is_none());
            assert_eq!(
                issue.released_work_tip(),
                Some(WorkTip {
                    branch: Some("feat/old"),
                    commit: "worked"
                })
            );
        }
    }
}

#[test]
fn only_an_atomic_reclaim_preserves_the_original_work_owner_through_replay_and_cache() {
    for (release_file, expected) in [("take", "holder"), ("separate", "operator")] {
        let mut events = base_events();
        let place = at("feat/old", "worked");
        events.push(placed(
            event(2, "a", "holder", &[1], "claim", claim_online(1)),
            Some(place.clone()),
        ));
        let mut input = journal(&events);
        input.add(
            event(3, "a", "operator", &[2], "claim", takeover(&id(2), 2)).json(),
            "a",
            "take",
            JournalOrder::Attempt,
        );
        input.add(
            placed(
                event(
                    4,
                    "a",
                    "operator",
                    &[3],
                    "release",
                    json!({"claim": (id(3)), "reason": "continuing"}),
                ),
                Some(place),
            ),
            "a",
            release_file,
            JournalOrder::Attempt,
        );

        let (encoded, _) = project(input.clone()).unwrap().encode(0);
        let texts = encoded.texts.clone();
        let projection = Projection::decode(encoded).unwrap();
        let comment = |n, thread| {
            placed(
                event(n, "a", thread, &[n - 1], "comment", json!({"text": "note"})),
                Some(at(thread, thread)),
            )
        };
        let comments = [("a", comment(5, "operator")), ("a", comment(6, "holder"))];
        let extended = extend_with(projection, &texts, &comments);
        for (replica, event) in comments {
            input.add(event, replica, "extra", JournalOrder::Sequenced);
        }
        let replayed = beadroll_core::replay::replay(input).unwrap();
        for st in [extended.state(), &replayed] {
            let tip = st.issue(uid(1)).unwrap().released_work_tip().unwrap();
            assert_eq!(tip.commit, expected, "{release_file}");
        }
    }
}

#[test]
fn reclaim_release_place_keeps_an_unseen_holders_comment_tip_and_accepts_a_seen_update() {
    let first = at("feat/old", "first");
    let later = at("feat/old", "later");
    let landed = at("feat/old", "landed");

    let mut events = base_events();
    events.push(placed(
        event(2, "a", "holder", &[1], "claim", claim_online(1)),
        Some(first.clone()),
    ));
    events.push(placed(
        event(
            3,
            "a",
            "holder",
            &[2],
            "comment",
            json!({"text": "progress"}),
        ),
        Some(later.clone()),
    ));
    let mut concurrent = journal(&events);
    concurrent.add(
        event(4, "b", "operator", &[2], "claim", takeover(&id(2), 2)).json(),
        "b",
        "reclaim",
        JournalOrder::Attempt,
    );
    concurrent.add(
        placed(
            event(
                5,
                "b",
                "operator",
                &[4],
                "release",
                json!({"claim": (id(4)), "reason": "continuing"}),
            ),
            Some(first.clone()),
        ),
        "b",
        "reclaim",
        JournalOrder::Attempt,
    );
    let st = beadroll_core::replay::replay(concurrent).unwrap();
    assert_eq!(
        st.issue(uid(1)).unwrap().released_work_tip(),
        WorkTip::of(&later)
    );

    let mut seen_events = base_events();
    seen_events.push(placed(
        event(2, "a", "holder", &[1], "claim", claim_online(1)),
        Some(first),
    ));
    let mut seen = journal(&seen_events);
    seen.add(
        event(4, "b", "operator", &[2], "claim", takeover(&id(2), 2)).json(),
        "b",
        "reclaim",
        JournalOrder::Attempt,
    );
    seen.add(
        placed(
            event(
                5,
                "b",
                "operator",
                &[4],
                "release",
                json!({"claim": (id(4)), "reason": "continuing"}),
            ),
            Some(landed.clone()),
        ),
        "b",
        "reclaim",
        JournalOrder::Attempt,
    );
    let st = beadroll_core::replay::replay(seen).unwrap();
    assert_eq!(
        st.issue(uid(1)).unwrap().released_work_tip(),
        WorkTip::of(&landed)
    );
}

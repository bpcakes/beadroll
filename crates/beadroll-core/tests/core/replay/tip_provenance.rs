use beadroll_core::event::Field;
use beadroll_core::projection::{Projection, project};
use beadroll_core::state::WorkTip;
use beadroll_test_support::events::{id, journal, state, uid};
use beadroll_test_support::json;

use super::builders::tips::{at, base_events, event as ev, extend_with, offline, online, placed};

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

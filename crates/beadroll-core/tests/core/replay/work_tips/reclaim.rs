use super::{
    JournalOrder, Projection, WorkTip, at, base_events, claim_online, event, extend_with, id,
    journal, json, placed, project, takeover, uid,
};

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

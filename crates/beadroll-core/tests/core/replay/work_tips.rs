use beadroll_core::journal::JournalOrder;
use beadroll_core::projection::{Extended, Projection, Record, decode_state, project};
use beadroll_core::state::{ClaimLocation, WorkTip};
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

fn claim_online(generation: i64) -> Json {
    json!({"mode": "online", "generation": generation})
}

fn claim_offline(generation: i64) -> Json {
    json!({"mode": "offline", "generation": generation})
}

fn takeover(claim_id: &str, generation: i64) -> Json {
    json!({
        "mode": "online",
        "generation": generation,
        "takeover": claim_id,
        "reason": "continuing",
    })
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

fn event(n: u64, replica: &str, thread: &str, deps: &[u64], op: &str, data: Json) -> Event {
    let dep_ids: Vec<String> = deps.iter().map(|d| id(*d)).collect();
    let dep_refs: Vec<&str> = dep_ids.iter().map(String::as_str).collect();
    Event::new(&id(n), op)
        .replica(replica)
        .deps(&dep_refs)
        .actor(json!({"agent": "test", "thread": thread}))
        .issue(&id(1))
        .data(data)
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
fn new_confirmed_generation_without_location_clears_superseded_tip() {
    let mut takeover_events = base_events();
    takeover_events.push(placed(
        event(2, "a", "a", &[1], "claim", claim_online(1)),
        Some(at("feat/old", "old")),
    ));
    takeover_events.push(placed(
        event(3, "a", "b", &[2], "claim", takeover(&id(2), 2)),
        None,
    ));
    let taken = state(&takeover_events);
    let issue = taken.issue(uid(1)).unwrap();
    assert_eq!(issue.confirmed_work_tip(), None);
    assert_eq!(issue.confirmed_location(), Some(ClaimLocation::Unplaced));

    takeover_events.push(placed(
        event(4, "a", "b", &[3], "release", json!({"claim": (id(3))})),
        None,
    ));
    let released = state(&takeover_events);
    assert_eq!(released.issue(uid(1)).unwrap().released_work_tip(), None);

    // Re-claim after release without location through both replay and projection extension.
    let mut base = base_events();
    base.push(placed(
        event(2, "a", "a", &[1], "claim", claim_online(1)),
        Some(at("feat/old", "old")),
    ));
    base.push(placed(
        event(3, "a", "a", &[2], "release", json!({"claim": (id(2))})),
        Some(at("feat/old", "old")),
    ));
    let reclaim = placed(event(4, "a", "b", &[3], "claim", claim_online(2)), None);
    let unplaced_comment = placed(
        event(5, "a", "b", &[4], "comment", json!({"text": "note"})),
        None,
    );
    let placed_comment = placed(
        event(6, "a", "b", &[5], "comment", json!({"text": "wip"})),
        Some(at("feat/b", "b1")),
    );
    let later_unplaced = placed(
        event(7, "a", "b", &[6], "comment", json!({"text": "still"})),
        None,
    );

    let proj = project(journal(&base)).unwrap();
    let proj = extend_with(
        proj,
        &[],
        &[("a", reclaim.clone()), ("a", unplaced_comment.clone())],
    );
    assert_eq!(
        proj.state().issue(uid(1)).unwrap().confirmed_work_tip(),
        None
    );
    assert_eq!(
        proj.state().issue(uid(1)).unwrap().released_work_tip(),
        None
    );

    let proj = extend_with(
        proj,
        &[],
        &[("a", placed_comment.clone()), ("a", later_unplaced.clone())],
    );
    let expected = Some(WorkTip {
        branch: Some("feat/b"),
        commit: "b1",
    });
    assert_eq!(
        proj.state().issue(uid(1)).unwrap().confirmed_work_tip(),
        expected
    );

    let mut full = base;
    full.extend([reclaim, unplaced_comment, placed_comment, later_unplaced]);
    assert_eq!(
        state(&full).issue(uid(1)).unwrap().confirmed_work_tip(),
        expected
    );
}

#[test]
fn provisional_peer_cannot_clobber_confirmed_owner_in_either_order() {
    let wip = WorkTip {
        branch: Some("feat/wip"),
        commit: "wip",
    };

    // Order 1: A claims online first, then P claims offline concurrently, comments, and releases.
    let mut order_a_first = base_events();
    order_a_first.push(placed(
        event(2, "a", "a", &[1], "claim", claim_online(1)),
        Some(at("feat/wip", "wip")),
    ));
    order_a_first.push(placed(
        event(3, "b", "p", &[1], "claim", claim_offline(1)),
        Some(at("feat/old", "old")),
    ));
    order_a_first.push(placed(
        event(
            4,
            "b",
            "p",
            &[3],
            "comment",
            json!({"text": "offline note"}),
        ),
        Some(at("feat/old", "old2")),
    ));
    order_a_first.push(placed(
        event(5, "b", "p", &[4], "release", json!({})),
        Some(at("feat/old", "old3")),
    ));
    order_a_first.push(placed(
        event(
            6,
            "b",
            "p",
            &[5],
            "comment",
            json!({"text": "after release"}),
        ),
        Some(at("feat/old", "old4")),
    ));
    let st1 = state(&order_a_first);
    let issue1 = st1.issue(uid(1)).unwrap();
    assert_eq!(issue1.confirmed_work_tip(), Some(wip));
    assert_eq!(issue1.released_work_tip(), None);

    // Order 2: P claims offline first, then A claims online, then P comments and releases.
    let mut order_p_first = base_events();
    order_p_first.push(placed(
        event(2, "b", "p", &[1], "claim", claim_offline(1)),
        Some(at("feat/old", "old")),
    ));
    order_p_first.push(placed(
        event(3, "a", "a", &[1], "claim", claim_online(1)),
        Some(at("feat/wip", "wip")),
    ));
    order_p_first.push(placed(
        event(
            4,
            "b",
            "p",
            &[2],
            "comment",
            json!({"text": "offline note"}),
        ),
        Some(at("feat/old", "old2")),
    ));
    order_p_first.push(placed(
        event(5, "b", "p", &[4], "release", json!({})),
        Some(at("feat/old", "old3")),
    ));
    let st2 = state(&order_p_first);
    let issue2 = st2.issue(uid(1)).unwrap();
    assert_eq!(issue2.confirmed_work_tip(), Some(wip));
    assert_eq!(issue2.released_work_tip(), None);

    // Standalone offline claim still records released work tip.
    let mut standalone = base_events();
    standalone.push(placed(
        event(2, "b", "p", &[1], "claim", claim_offline(1)),
        Some(at("feat/off", "off1")),
    ));
    standalone.push(placed(
        event(3, "b", "p", &[2], "release", json!({})),
        Some(at("feat/off", "off2")),
    ));
    let st3 = state(&standalone);
    assert_eq!(
        st3.issue(uid(1)).unwrap().released_work_tip(),
        Some(WorkTip {
            branch: Some("feat/off"),
            commit: "off2",
        })
    );
}

#[test]
fn reopen_clears_prior_evidence_while_preserving_surviving_claim_identities() {
    // Offline claimant reopens, then comments on a newly merged branch and releases.
    let mut offline = base_events();
    offline.push(placed(
        event(2, "a", "p", &[1], "claim", claim_offline(1)),
        Some(at("feat/before", "old")),
    ));
    offline.push(placed(
        event(3, "a", "p", &[2], "reopen", json!({})),
        Some(at("main", "m1")),
    ));
    let proj_after_reopen = project(journal(&offline)).unwrap();
    let (encoded, _) = proj_after_reopen.encode(0);
    let decoded = decode_state(&encoded.state).unwrap();
    let claim_id = decoded.issue(uid(1)).unwrap().provisional_claims()[0].id;
    assert_eq!(
        decoded
            .issue(uid(1))
            .unwrap()
            .provisional_work_tip(claim_id),
        None
    );
    assert_eq!(decoded.issue(uid(1)).unwrap().released_work_tip(), None);

    let after_comment = placed(
        event(4, "a", "p", &[3], "comment", json!({"text": "done"})),
        Some(at("feat/after", "fresh")),
    );
    let after_release = placed(
        event(5, "a", "p", &[4], "release", json!({})),
        Some(at("feat/after", "fresh")),
    );
    let expected = Some(WorkTip {
        branch: Some("feat/after"),
        commit: "fresh",
    });

    // Verify through decoded cache + incremental extension as well as full replay.
    let texts = encoded.texts.clone();
    let reloaded = Projection::decode(encoded).unwrap();
    let extended = extend_with(
        reloaded,
        &texts,
        &[("a", after_comment.clone()), ("a", after_release.clone())],
    );
    assert_eq!(
        extended.state().issue(uid(1)).unwrap().released_work_tip(),
        expected
    );

    offline.extend([after_comment, after_release]);
    assert_eq!(
        state(&offline).issue(uid(1)).unwrap().released_work_tip(),
        expected
    );

    // Concurrent confirmed claim surviving a close/reopen on another replica.
    let mut concurrent = base_events();
    concurrent.push(placed(
        event(2, "a", "a", &[1], "claim", claim_online(1)),
        Some(at("feat/a", "a1")),
    ));
    concurrent.push(placed(
        event(3, "b", "b", &[1], "close", json!({"reason": "closed"})),
        Some(at("main", "m1")),
    ));
    concurrent.push(placed(
        event(4, "b", "b", &[3], "reopen", json!({})),
        Some(at("main", "m2")),
    ));
    concurrent.push(placed(
        event(5, "a", "a", &[2, 4], "comment", json!({"text": "wip"})),
        Some(at("feat/a", "a2")),
    ));
    concurrent.push(placed(
        event(6, "a", "a", &[5], "release", json!({"claim": (id(2))})),
        Some(at("feat/a", "a2")),
    ));
    assert_eq!(
        state(&concurrent)
            .issue(uid(1))
            .unwrap()
            .released_work_tip(),
        Some(WorkTip {
            branch: Some("feat/a"),
            commit: "a2",
        })
    );
}

#[test]
fn provisional_work_in_place_removal_and_close_preserve_sorted_tips() {
    let mut events = base_events();
    let mut next_id = 2u64;
    let mut claim_ids = Vec::new();
    for idx in 0..40u64 {
        let thread = format!("t{idx}");
        let replica = format!("r{idx:02}");
        events.push(placed(
            event(next_id, &replica, &thread, &[1], "claim", claim_offline(1)),
            Some(at(&format!("feat/off-{idx}"), &format!("c{idx}"))),
        ));
        claim_ids.push(next_id);
        next_id += 1;
    }

    // Replace 5 owners' offline claims (3 placed, 2 unplaced).
    let mut replaced_new_ids = Vec::new();
    for (idx, &old_id) in claim_ids.iter().enumerate().take(5) {
        let thread = format!("t{idx}");
        let replica = format!("r{idx:02}");
        let place = (idx < 3).then(|| at(&format!("feat/new-{idx}"), &format!("n{idx}")));
        events.push(placed(
            event(
                next_id,
                &replica,
                &thread,
                &[old_id],
                "claim",
                claim_offline(1),
            ),
            place,
        ));
        replaced_new_ids.push((old_id, next_id));
        next_id += 1;
    }

    // Promote owner t5 to a confirmed claim; only t5's provisional claim is removed.
    let promoted_old = claim_ids[5];
    let promoted_id = next_id;
    events.push(placed(
        event(
            promoted_id,
            "r05",
            "t5",
            &[promoted_old],
            "claim",
            claim_online(1),
        ),
        Some(at("feat/confirmed", "cf1")),
    ));
    next_id += 1;

    // Close seeing the first 25 provisional claims (plus replacements and confirmed claim),
    // leaving claims 25..40 unseen and surviving.
    let mut close_deps: Vec<u64> = claim_ids[6..25].to_vec();
    close_deps.extend(replaced_new_ids.iter().map(|(_, new_id)| *new_id));
    close_deps.push(promoted_id);
    events.push(placed(
        event(
            next_id,
            "r05",
            "t5",
            &close_deps,
            "close",
            json!({"claim": (id(promoted_id)), "reason": "done"}),
        ),
        Some(at("main", "m2")),
    ));

    let proj = project(journal(&events)).unwrap();
    let (encoded, _) = proj.encode(0);
    let decoded = decode_state(&encoded.state).unwrap();
    let issue = decoded.issue(uid(1)).unwrap();

    for (old_id, new_id) in replaced_new_ids {
        assert_eq!(issue.provisional_work_tip(uid(old_id)), None);
        assert_eq!(issue.provisional_work_tip(uid(new_id)), None);
    }
    assert_eq!(issue.provisional_work_tip(uid(promoted_old)), None);
    for (offset, &cid) in claim_ids[25..40].iter().enumerate() {
        let idx = 25 + offset;
        assert_eq!(
            issue.provisional_work_tip(uid(cid)),
            Some(WorkTip {
                branch: Some(&format!("feat/off-{idx}")),
                commit: &format!("c{idx}"),
            })
        );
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
                        json!({"claim": (id(take))}),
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

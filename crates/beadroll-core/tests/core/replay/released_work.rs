use beadroll_core::event::Field;
use beadroll_core::journal::JournalOrder;
use beadroll_core::projection::{Extended, Projection, Record, decode_state, project};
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
fn concurrent_offline_release_cannot_replace_confirmed_release_across_orders_and_compaction() {
    let wip = WorkTip {
        branch: Some("feat/wip"),
        commit: "wip",
    };

    // All six interleavings of concurrent confirmed {cA -> rA} and offline {p -> rP}.
    for (ca, ra, p, rp) in [
        (2u64, 4u64, 3u64, 5u64),
        (2, 5, 3, 4),
        (3, 4, 2, 5),
        (3, 5, 2, 4),
        (4, 5, 2, 3),
        (2, 3, 4, 5),
    ] {
        let mut events = base_events();
        events.push(placed(
            event(ca, "a", "a", &[1], "claim", claim_online(1)),
            Some(at("feat/wip", "wip")),
        ));
        events.push(placed(
            event(ra, "a", "a", &[ca], "release", json!({"claim": (id(ca))})),
            Some(at("feat/wip", "wip")),
        ));
        events.push(placed(
            event(p, "b", "p", &[1], "claim", claim_offline(1)),
            Some(at("feat/old", "old")),
        ));
        events.push(placed(
            event(rp, "b", "p", &[p], "release", json!({})),
            Some(at("feat/old", "old")),
        ));
        let st = state(&events);
        let issue = st.issue(uid(1)).unwrap();
        let readiness = st.readiness();
        let status_disputed = (ca, ra, p, rp) == (3, 5, 2, 4);
        assert_eq!(issue.status(), "open", "order ({ca},{ra},{p},{rp})");
        assert_eq!(st.disputed(issue, Field::Status), status_disputed);
        assert_eq!(st.is_ready(&readiness, issue), !status_disputed);
        assert!(issue.claim().is_none());
        assert!(issue.provisional_claims().is_empty());
        assert_eq!(
            issue.released_work_tip(),
            Some(wip),
            "order ({ca},{ra},{p},{rp})"
        );
    }

    // Sync-then-cleanup release (rP depends on both p and rA, but p never saw rA),
    // exercised both through cold replay and compacted cache + incremental extension.
    let mut before = base_events();
    before.push(placed(
        event(2, "a", "a", &[1], "claim", claim_online(1)),
        Some(at("feat/wip", "wip")),
    ));
    before.push(placed(
        event(3, "b", "p", &[1], "claim", claim_offline(1)),
        Some(at("feat/old", "old")),
    ));
    before.push(placed(
        event(4, "a", "a", &[2], "release", json!({"claim": (id(2))})),
        Some(at("feat/wip", "wip")),
    ));
    // Advance replica "a" past rA so rA is neither a frontier head nor replica tail on compaction.
    before.push(placed(
        event(5, "a", "bystander", &[4], "comment", json!({"text": "ack"})),
        Some(at("main", "m1")),
    ));
    let cleanup_release = placed(
        event(6, "b", "p", &[3, 5], "release", json!({})),
        Some(at("feat/old", "old")),
    );

    let proj = project(journal(&before)).unwrap();
    assert!(
        proj.retains(uid(4)),
        "compacted projection must retain confirmed release epoch"
    );
    let (encoded, _) = proj.encode(0);
    let texts = encoded.texts.clone();
    let reloaded = Projection::decode(encoded).unwrap();
    let extended = extend_with(reloaded, &texts, &[("b", cleanup_release.clone())]);
    assert_eq!(
        extended.state().issue(uid(1)).unwrap().released_work_tip(),
        Some(wip)
    );

    before.push(cleanup_release);
    assert_eq!(
        state(&before).issue(uid(1)).unwrap().released_work_tip(),
        Some(wip)
    );
}

#[test]
fn unplaced_confirmed_release_rejects_concurrent_offline_release_and_keeps_owner() {
    let wip = WorkTip {
        branch: Some("feat/wip"),
        commit: "wip",
    };
    for (ra, rp, rp_deps) in [
        (4u64, 5u64, &[3u64][..]),
        (5, 4, &[3][..]),
        (4, 5, &[3, 4][..]),
    ] {
        let mut unplaced = base_events();
        unplaced.push(placed(
            event(2, "a", "a", &[1], "claim", claim_online(1)),
            None,
        ));
        unplaced.push(placed(
            event(3, "b", "p", &[1], "claim", claim_offline(1)),
            Some(at("feat/old", "old")),
        ));
        unplaced.push(placed(
            event(ra, "a", "a", &[2], "release", json!({"claim": (id(2))})),
            None,
        ));
        unplaced.push(placed(
            event(rp, "b", "p", rp_deps, "release", json!({})),
            Some(at("feat/old", "old")),
        ));
        assert_eq!(
            state(&unplaced).issue(uid(1)).unwrap().released_work_tip(),
            None
        );

        unplaced.push(placed(
            event(6, "a", "a", &[ra], "comment", json!({"text": "done"})),
            Some(at("feat/wip", "wip")),
        ));
        assert_eq!(
            state(&unplaced).issue(uid(1)).unwrap().released_work_tip(),
            Some(wip)
        );
    }
}

#[test]
fn concurrent_provisional_releases_conflict_while_later_offline_generation_supersedes() {
    // Two concurrent offline claims releasing in any order must conflict to None.
    for (p1, r1, p2, r2, r2_deps) in [
        (2u64, 4u64, 3u64, 5u64, &[3u64][..]),
        (2, 5, 3, 4, &[3][..]),
        (2, 3, 4, 5, &[4][..]),
        (4, 5, 2, 3, &[2][..]),
        (2, 3, 4, 5, &[4, 3][..]),
    ] {
        let mut events = base_events();
        events.push(placed(
            event(p1, "a", "p1", &[1], "claim", claim_offline(1)),
            Some(at("feat/wip", "wip")),
        ));
        events.push(placed(
            event(r1, "a", "p1", &[p1], "release", json!({})),
            Some(at("feat/wip", "wip")),
        ));
        events.push(placed(
            event(p2, "b", "p2", &[1], "claim", claim_offline(1)),
            Some(at("feat/old", "old")),
        ));
        events.push(placed(
            event(r2, "b", "p2", r2_deps, "release", json!({})),
            Some(at("feat/old", "old")),
        ));
        let proj = project(journal(&events)).unwrap();
        assert_eq!(
            proj.state().issue(uid(1)).unwrap().released_work_tip(),
            None,
            "order ({p1},{r1},{p2},{r2})"
        );
        let (encoded, _) = proj.encode(0);
        let decoded = decode_state(&encoded.state).unwrap();
        assert_eq!(decoded.issue(uid(1)).unwrap().released_work_tip(), None);
    }
}

#[test]
fn causally_later_offline_generation_supersedes_prior_released_work() {
    // A causally later offline generation starting after a confirmed release supersedes it,
    // even across compaction where rA is no longer a frontier head.
    let mut base = base_events();
    base.push(placed(
        event(2, "a", "a", &[1], "claim", claim_online(1)),
        Some(at("feat/wip", "wip")),
    ));
    base.push(placed(
        event(3, "a", "a", &[2], "release", json!({"claim": (id(2))})),
        Some(at("feat/wip", "wip")),
    ));
    base.push(placed(
        event(
            4,
            "b",
            "bystander",
            &[3],
            "comment",
            json!({"text": "synced"}),
        ),
        Some(at("main", "m1")),
    ));
    let later_claim = placed(
        event(5, "b", "p", &[4], "claim", claim_offline(1)),
        Some(at("feat/next", "n1")),
    );
    let later_release = placed(
        event(6, "b", "p", &[5], "release", json!({})),
        Some(at("feat/next", "n2")),
    );
    let expected = Some(WorkTip {
        branch: Some("feat/next"),
        commit: "n2",
    });

    let proj = project(journal(&base)).unwrap();
    assert!(
        proj.retains(uid(3)),
        "compacted projection must retain confirmed release epoch across later comments"
    );
    let (encoded, _) = proj.encode(0);
    let texts = encoded.texts.clone();
    let reloaded = Projection::decode(encoded).unwrap();
    let extended = extend_with(
        reloaded,
        &texts,
        &[("b", later_claim.clone()), ("b", later_release.clone())],
    );
    assert_eq!(
        extended.state().issue(uid(1)).unwrap().released_work_tip(),
        expected
    );

    base.extend([later_claim, later_release]);
    assert_eq!(
        state(&base).issue(uid(1)).unwrap().released_work_tip(),
        expected
    );

    // A causally later offline generation also supersedes an earlier offline release.
    let mut offline_seq = base_events();
    offline_seq.push(placed(
        event(2, "a", "p1", &[1], "claim", claim_offline(1)),
        Some(at("feat/wip", "wip")),
    ));
    offline_seq.push(placed(
        event(3, "a", "p1", &[2], "release", json!({})),
        Some(at("feat/wip", "wip")),
    ));
    offline_seq.push(placed(
        event(4, "b", "p2", &[3], "claim", claim_offline(1)),
        Some(at("feat/next", "n1")),
    ));
    offline_seq.push(placed(
        event(5, "b", "p2", &[4], "release", json!({})),
        Some(at("feat/next", "n2")),
    ));
    assert_eq!(
        state(&offline_seq)
            .issue(uid(1))
            .unwrap()
            .released_work_tip(),
        expected
    );
}

#[test]
fn unplaced_release_tracks_later_placed_comment_until_reopen_or_takeover() {
    // Confirmed unplaced claim + release retains owner for placed comment, ignores non-owner/set.
    let mut confirmed = base_events();
    confirmed.push(placed(
        event(2, "a", "a", &[1], "claim", claim_online(1)),
        None,
    ));
    confirmed.push(placed(
        event(3, "a", "a", &[2], "release", json!({"claim": (id(2))})),
        None,
    ));
    confirmed.push(placed(
        event(4, "a", "a", &[3], "set", json!({"fields": {"title": "t2"}})),
        Some(at("feat/other", "x0")),
    ));
    confirmed.push(placed(
        event(5, "a", "b", &[4], "comment", json!({"text": "bystander"})),
        Some(at("feat/other", "x1")),
    ));
    let proj_before = project(journal(&confirmed)).unwrap();
    assert_eq!(
        proj_before
            .state()
            .issue(uid(1))
            .unwrap()
            .released_work_tip(),
        None
    );
    let (encoded, _) = proj_before.encode(0);
    let texts = encoded.texts.clone();
    let follow_up = placed(
        event(6, "a", "a", &[5], "comment", json!({"text": "merged"})),
        Some(at("feat/done", "c1")),
    );
    let expected = Some(WorkTip {
        branch: Some("feat/done"),
        commit: "c1",
    });
    let reloaded = Projection::decode(encoded).unwrap();
    let extended = extend_with(reloaded, &texts, &[("a", follow_up.clone())]);
    assert_eq!(
        extended.state().issue(uid(1)).unwrap().released_work_tip(),
        expected
    );
    confirmed.push(follow_up);
    assert_eq!(
        state(&confirmed).issue(uid(1)).unwrap().released_work_tip(),
        expected
    );
}

#[test]
fn unplaced_release_handles_detached_offline_reopen_and_takeover_follow_ups() {
    // Detached follow-up comment after unplaced release.
    let mut detached = base_events();
    detached.push(placed(
        event(2, "a", "a", &[1], "claim", claim_online(1)),
        None,
    ));
    detached.push(placed(
        event(3, "a", "a", &[2], "release", json!({"claim": (id(2))})),
        None,
    ));
    detached.push(placed(
        event(4, "a", "a", &[3], "comment", json!({"text": "detached"})),
        Some(json!({"branch": null, "commit": "d1"})),
    ));
    assert_eq!(
        state(&detached).issue(uid(1)).unwrap().released_work_tip(),
        Some(WorkTip {
            branch: None,
            commit: "d1",
        })
    );

    // Offline unplaced claim + release retains owner for placed comment.
    let mut offline = base_events();
    offline.push(placed(
        event(2, "a", "p", &[1], "claim", claim_offline(1)),
        None,
    ));
    offline.push(placed(event(3, "a", "p", &[2], "release", json!({})), None));
    offline.push(placed(
        event(4, "a", "p", &[3], "comment", json!({"text": "shipped"})),
        Some(at("feat/off", "o1")),
    ));
    assert_eq!(
        state(&offline).issue(uid(1)).unwrap().released_work_tip(),
        Some(WorkTip {
            branch: Some("feat/off"),
            commit: "o1",
        })
    );

    // Reopen clears the unplaced release owner so a later comment is not tracked.
    let mut reopened = base_events();
    reopened.push(placed(
        event(2, "a", "a", &[1], "claim", claim_online(1)),
        None,
    ));
    reopened.push(placed(
        event(3, "a", "a", &[2], "release", json!({"claim": (id(2))})),
        None,
    ));
    reopened.push(placed(
        event(4, "a", "b", &[3], "reopen", json!({})),
        Some(at("main", "m1")),
    ));
    reopened.push(placed(
        event(5, "a", "a", &[4], "comment", json!({"text": "late"})),
        Some(at("feat/done", "c1")),
    ));
    assert_eq!(
        state(&reopened).issue(uid(1)).unwrap().released_work_tip(),
        None
    );

    // Unplaced takeover and release replaces the prior owner with the new owner.
    let mut taken = base_events();
    taken.push(placed(
        event(2, "a", "a", &[1], "claim", claim_online(1)),
        None,
    ));
    taken.push(placed(
        event(3, "a", "b", &[2], "claim", takeover(&id(2), 2)),
        None,
    ));
    taken.push(placed(
        event(4, "a", "b", &[3], "release", json!({"claim": (id(3))})),
        None,
    ));
    taken.push(placed(
        event(5, "a", "a", &[4], "comment", json!({"text": "old owner"})),
        Some(at("feat/a", "a1")),
    ));
    assert_eq!(
        state(&taken).issue(uid(1)).unwrap().released_work_tip(),
        None
    );
    taken.push(placed(
        event(6, "a", "b", &[5], "comment", json!({"text": "new owner"})),
        Some(at("feat/b", "b1")),
    ));
    assert_eq!(
        state(&taken).issue(uid(1)).unwrap().released_work_tip(),
        Some(WorkTip {
            branch: Some("feat/b"),
            commit: "b1",
        })
    );
}

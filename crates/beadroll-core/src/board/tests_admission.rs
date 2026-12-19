use super::tests::{encode_all, ev_id, msg_ev, open_ev, rep};
use super::tests_scale::checkpoint_by;
use super::*;

#[test]
fn admission_enforces_262144_byte_limit_and_stray_mismatched_replica_never_poisons_home() {
    let (r1, r2) = (rep("11111111"), rep("22222222"));
    let (id1, id2, id3) = (
        ev_id(1_700_000_000_000, 1),
        ev_id(1_700_000_000_100, 2),
        ev_id(1_700_000_000_200, 3),
    );

    let prefix = format!(
        "{{\"v\":2,\"id\":\"{id1}\",\"replica\":\"11111111\",\"deps\":[],\"actor\":{{\"name\":\"georg\"}},\"op\":\"thread_open\",\"target\":\"{id1}\",\"data\":{{\"channel\":\"general\",\"body\":\""
    );
    let suffix = "\"}}";
    let exact_pad = BOARD_MAX_EVENT_BYTES - 1 - prefix.len() - suffix.len();
    let exact_line = format!("{prefix}{}{suffix}\n", "a".repeat(exact_pad));
    assert_eq!(exact_line.len(), BOARD_MAX_EVENT_BYTES);

    let over_line = format!("{prefix}{}{suffix}\n", "a".repeat(exact_pad + 1));
    let mut j_over = BoardJournal::new();
    j_over.add_segment(over_line.as_bytes(), r1, "over");
    let p_over = j_over.replay();
    assert!(p_over.ancestry().is_empty());
    assert_eq!(p_over.diagnostics()[0].kind, TroubleKind::Invalid);

    let stray = format!(
        "{{\"v\":2,\"id\":\"{id1}\",\"replica\":\"11111111\",\"deps\":[],\"actor\":{{\"name\":\"eve\"}},\"op\":\"thread_open\",\"target\":\"{id1}\",\"data\":{{\"channel\":\"hijack\",\"body\":\"poison\"}}}}\n"
    );
    let r2_ok_1 = encode_board_event(&msg_ev(
        id2,
        (r2, "anna"),
        vec![id1],
        id1,
        "clean reply",
        None,
        MessageAwaitDelta::default(),
    ))
    .unwrap();
    let r2_ok_2 = encode_board_event(&checkpoint_by(id3, r2, vec![id2], "anna")).unwrap();
    let mut seg2 = r2_ok_1;
    seg2.extend_from_slice(stray.as_bytes());
    seg2.extend_from_slice(&r2_ok_2);

    let mut journal = BoardJournal::new();
    journal.add_segment(&seg2, r2, "r2");
    journal.add_segment(exact_line.as_bytes(), r1, "r1");
    let proj = journal.replay();

    assert_eq!(proj.thread(id1).unwrap().channel, "general");
    assert_eq!(proj.message(id1).unwrap().actor.name, "georg");
    assert_eq!(proj.message(id2).unwrap().body, "clean reply");
    assert!(proj.chain_breaks().is_empty());
    assert!(
        proj.diagnostics()
            .iter()
            .any(|d| d.kind == TroubleKind::Invalid && d.event == Some(id1))
    );
    assert!(
        !proj
            .diagnostics()
            .iter()
            .any(|d| d.kind == TroubleKind::Quarantined)
    );
}

#[test]
fn home_conflict_stand_in_is_deterministic_and_respects_single_vs_multi_replica_chains() {
    let (r1, r2) = (rep("11111111"), rep("22222222"));
    let (root, conflict, extra_a, extra_b, after) = (
        ev_id(1_700_000_000_000, 1),
        ev_id(1_700_000_000_100, 2),
        ev_id(1_700_000_000_050, 3),
        ev_id(1_700_000_000_060, 4),
        ev_id(1_700_000_000_200, 5),
    );
    let seg1 = encode_all(&[
        open_ev(root, (r1, "georg"), vec![], "general", "root", "fyi", &[]),
        checkpoint_by(extra_a, r1, vec![root], "georg"),
        msg_ev(
            conflict,
            (r1, "georg"),
            vec![root, extra_a],
            root,
            "variant A",
            None,
            MessageAwaitDelta::default(),
        ),
        msg_ev(
            after,
            (r1, "georg"),
            vec![conflict],
            root,
            "after stand-in",
            None,
            MessageAwaitDelta::default(),
        ),
    ]);
    let seg2 = encode_all(&[
        checkpoint_by(extra_b, r2, vec![root], "anna"),
        msg_ev(
            conflict,
            (r2, "anna"),
            vec![root, extra_b],
            root,
            "variant B",
            None,
            MessageAwaitDelta::default(),
        ),
    ]);

    let mut j_ab = BoardJournal::new();
    j_ab.add_segment(&seg1, r1, "r1");
    j_ab.add_segment(&seg2, r2, "r2");
    let p_ab = j_ab.replay();

    let mut j_ba = BoardJournal::new();
    j_ba.add_segment(&seg2, r2, "r2");
    j_ba.add_segment(&seg1, r1, "r1");
    let p_ba = j_ba.replay();

    let stand_ab = p_ab.ancestry().get(conflict).unwrap();
    let stand_ba = p_ba.ancestry().get(conflict).unwrap();
    assert_eq!(stand_ab.kind, PlacedKind::StandIn);
    assert_eq!(stand_ab.deps.as_ref(), &[root]);
    assert_eq!(stand_ab.ancestry_digest, stand_ba.ancestry_digest);
    assert_eq!(p_ab.history_digest(), p_ba.history_digest());
    assert!(p_ab.message(conflict).is_none());
    assert_eq!(p_ab.message(after).unwrap().body, "after stand-in");
    assert!(p_ab.ancestry().reaches(after, root));
    assert!(!p_ab.ancestry().reaches(conflict, extra_a));
    assert!(!p_ab.ancestry().reaches(conflict, extra_b));
    assert_ne!(stand_ab.chain, p_ab.ancestry().get(root).unwrap().chain);
    assert_ne!(stand_ab.chain, p_ab.ancestry().get(extra_a).unwrap().chain);
    assert_ne!(stand_ab.chain, p_ab.ancestry().get(extra_b).unwrap().chain);
}

#[test]
fn single_replica_stand_in_extends_replica_chain_when_reaching_tip() {
    let r1 = rep("11111111");
    let (root, conflict) = (ev_id(1_700_000_000_000, 1), ev_id(1_700_000_000_100, 2));
    let single_seg = encode_all(&[
        open_ev(root, (r1, "georg"), vec![], "general", "root", "fyi", &[]),
        msg_ev(
            conflict,
            (r1, "georg"),
            vec![root],
            root,
            "v1",
            None,
            MessageAwaitDelta::default(),
        ),
        msg_ev(
            conflict,
            (r1, "georg"),
            vec![root],
            root,
            "v2",
            None,
            MessageAwaitDelta::default(),
        ),
    ]);
    let mut j_single = BoardJournal::new();
    j_single.add_segment(&single_seg, r1, "single");
    let p_single = j_single.replay();
    assert_eq!(
        p_single.ancestry().get(conflict).unwrap().chain,
        p_single.ancestry().get(root).unwrap().chain
    );
}

#[test]
fn cyclic_stand_in_scc_clears_only_cyclic_stand_ins_and_preserves_unplaced_ancestors() {
    let (r1, r2) = (rep("11111111"), rep("22222222"));

    // Case 1: Unique cycle A <-> B, non-cyclic stand-in S depending on A, and M depending on S.
    // S is NOT in a cycle; A, B, S, and M must all stay pending.
    let (a, b, s, m) = (
        ev_id(1_000, 1),
        ev_id(1_000, 2),
        ev_id(1_000, 3),
        ev_id(1_000, 4),
    );
    let mut j1 = BoardJournal::new();
    j1.add_segment(
        &encode_all(&[
            checkpoint_by(a, r1, vec![b], "georg"),
            checkpoint_by(b, r1, vec![a], "georg"),
            checkpoint_by(s, r1, vec![a], "georg"),
            open_ev(
                m,
                (r1, "georg"),
                vec![s],
                "general",
                "must stay pending",
                "fyi",
                &[],
            ),
        ]),
        r1,
        "r1",
    );
    j1.add_segment(
        &encode_all(&[checkpoint_by(s, r2, vec![a], "anna")]),
        r2,
        "r2",
    );
    let p1 = j1.replay();
    assert!(p1.ancestry().is_empty());
    assert_eq!(p1.pending(), &[a, b, s, m]);

    // Case 2: Cyclic stand-in S1 <-> D, plus non-cyclic stand-in S2 depending on [R, D],
    // plus valid reply M targeting R depending on S2. Only S1 clears deps; S2 preserves [R, D]
    // so M reaches R and applies cleanly.
    let (r, s1, d, s2, reply) = (
        ev_id(2_000, 1),
        ev_id(2_000, 2),
        ev_id(2_000, 3),
        ev_id(2_000, 4),
        ev_id(2_000, 5),
    );
    let mut j2 = BoardJournal::new();
    j2.add_segment(
        &encode_all(&[
            open_ev(r, (r1, "georg"), vec![], "general", "root", "fyi", &[]),
            checkpoint_by(s1, r1, vec![d], "georg"),
            checkpoint_by(d, r1, vec![s1], "georg"),
            checkpoint_by(s2, r1, vec![r, d], "georg"),
            msg_ev(
                reply,
                (r1, "georg"),
                vec![s2],
                r,
                "must stay applied",
                Some(r),
                MessageAwaitDelta::default(),
            ),
        ]),
        r1,
        "r1",
    );
    j2.add_segment(
        &encode_all(&[
            checkpoint_by(s1, r2, vec![d], "anna"),
            checkpoint_by(s2, r2, vec![r, d], "anna"),
        ]),
        r2,
        "r2",
    );
    let p2 = j2.replay();
    assert!(p2.pending().is_empty());
    assert_eq!(p2.ancestry().get(s1).unwrap().deps.as_ref(), &[]);
    assert_eq!(p2.ancestry().get(s2).unwrap().deps.as_ref(), &[r, d]);
    assert_eq!(p2.message(reply).unwrap().body, "must stay applied");

    let (current, at_conflict) = j2.replay_with_anchor(s1);
    assert_eq!(current, p2);
    assert!(at_conflict.ancestry().placed_ids().eq([s1]));
    assert_eq!(at_conflict.ancestry().get(s1).unwrap().deps.as_ref(), &[]);

    // Case 3: Cyclic stand-in SCC S1 <-> S2 where S1 also depends on a missing event or
    // an unbreakable Unique cycle A <-> B stays pending.
    let missing = ev_id(3_000, 99);
    let (sm1, sm2) = (ev_id(3_000, 1), ev_id(3_000, 2));
    let mut j3 = BoardJournal::new();
    j3.add_segment(
        &encode_all(&[
            checkpoint_by(sm1, r1, vec![missing, sm2], "georg"),
            checkpoint_by(sm2, r1, vec![sm1], "georg"),
        ]),
        r1,
        "r1",
    );
    j3.add_segment(
        &encode_all(&[
            checkpoint_by(sm1, r2, vec![missing, sm2], "anna"),
            checkpoint_by(sm2, r2, vec![sm1], "anna"),
        ]),
        r2,
        "r2",
    );
    let p3 = j3.replay();
    assert_eq!(p3.pending(), &[sm1, sm2]);
}

#[test]
fn mixed_scc_with_unique_sub_cycle_keeps_stand_ins_and_dependents_pending() {
    let (r1, r2) = (rep("11111111"), rep("22222222"));

    // A <-> B (Unique), B -> S2, S1 -> [S2, A], S2 -> [S1], M -> [S1].
    // All four cyclic nodes form one SCC, but clearing S1/S2 leaves A <-> B stuck.
    let (a, b, s1, s2, m) = (
        ev_id(4_000, 1),
        ev_id(4_000, 2),
        ev_id(4_000, 3),
        ev_id(4_000, 4),
        ev_id(4_000, 5),
    );
    let mut j = BoardJournal::new();
    j.add_segment(
        &encode_all(&[
            checkpoint_by(a, r1, vec![b], "georg"),
            checkpoint_by(b, r1, vec![a, s2], "georg"),
            checkpoint_by(s1, r1, vec![a, s2], "georg"),
            checkpoint_by(s2, r1, vec![s1], "georg"),
            open_ev(
                m,
                (r1, "georg"),
                vec![s1],
                "general",
                "must stay pending",
                "fyi",
                &[],
            ),
        ]),
        r1,
        "r1",
    );
    j.add_segment(
        &encode_all(&[
            checkpoint_by(s1, r2, vec![a, s2], "anna"),
            checkpoint_by(s2, r2, vec![s1], "anna"),
        ]),
        r2,
        "r2",
    );
    let p = j.replay();
    assert!(p.ancestry().is_empty());
    assert_eq!(p.pending(), &[a, b, s1, s2, m]);
}

#[test]
fn conflicting_trailing_home_variant_detects_own_replica_chain_break() {
    let r = rep("11111111");
    let (a, b) = (ev_id(1_700_000_000_000, 1), ev_id(1_700_000_000_100, 2));
    let variant = |body| {
        encode_board_event(&open_ev(
            a,
            (r, "georg"),
            vec![],
            "general",
            body,
            "fyi",
            &[],
        ))
        .unwrap()
    };
    let a1 = variant("first");
    let b_line = encode_board_event(&checkpoint_by(b, r, vec![a], "georg")).unwrap();
    let (a2, a3) = (variant("conflict"), variant("conflict-3"));

    // Byte-identical duplicate of A before B does not cause a break, while trailing
    // conflicting variants A' and A'' report a single deduplicated chain break at A.
    let mut seg = Vec::new();
    for part in [&a1, &a1, &b_line, &a2, &a3] {
        seg.extend_from_slice(part);
    }

    let mut journal = BoardJournal::new();
    journal.add_segment(&seg, r, "r1/000001.jsonl");
    let proj = journal.replay();

    assert_eq!(proj.causes_for(r).predecessor, Some(a));
    assert!(proj.has_chain_break(r));
    assert_eq!(proj.chain_breaks()[&r], vec![a]);
}

#[test]
fn flaw_placement_unknown_kind_and_degraded_message_await_preserve_forward_compat() {
    let r = rep("aaaaaaaa");
    let (t, future_v3, unknown_op, degraded_msg, bad_reply_to, after) = (
        ev_id(1_700_000_000_000, 1),
        ev_id(1_700_000_000_100, 2),
        ev_id(1_700_000_000_200, 3),
        ev_id(1_700_000_000_300, 4),
        ev_id(1_700_000_000_400, 5),
        ev_id(1_700_000_000_500, 6),
    );

    let mut seg = encode_board_event(&open_ev(
        t,
        (r, "georg"),
        vec![],
        "general",
        "custom kind thread",
        "incident-p0",
        &[],
    ))
    .unwrap();
    seg.extend_from_slice(
        format!(
            "{{\"v\":3,\"id\":\"{future_v3}\",\"replica\":\"aaaaaaaa\",\"deps\":[\"{t}\"],\"actor\":{{\"name\":\"georg\"}},\"op\":\"future_thing\",\"target\":\"{t}\",\"data\":{{}}}}\n"
        )
        .as_bytes(),
    );
    seg.extend_from_slice(
        format!(
            "{{\"v\":2,\"id\":\"{unknown_op}\",\"replica\":\"aaaaaaaa\",\"deps\":[\"{future_v3}\"],\"actor\":{{\"name\":\"georg\"}},\"op\":\"message_edit\",\"target\":\"{t}\",\"data\":{{\"body\":\"edited\"}}}}\n"
        )
        .as_bytes(),
    );
    seg.extend_from_slice(
        format!(
            "{{\"v\":2,\"id\":\"{degraded_msg}\",\"replica\":\"aaaaaaaa\",\"deps\":[\"{unknown_op}\"],\"actor\":{{\"name\":\"anna\"}},\"op\":\"message_add\",\"target\":\"{t}\",\"data\":{{\"body\":\"still visible @georg\",\"await_add\":[\"georg\"],\"await_future\":true}}}}\n"
        )
        .as_bytes(),
    );
    seg.extend_from_slice(&encode_all(&[
        msg_ev(
            bad_reply_to,
            (r, "anna"),
            vec![degraded_msg],
            t,
            "bad reply_to",
            Some(unknown_op),
            MessageAwaitDelta::default(),
        ),
        msg_ev(
            after,
            (r, "georg"),
            vec![bad_reply_to],
            t,
            "downstream alive",
            Some(degraded_msg),
            MessageAwaitDelta::default(),
        ),
    ]));

    let mut journal = BoardJournal::new();
    journal.add_segment(&seg, r, "seg");
    let proj = journal.replay();

    assert!(proj.pending().is_empty());
    assert!(proj.chain_breaks().is_empty());
    assert_eq!(proj.thread(t).unwrap().kind(), "incident-p0");
    assert_eq!(proj.thread(t).unwrap().kind_rank(), 4);
    assert_eq!(
        proj.ancestry().get(future_v3).unwrap().kind,
        PlacedKind::Flaw { target: Some(t) }
    );
    assert_eq!(
        proj.ancestry().get(unknown_op).unwrap().kind,
        PlacedKind::Flaw { target: Some(t) }
    );
    assert_eq!(
        proj.ancestry().get(bad_reply_to).unwrap().kind,
        PlacedKind::Flaw { target: Some(t) }
    );
    assert!(proj.message(bad_reply_to).is_none());
    assert_eq!(
        proj.message(degraded_msg).unwrap().body,
        "still visible @georg"
    );
    assert_eq!(proj.message(degraded_msg).unwrap().mentions, vec!["georg"]);
    assert!(proj.thread(t).unwrap().awaiting.is_empty());
    assert_eq!(proj.message(after).unwrap().body, "downstream alive");
}

#[test]
fn diagnostics_keep_physical_line_numbers_and_lexical_ties_across_replays() {
    let r = rep("deadbeef");
    let id = ev_id(1_750_000_000_000, 1);
    let unknown = format!(
        r#"{{"v":2,"id":"{id}","replica":"{r}","deps":[],"actor":{{"name":"a"}},"op":"future","target":null,"data":{{}}}}"#
    );
    let segment = format!("invalid\n{unknown}{}{unknown}\n", "\n".repeat(8));
    let mut journal = BoardJournal::new();
    journal.add_segment(segment.as_bytes(), r, "events/one");
    journal.add_segment(unknown.as_bytes(), r, "events/two");
    let (full, anchor) = journal.replay_with_anchor(id);
    for projection in [full, anchor, journal.replay()] {
        let diagnostics = projection.diagnostics();
        assert_eq!(diagnostics.len(), 2, "{diagnostics:?}");
        assert_eq!(diagnostics[0].origin.as_deref(), Some("events/one:1"));
        assert_eq!(diagnostics[1].kind, TroubleKind::Flaw);
        assert_eq!(diagnostics[1].origin.as_deref(), Some("events/one:10"));
    }
}

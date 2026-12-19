use super::tests::{ev_id, msg_ev, open_ev, rep};
use super::tests_awaiting::{ans_delta, ask_ev};
use super::{
    ActorMeta, AwaitAnswerKind, BoardEvent, BoardJournal, BoardOp, BoardProjection, ClearAwaiting,
    MessageAwaitDelta, PlacedKind, RetractState, ThreadAwaitDelta, TroubleKind, encode_board_event,
};
use crate::id::{EventId, ReplicaId};

pub(super) fn checkpoint_ev(id: EventId, replica: ReplicaId, deps: Vec<EventId>) -> BoardEvent {
    checkpoint_by(id, replica, deps, "sync")
}

pub(super) fn checkpoint_by(
    id: EventId,
    replica: ReplicaId,
    deps: Vec<EventId>,
    actor: &str,
) -> BoardEvent {
    BoardEvent {
        id,
        replica,
        deps,
        actor: ActorMeta::named(actor),
        op: BoardOp::Checkpoint,
    }
}

pub(super) fn merge_in_chunks(
    journal: &mut BoardJournal,
    frontier: Vec<EventId>,
    rep_id: ReplicaId,
    ts_base: u64,
    seq_base: u128,
) -> EventId {
    let mut seg = Vec::new();
    let mut prev: Option<EventId> = None;
    for (idx, chunk) in frontier.chunks(63).enumerate() {
        let step = (idx + 1) as u64;
        let id = ev_id(ts_base + step, seq_base + u128::from(step));
        let mut deps = Vec::with_capacity(chunk.len() + usize::from(prev.is_some()));
        if let Some(p) = prev {
            deps.push(p);
        }
        deps.extend_from_slice(chunk);
        seg.extend_from_slice(&encode_board_event(&checkpoint_ev(id, rep_id, deps)).unwrap());
        prev = Some(id);
    }
    if !seg.is_empty() {
        journal.add_segment(&seg, rep_id, "merge");
    }
    prev.unwrap_or(frontier[0])
}

#[test]
fn wide_finite_integer_versions_admit_as_placed_flaws_and_quarantine_conflicts() {
    let r = rep("aaaaaaaa");
    let mut seg = Vec::new();
    let mut prev: Option<EventId> = None;

    for (idx, version_field) in [
        "\"v\":18446744073709551616",
        "\"v\":-9223372036854775809",
        "\"v\":-0",
        r#""nested":{"v":1.5},"\u0076":18446744073709551616"#,
    ]
    .into_iter()
    .enumerate()
    {
        let i = idx as u64;
        let id = ev_id(1_700_000_000_000 + i * 2, u128::from(i * 2 + 1));
        let ck = ev_id(1_700_000_000_001 + i * 2, u128::from(i * 2 + 2));
        let deps_json = prev.map_or_else(String::new, |p| format!("\"{p}\""));
        seg.extend_from_slice(
            format!(
                "{{{version_field},\"id\":\"{id}\",\"replica\":\"aaaaaaaa\",\"deps\":[{deps_json}],\"actor\":{{\"name\":\"georg\"}},\"op\":\"checkpoint\",\"target\":null,\"data\":{{}}}}\n"
            )
            .as_bytes(),
        );
        seg.extend_from_slice(&encode_board_event(&checkpoint_ev(ck, r, vec![id])).unwrap());
        prev = Some(ck);
    }

    // Conflicting v=2 thread_open reusing the oversized-version id must quarantine both.
    let conflict_id = ev_id(1_700_000_000_100, 100);
    seg.extend_from_slice(
        format!(
            "{{\"v\":18446744073709551616,\"id\":\"{conflict_id}\",\"replica\":\"aaaaaaaa\",\"deps\":[],\"actor\":{{\"name\":\"georg\"}},\"op\":\"checkpoint\",\"target\":null,\"data\":{{}}}}\n"
        )
        .as_bytes(),
    );
    seg.extend_from_slice(
        &encode_board_event(&open_ev(
            conflict_id,
            (r, "georg"),
            vec![],
            "general",
            "must quarantine",
            "fyi",
            &[],
        ))
        .unwrap(),
    );

    // Non-integer JSON numbers remain Invalid (unplaced).
    let mut invalid_ids = Vec::new();
    for (idx, bad_v) in ["2.0", "1.5", "1e5"].into_iter().enumerate() {
        let id = ev_id(1_700_000_000_200 + idx as u64, 200 + idx as u128);
        invalid_ids.push(id);
        seg.extend_from_slice(
            format!(
                "{{\"v\":{bad_v},\"id\":\"{id}\",\"replica\":\"aaaaaaaa\",\"deps\":[],\"actor\":{{\"name\":\"georg\"}},\"op\":\"checkpoint\",\"target\":null,\"data\":{{}}}}\n"
            )
            .as_bytes(),
        );
    }

    let mut journal = BoardJournal::new();
    journal.add_segment(&seg, r, "seg");
    let proj = journal.replay();

    assert_eq!(proj.ancestry().len(), 9);
    assert!(proj.threads().is_empty());
    assert_eq!(
        proj.ancestry().get(conflict_id).unwrap().kind,
        PlacedKind::StandIn
    );
    for id in invalid_ids {
        assert!(!proj.ancestry().contains(id));
    }
    let invalid_count = proj
        .diagnostics()
        .iter()
        .filter(|d| d.kind == TroubleKind::Invalid)
        .count();
    assert_eq!(invalid_count, 3);
    assert_eq!(BoardProjection::decode(&proj.encode()).unwrap(), proj);
}

#[test]
fn shared_join_bases_and_two_replica_ping_pong_stay_compact_and_round_trip() {
    let mut journal = BoardJournal::new();
    let mut roots_a = Vec::new();
    for i in 0u64..256 {
        let r = rep(&format!("{:08x}", 0x1000_0000u64 + i));
        let id = ev_id(1_700_000_000_000 + i, u128::from(i + 1));
        journal.add_segment(
            &encode_board_event(&checkpoint_ev(id, r, vec![])).unwrap(),
            r,
            "a",
        );
        roots_a.push(id);
    }
    let merge_a = merge_in_chunks(
        &mut journal,
        roots_a,
        rep("20000001"),
        1_700_000_010_000,
        10_000,
    );

    let mut roots_b = Vec::new();
    for i in 0u64..18 {
        let r = rep(&format!("{:08x}", 0x3000_0000u64 + i));
        let id = ev_id(1_700_000_020_000 + i, u128::from(20_000 + i));
        journal.add_segment(
            &encode_board_event(&checkpoint_ev(id, r, vec![])).unwrap(),
            r,
            "b",
        );
        roots_b.push(id);
    }
    let merge_b = merge_in_chunks(
        &mut journal,
        roots_b,
        rep("20000002"),
        1_700_000_030_000,
        30_000,
    );

    // 512 concurrent siblings sharing exact deps [merge_a, merge_b] share one interned base.
    for i in 0u64..512 {
        let r = rep(&format!("{:08x}", 0x4000_0000u64 + i));
        let id = ev_id(1_700_000_040_000 + i, u128::from(40_000 + i));
        journal.add_segment(
            &encode_board_event(&checkpoint_ev(id, r, vec![merge_a, merge_b])).unwrap(),
            r,
            "sib",
        );
    }

    // Two-replica ping-pong after rebase onto the wide base stays layered with zero copies.
    let (r_ping, r_pong) = (rep("50000001"), rep("50000002"));
    let (mut seg_ping, mut seg_pong) = (Vec::new(), Vec::new());
    let mut last_ping = merge_a;
    let mut last_pong = merge_b;
    for i in 0u64..200 {
        let id = ev_id(1_700_000_050_000 + i, u128::from(50_000 + i));
        if i % 2 == 0 {
            seg_ping.extend_from_slice(
                &encode_board_event(&checkpoint_ev(id, r_ping, vec![last_ping, last_pong]))
                    .unwrap(),
            );
            last_ping = id;
        } else {
            seg_pong.extend_from_slice(
                &encode_board_event(&checkpoint_ev(id, r_pong, vec![last_ping, last_pong]))
                    .unwrap(),
            );
            last_pong = id;
        }
    }
    journal.add_segment(&seg_ping, r_ping, "ping");
    journal.add_segment(&seg_pong, r_pong, "pong");

    let proj = journal.replay();
    assert!(proj.diagnostics().is_empty());
    assert!(
        proj.ancestry().positions_len() < 4_000,
        "positions exploded to {}",
        proj.ancestry().positions_len()
    );
    assert_eq!(BoardProjection::decode(&proj.encode()).unwrap(), proj);
}

fn add_concurrent_asks(
    journal: &mut BoardJournal,
    thread: EventId,
    rep_base: u64,
    ts_base: u64,
    n: u64,
) -> Vec<EventId> {
    let mut ids = Vec::with_capacity(n as usize);
    for i in 0..n {
        let r = rep(&format!("{:08x}", rep_base + i));
        let id = ev_id(ts_base + i, u128::from(ts_base % 100_000 + i));
        journal.add_segment(
            &encode_board_event(&ask_ev(id, r, vec![thread], "q", thread, None, &["a"])).unwrap(),
            r,
            "ask",
        );
        ids.push(id);
    }
    ids
}

fn add_concurrent_answers(
    journal: &mut BoardJournal,
    thread: EventId,
    dep: EventId,
    rep_base: u64,
    ts_base: u64,
    n: u64,
) {
    for i in 0..n {
        let r = rep(&format!("{:08x}", rep_base + i));
        let id = ev_id(ts_base + i, u128::from(ts_base % 100_000 + i));
        journal.add_segment(
            &encode_board_event(&msg_ev(
                id,
                (r, "a"),
                vec![dep],
                thread,
                "ans",
                None,
                ans_delta(AwaitAnswerKind::Explicit, &[]),
            ))
            .unwrap(),
            r,
            "ans",
        );
    }
}

#[test]
fn concurrent_answers_and_cleared_answers_avoid_cubic_blowup() {
    let mut journal = BoardJournal::new();
    let r_root = rep("11111111");
    let (t1, t2) = (ev_id(1_700_000_000_000, 1), ev_id(1_700_000_000_001, 2));
    journal.add_segment(
        &encode_board_event(&open_ev(t1, (r_root, "q"), vec![], "s", "r1", "fyi", &[])).unwrap(),
        r_root,
        "r1",
    );
    journal.add_segment(
        &encode_board_event(&open_ev(t2, (r_root, "q"), vec![t1], "s", "r2", "fyi", &[])).unwrap(),
        r_root,
        "r2",
    );

    let n = 256u64;
    let asks1 = add_concurrent_asks(&mut journal, t1, 0x1000_0000, 1_700_000_001_000, n);
    let asks2 = add_concurrent_asks(&mut journal, t2, 0x2000_0000, 1_700_000_002_000, n);
    let m1 = merge_in_chunks(
        &mut journal,
        asks1,
        rep("30000001"),
        1_700_000_010_000,
        10_000,
    );
    let m2 = merge_in_chunks(
        &mut journal,
        asks2,
        rep("30000002"),
        1_700_000_011_000,
        11_000,
    );
    let clr2 = ev_id(1_700_000_012_000, 12_000);
    journal.add_segment(
        &encode_board_event(&BoardEvent {
            id: clr2,
            replica: rep("30000002"),
            deps: vec![m2],
            actor: ActorMeta::named("q"),
            op: BoardOp::ThreadAwait {
                thread_uid: t2,
                delta: ThreadAwaitDelta {
                    await_replace: None,
                    await_add: vec![],
                    await_clear: ClearAwaiting::Clear,
                    kind: None,
                },
            },
        })
        .unwrap(),
        rep("30000002"),
        "clr2",
    );

    add_concurrent_answers(&mut journal, t1, m1, 0x4000_0000, 1_700_000_020_000, n);
    add_concurrent_answers(&mut journal, t2, clr2, 0x5000_0000, 1_700_000_030_000, n);

    let proj = journal.replay();
    assert!(proj.thread(t1).unwrap().awaiting.explicit.is_empty());
    assert_eq!(
        proj.thread(t1).unwrap().awaiting.auto["q"].len(),
        n as usize
    );
    assert!(proj.thread(t2).unwrap().awaiting.is_empty());
}

fn append_two_retract_branches(journal: &mut BoardJournal, replies: &[EventId], after: EventId) {
    for (branch_idx, rep_hex) in ["30000001", "30000002"].into_iter().enumerate() {
        let rb = rep(rep_hex);
        let (mut bseg, mut bprev) = (Vec::new(), after);
        for (i, &msg_uid) in replies.iter().enumerate() {
            let rid = ev_id(
                1_700_000_100_000 + branch_idx as u64 * 10_000 + i as u64,
                100_000 + branch_idx as u128 * 10_000 + i as u128,
            );
            bseg.extend_from_slice(
                &encode_board_event(&BoardEvent {
                    id: rid,
                    replica: rb,
                    deps: vec![bprev],
                    actor: ActorMeta::named("mod"),
                    op: BoardOp::MessageRetract {
                        message_uid: msg_uid,
                        state: RetractState::Retracted,
                        reason: None,
                    },
                })
                .unwrap(),
            );
            bprev = rid;
        }
        journal.add_segment(&bseg, rb, "ret");
    }
}

#[test]
fn distinct_handles_reverse_auto_and_two_head_retracts_stay_fast() {
    let mut journal = BoardJournal::new();
    let mut roots = Vec::new();
    for i in 0u64..512 {
        let r = rep(&format!("{:08x}", 0x1000_0000u64 + i));
        let id = ev_id(1_700_000_000_000 + i, u128::from(i + 1));
        journal.add_segment(
            &encode_board_event(&checkpoint_ev(id, r, vec![])).unwrap(),
            r,
            "r",
        );
        roots.push(id);
    }
    let wide = merge_in_chunks(
        &mut journal,
        roots,
        rep("20000001"),
        1_700_000_010_000,
        10_000,
    );

    let r_lin = rep("20000002");
    let t_auto = ev_id(1_700_000_020_000, 20_000);
    let mut seg = encode_board_event(&open_ev(
        t_auto,
        (r_lin, "q"),
        vec![wide],
        "s",
        "r",
        "fyi",
        &[],
    ))
    .unwrap();
    let mut prev = t_auto;
    for i in 0u64..512 {
        let ask = ev_id(1_700_000_030_000 + i, u128::from(30_000 + i));
        let ans = ev_id(1_700_000_090_000 - i, u128::from(90_000 - i));
        let handle = format!("h{i}");
        seg.extend_from_slice(
            &encode_board_event(&ask_ev(
                ask,
                r_lin,
                vec![prev],
                "q",
                t_auto,
                None,
                &[&handle],
            ))
            .unwrap(),
        );
        seg.extend_from_slice(
            &encode_board_event(&msg_ev(
                ans,
                (r_lin, &handle),
                vec![ask],
                t_auto,
                "ok",
                None,
                ans_delta(AwaitAnswerKind::Explicit, &[]),
            ))
            .unwrap(),
        );
        prev = ans;
    }

    let t_ret = ev_id(1_700_000_095_000, 95_000);
    seg.extend_from_slice(
        &encode_board_event(&open_ev(
            t_ret,
            (r_lin, "q"),
            vec![prev],
            "s",
            "r",
            "fyi",
            &[],
        ))
        .unwrap(),
    );
    let (mut rprev, mut replies) = (t_ret, Vec::new());
    for i in 0u64..256 {
        let mid = ev_id(1_700_000_096_000 + i, u128::from(96_000 + i));
        seg.extend_from_slice(
            &encode_board_event(&msg_ev(
                mid,
                (r_lin, "a"),
                vec![rprev],
                t_ret,
                "m",
                None,
                MessageAwaitDelta::default(),
            ))
            .unwrap(),
        );
        replies.push(mid);
        rprev = mid;
    }
    journal.add_segment(&seg, r_lin, "lin");
    append_two_retract_branches(&mut journal, &replies, rprev);

    let proj = journal.replay();
    assert!(proj.thread(t_auto).unwrap().awaiting.explicit.is_empty());
    assert_eq!(proj.thread(t_auto).unwrap().awaiting.auto["q"].len(), 512);
    assert_eq!(proj.message(replies[0]).unwrap().retract_heads.len(), 2);
    assert_eq!(BoardProjection::decode(&proj.encode()).unwrap(), proj);
}

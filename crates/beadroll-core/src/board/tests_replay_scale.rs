use super::tests::{ev_id, msg_ev, open_ev, rep};
use super::*;
use crate::id::EventId;

#[test]
fn poset_order_prunes_redundant_edges_across_long_tail_after_wide_merge() {
    let r_main = rep("11111111");
    let root = ev_id(1_700_000_000_000, 1);
    let mut journal = BoardJournal::new();
    journal.add_segment(
        &encode_board_event(&open_ev(
            root,
            (r_main, "georg"),
            vec![],
            "scale",
            "root",
            "fyi",
            &[],
        ))
        .unwrap(),
        r_main,
        "root",
    );

    // 512 concurrent replies merged through bounded checkpoints, then 3,000 linear replies.
    let mut branch_ids = Vec::with_capacity(512);
    for i in 0u64..512 {
        let rep_i = rep(&format!("{:08x}", 0x2000_0000u64 + i));
        let id = ev_id(1_700_000_010_000 + i, u128::from(i + 2));
        branch_ids.push(id);
        let line = encode_board_event(&msg_ev(
            id,
            (rep_i, "anna"),
            vec![root],
            root,
            "branch",
            None,
            MessageAwaitDelta::default(),
        ))
        .unwrap();
        journal.add_segment(&line, rep_i, "branch");
    }

    let mut seg_tail = Vec::new();
    let mut merge_tip: Option<EventId> = None;
    for (idx, chunk) in branch_ids.chunks(64).enumerate() {
        let id = ev_id(1_700_000_100_000 + idx as u64, (idx + 1) as u128);
        let mut deps = chunk.to_vec();
        if let Some(prev) = merge_tip {
            deps.push(prev);
        }
        seg_tail.extend_from_slice(
            &encode_board_event(&BoardEvent {
                id,
                replica: r_main,
                deps,
                actor: ActorMeta::named("georg"),
                op: BoardOp::Checkpoint,
            })
            .unwrap(),
        );
        merge_tip = Some(id);
    }

    let mut prev = merge_tip.unwrap();
    for i in 0u64..3_000 {
        let id = ev_id(1_700_000_200_000 + i, u128::from(i + 1));
        seg_tail.extend_from_slice(
            &encode_board_event(&msg_ev(
                id,
                (r_main, "georg"),
                vec![prev],
                root,
                "tail",
                None,
                MessageAwaitDelta::default(),
            ))
            .unwrap(),
        );
        prev = id;
    }
    journal.add_segment(&seg_tail, r_main, "tail");

    let proj = journal.replay();
    let thread = proj.thread(root).unwrap();
    assert!(thread.had_branch);
    assert_eq!(thread.message_order.len(), 1 + 512 + 3_000);
    assert_eq!(thread.message_order[0], root);
    assert_eq!(thread.message_order[512], branch_ids[511]);
    assert_eq!(*thread.message_order.last().unwrap(), prev);
}

#[test]
fn linear_multi_replica_stand_ins_collapse_onto_one_dedicated_chain() {
    let (r1, r2) = (rep("11111111"), rep("22222222"));
    let (mut seg1, mut seg2) = (Vec::new(), Vec::new());
    let mut prev: Option<EventId> = None;
    let count = 2_000u64;
    for i in 0..count {
        let id = ev_id(1_700_000_000_000 + i, u128::from(i + 1));
        let deps: Vec<EventId> = prev.into_iter().collect();
        seg1.extend_from_slice(
            &encode_board_event(&BoardEvent {
                id,
                replica: r1,
                deps: deps.clone(),
                actor: ActorMeta::named("georg"),
                op: BoardOp::Checkpoint,
            })
            .unwrap(),
        );
        seg2.extend_from_slice(
            &encode_board_event(&BoardEvent {
                id,
                replica: r2,
                deps,
                actor: ActorMeta::named("anna"),
                op: BoardOp::Checkpoint,
            })
            .unwrap(),
        );
        prev = Some(id);
    }
    let mut journal = BoardJournal::new();
    journal.add_segment(&seg1, r1, "r1");
    journal.add_segment(&seg2, r2, "r2");
    let proj = journal.replay();

    assert_eq!(proj.ancestry().len(), count as usize);
    assert_eq!(proj.ancestry().chain_count(), 1);
    assert_eq!(proj.ancestry().positions_len(), 0);
    assert_eq!(proj.ancestry().patch_len_total(), 0);
    assert!(
        proj.ancestry()
            .reaches(prev.unwrap(), ev_id(1_700_000_000_000, 1))
    );
}

#[test]
fn wide_merge_followed_by_two_wide_ladder_stays_compact_and_round_trips_snapshot() {
    let (r1, r2) = (rep("11111111"), rep("22222222"));
    let mut roots = Vec::with_capacity(512);
    let mut seg1 = Vec::new();
    for i in 0u64..512 {
        let id = ev_id(1_700_000_000_000 + i, u128::from(i + 1));
        roots.push(id);
        seg1.extend_from_slice(
            &encode_board_event(&BoardEvent {
                id,
                replica: r1,
                deps: vec![],
                actor: ActorMeta::named("georg"),
                op: BoardOp::Checkpoint,
            })
            .unwrap(),
        );
    }

    let mut merge_tip: Option<EventId> = None;
    for (idx, chunk) in roots.chunks(64).enumerate() {
        let id = ev_id(1_700_000_100_000 + idx as u64, (idx + 1) as u128);
        let mut deps = chunk.to_vec();
        if let Some(prev) = merge_tip {
            deps.push(prev);
        }
        seg1.extend_from_slice(
            &encode_board_event(&BoardEvent {
                id,
                replica: r1,
                deps,
                actor: ActorMeta::named("georg"),
                op: BoardOp::Checkpoint,
            })
            .unwrap(),
        );
        merge_tip = Some(id);
    }

    let mut j_base = BoardJournal::new();
    j_base.add_segment(&seg1, r1, "r1");
    let positions_after_merge = j_base.replay().ancestry().positions_len();

    let m = merge_tip.unwrap();
    let mut seg2 = Vec::new();
    let mut x_prev = ev_id(1_700_000_200_000, 1);
    let mut y_prev = ev_id(1_700_000_200_001, 2);
    seg1.extend_from_slice(
        &encode_board_event(&BoardEvent {
            id: x_prev,
            replica: r1,
            deps: vec![m],
            actor: ActorMeta::named("georg"),
            op: BoardOp::Checkpoint,
        })
        .unwrap(),
    );
    seg2.extend_from_slice(
        &encode_board_event(&BoardEvent {
            id: y_prev,
            replica: r2,
            deps: vec![m],
            actor: ActorMeta::named("anna"),
            op: BoardOp::Checkpoint,
        })
        .unwrap(),
    );

    let steps = 1_500u64;
    for k in 1..=steps {
        let x_k = ev_id(1_700_000_200_000 + k * 2, u128::from(k * 2 + 1));
        let y_k = ev_id(1_700_000_200_000 + k * 2 + 1, u128::from(k * 2 + 2));
        seg1.extend_from_slice(
            &encode_board_event(&BoardEvent {
                id: x_k,
                replica: r1,
                deps: vec![x_prev, y_prev],
                actor: ActorMeta::named("georg"),
                op: BoardOp::Checkpoint,
            })
            .unwrap(),
        );
        seg2.extend_from_slice(
            &encode_board_event(&BoardEvent {
                id: y_k,
                replica: r2,
                deps: vec![x_prev, y_prev],
                actor: ActorMeta::named("anna"),
                op: BoardOp::Checkpoint,
            })
            .unwrap(),
        );
        x_prev = x_k;
        y_prev = y_k;
    }

    let mut journal = BoardJournal::new();
    journal.add_segment(&seg1, r1, "r1");
    journal.add_segment(&seg2, r2, "r2");
    let proj = journal.replay();

    assert_eq!(proj.ancestry().positions_len(), positions_after_merge);
    assert_eq!(proj.ancestry().patch_len_total(), (steps as usize) * 2 + 1);
    assert!(proj.ancestry().reaches(x_prev, roots[0]));
    assert!(proj.ancestry().reaches(x_prev, roots[511]));
    assert!(proj.ancestry().reaches(y_prev, roots[0]));
    assert_eq!(BoardProjection::decode(&proj.encode()).unwrap(), proj);
}

#[test]
fn many_concurrent_register_writes_finalize_in_linear_time_and_round_trip() {
    let r_root = rep("11111111");
    let root = ev_id(1_700_000_000_000, 1);
    let mut journal = BoardJournal::new();
    journal.add_segment(
        &encode_board_event(&open_ev(
            root,
            (r_root, "georg"),
            vec![],
            "general",
            "root",
            "fyi",
            &[],
        ))
        .unwrap(),
        r_root,
        "root",
    );

    let count = 3_000u64;
    let mut last_id = root;
    for i in 0..count {
        let rep_i = rep(&format!("{:08x}", 0x4000_0000u64 + i));
        let id = ev_id(1_700_000_010_000 + i, u128::from(i + 2));
        last_id = id;
        let line = encode_board_event(&BoardEvent {
            id,
            replica: rep_i,
            deps: vec![root],
            actor: ActorMeta::named("anna"),
            op: BoardOp::ThreadStatus {
                thread_uid: root,
                status: ThreadStatus::Resolved,
                reason: None,
            },
        })
        .unwrap();
        journal.add_segment(&line, rep_i, "st");
    }

    let proj = journal.replay();
    let thread = proj.thread(root).unwrap();
    assert_eq!(thread.status_heads.len(), count as usize);
    assert_eq!(thread.status_winner().unwrap().0, last_id);
    assert_eq!(BoardProjection::decode(&proj.encode()).unwrap(), proj);
}

#[test]
fn wide_await_add_under_concurrent_clears_and_replaces_stays_fast() {
    let r_base = rep("11111111");
    let t2 = ev_id(1_700_001_000_000, 1);
    let add_id = ev_id(1_700_001_000_100, 2);
    let mut j2 = BoardJournal::new();
    j2.add_segment(
        &encode_board_event(&open_ev(
            t2,
            (r_base, "q"),
            vec![],
            "scale",
            "root",
            "fyi",
            &[],
        ))
        .unwrap(),
        r_base,
        "root",
    );
    let handles_json: String = (0..2_000)
        .map(|i| format!("\"h{i}\""))
        .collect::<Vec<_>>()
        .join(",");
    let wide_add = format!(
        "{{\"v\":2,\"id\":\"{add_id}\",\"replica\":\"11111111\",\"deps\":[\"{t2}\"],\"actor\":{{\"name\":\"q\"}},\"op\":\"thread_await\",\"target\":\"{t2}\",\"data\":{{\"await_add\":[{handles_json}]}}}}\n"
    );
    j2.add_segment(wide_add.as_bytes(), r_base, "wide");
    for i in 0u64..1_000 {
        let rep_i = rep(&format!("{:08x}", 0x3000_0000u64 + i));
        let id = ev_id(1_700_001_010_000 + i, u128::from(30_000 + i));
        let delta = if i % 2 == 0 {
            ThreadAwaitDelta {
                await_replace: None,
                await_add: vec![],
                await_clear: ClearAwaiting::Clear,
                kind: None,
            }
        } else {
            ThreadAwaitDelta {
                await_replace: Some(vec!["other".to_owned()]),
                await_add: vec![],
                await_clear: ClearAwaiting::Keep,
                kind: None,
            }
        };
        let line = encode_board_event(&BoardEvent {
            id,
            replica: rep_i,
            deps: vec![add_id],
            actor: ActorMeta::named("q"),
            op: BoardOp::ThreadAwait {
                thread_uid: t2,
                delta,
            },
        })
        .unwrap();
        j2.add_segment(&line, rep_i, "clr");
    }
    let p2 = j2.replay();
    assert!(p2.thread(t2).unwrap().awaiting.is_empty());
    assert_eq!(BoardProjection::decode(&p2.encode()).unwrap(), p2);
}

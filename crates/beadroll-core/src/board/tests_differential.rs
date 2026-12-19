use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, VecDeque};

use super::tests::{ev_id, msg_ev, open_ev, rep};
use super::tests_awaiting::ask_ev;
use super::tests_scale::checkpoint_ev;
use super::{
    ActorMeta, AwaitAnswerKind, AwaitOpKind, AwaitOpRecord, AwaitTag, BoardAncestry, BoardEvent,
    BoardJournal, BoardOp, BoardProjection, ClearAwaiting, MessageAwaitDelta, RetractState,
    ThreadAwaiting, ThreadStatus, encode_board_event,
};
use crate::id::EventId;
use crate::state::IdMap;

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }
}

fn naive_strict_past(ancestry: &BoardAncestry) -> BTreeMap<EventId, BTreeSet<EventId>> {
    let mut past = BTreeMap::new();
    for id in ancestry.placed_ids() {
        let mut seen = BTreeSet::new();
        let mut queue = VecDeque::new();
        if let Some(deps) = ancestry.deps_of(id) {
            for &d in deps {
                if seen.insert(d) {
                    queue.push_back(d);
                }
            }
        }
        while let Some(cur) = queue.pop_front() {
            if let Some(deps) = ancestry.deps_of(cur) {
                for &d in deps {
                    if seen.insert(d) {
                        queue.push_back(d);
                    }
                }
            }
        }
        past.insert(id, seen);
    }
    past
}

fn naive_min_id_kahn(
    nodes: &[EventId],
    past: &BTreeMap<EventId, BTreeSet<EventId>>,
) -> Vec<EventId> {
    let mut unique: Vec<EventId> = nodes.to_vec();
    unique.sort_unstable();
    unique.dedup();
    let mut indeg = vec![0usize; unique.len()];
    let mut out = vec![Vec::new(); unique.len()];
    for (i, &u) in unique.iter().enumerate() {
        for (j, &v) in unique.iter().enumerate() {
            if i != j && past.get(&v).is_some_and(|set| set.contains(&u)) {
                out[i].push(j);
                indeg[j] += 1;
            }
        }
    }
    let mut ready = BinaryHeap::new();
    for (i, &deg) in indeg.iter().enumerate() {
        if deg == 0 {
            ready.push(Reverse((unique[i], i)));
        }
    }
    let mut ordered = Vec::with_capacity(unique.len());
    while let Some(Reverse((id, u))) = ready.pop() {
        ordered.push(id);
        for &v in &out[u] {
            indeg[v] -= 1;
            if indeg[v] == 0 {
                ready.push(Reverse((unique[v], v)));
            }
        }
    }
    ordered
}

fn naive_is_global(op: &AwaitOpRecord) -> bool {
    match &op.kind {
        AwaitOpKind::ThreadClose => true,
        AwaitOpKind::MessageAdd { await_clear, .. }
        | AwaitOpKind::ThreadAwait { await_clear, .. } => await_clear.is_clear(),
        AwaitOpKind::ThreadOpen { .. } => false,
    }
}

fn naive_is_replace(op: &AwaitOpRecord) -> bool {
    matches!(
        &op.kind,
        AwaitOpKind::ThreadAwait {
            await_replace: Some(_),
            await_clear: ClearAwaiting::Keep,
            ..
        }
    )
}

fn naive_is_explicit_answer(op: &AwaitOpRecord, handle: &str) -> bool {
    matches!(
        &op.kind,
        AwaitOpKind::MessageAdd {
            await_answer: Some(ans),
            ..
        } if ans.includes_explicit() && op.actor.name == handle
    )
}

fn naive_is_remover_for(op: &AwaitOpRecord, handle: &str) -> bool {
    naive_is_global(op)
        || matches!(
            &op.kind,
            AwaitOpKind::ThreadAwait {
                await_replace: Some(keep),
                await_clear: ClearAwaiting::Keep,
                ..
            } if !keep.iter().any(|h| h == handle)
        )
        || naive_is_explicit_answer(op, handle)
}

fn naive_recompute_awaiting(
    ops: &[AwaitOpRecord],
    retracted: &BTreeSet<EventId>,
    past: &BTreeMap<EventId, BTreeSet<EventId>>,
) -> ThreadAwaiting {
    let live: Vec<&AwaitOpRecord> = ops
        .iter()
        .filter(|op| !retracted.contains(&op.event_id))
        .collect();
    let reaches = |desc: EventId, anc: EventId| past.get(&desc).is_some_and(|s| s.contains(&anc));

    let mut explicit: BTreeMap<String, BTreeMap<EventId, AwaitTag>> = BTreeMap::new();
    let mut auto: BTreeMap<String, BTreeMap<EventId, AwaitTag>> = BTreeMap::new();

    for &op in &live {
        let (handles, origin_msg): (&[String], Option<EventId>) = match &op.kind {
            AwaitOpKind::ThreadOpen { awaiting } => (awaiting, Some(op.event_id)),
            AwaitOpKind::MessageAdd { await_add, .. } => (await_add, Some(op.event_id)),
            AwaitOpKind::ThreadAwait { await_add, .. } => (await_add, None),
            AwaitOpKind::ThreadClose => continue,
        };
        for handle in handles {
            let removers: Vec<&AwaitOpRecord> = live
                .iter()
                .copied()
                .filter(|r| reaches(r.event_id, op.event_id) && naive_is_remover_for(r, handle))
                .collect();
            if removers.is_empty() {
                explicit.entry(handle.clone()).or_default().insert(
                    op.event_id,
                    AwaitTag {
                        by: op.actor.name.clone(),
                        at_ms: op.at_ms,
                        origin_msg,
                    },
                );
                continue;
            }
            for &cand in &removers {
                if !naive_is_explicit_answer(cand, handle) || cand.actor.name == op.actor.name {
                    continue;
                }
                if removers
                    .iter()
                    .any(|other| reaches(cand.event_id, other.event_id))
                {
                    continue;
                }
                let auto_removed = live.iter().any(|k| {
                    reaches(k.event_id, cand.event_id)
                        && (naive_is_global(k)
                            || naive_is_replace(k)
                            || matches!(
                                &k.kind,
                                AwaitOpKind::MessageAdd {
                                    await_answer: Some(ans),
                                    ..
                                } if ans.includes_auto() && k.actor.name == op.actor.name
                            ))
                });
                if !auto_removed {
                    auto.entry(op.actor.name.clone()).or_default().insert(
                        cand.event_id,
                        AwaitTag {
                            by: cand.actor.name.clone(),
                            at_ms: cand.at_ms,
                            origin_msg: Some(cand.event_id),
                        },
                    );
                }
            }
        }
    }

    let to_id_maps = |m: BTreeMap<String, BTreeMap<EventId, AwaitTag>>| {
        m.into_iter()
            .map(|(k, v)| (k, IdMap::from_ascending(v.into_iter().collect()).unwrap()))
            .collect()
    };
    ThreadAwaiting {
        explicit: to_id_maps(explicit),
        auto: to_id_maps(auto),
    }
}

fn random_step_event(
    rng: &mut Rng,
    id: EventId,
    rep_id: crate::id::ReplicaId,
    root: EventId,
    deps: Vec<EventId>,
    msg_ids: &mut Vec<EventId>,
) -> BoardEvent {
    let handles = ["q", "a", "b", "c"];
    let actor = handles[rng.range(handles.len())];
    match rng.range(6) {
        0 => checkpoint_ev(id, rep_id, deps),
        1 => {
            let clear = if rng.range(6) == 0 {
                ClearAwaiting::Clear
            } else {
                ClearAwaiting::Keep
            };
            let (ans, add) = if clear.is_clear() {
                (None, vec![])
            } else {
                let ans = match rng.range(4) {
                    0 => None,
                    1 => Some(AwaitAnswerKind::Explicit),
                    2 => Some(AwaitAnswerKind::Auto),
                    _ => Some(AwaitAnswerKind::Both),
                };
                let add = if rng.range(2) == 0 {
                    vec![handles[rng.range(handles.len())].to_owned()]
                } else {
                    vec![]
                };
                (ans, add)
            };
            msg_ids.push(id);
            msg_ev(
                id,
                (rep_id, actor),
                deps,
                root,
                "reply",
                None,
                MessageAwaitDelta {
                    await_answer: ans,
                    await_add: add,
                    await_clear: clear,
                },
            )
        }
        2 => ask_ev(
            id,
            rep_id,
            deps,
            actor,
            root,
            Some(&[handles[rng.range(handles.len())]]),
            &[],
        ),
        3 => ask_ev(
            id,
            rep_id,
            deps,
            actor,
            root,
            None,
            &[handles[rng.range(handles.len())]],
        ),
        4 => BoardEvent {
            id,
            replica: rep_id,
            deps,
            actor: ActorMeta::named(actor),
            op: BoardOp::ThreadStatus {
                thread_uid: root,
                status: if rng.range(2) == 0 {
                    ThreadStatus::Resolved
                } else {
                    ThreadStatus::Open
                },
                reason: None,
            },
        },
        _ => {
            let target = msg_ids[rng.range(msg_ids.len())];
            let mut rdeps = deps;
            if !rdeps.contains(&target) {
                rdeps.push(target);
            }
            BoardEvent {
                id,
                replica: rep_id,
                deps: rdeps,
                actor: ActorMeta::named(actor),
                op: BoardOp::MessageRetract {
                    message_uid: target,
                    state: if rng.range(2) == 0 {
                        RetractState::Retracted
                    } else {
                        RetractState::Active
                    },
                    reason: None,
                },
            }
        }
    }
}

fn build_seeded_dag(seed: u64) -> BoardJournal {
    let mut rng = Rng(seed ^ 0x9e37_79b9_7f4a_7c15);
    let mut journal = BoardJournal::new();
    let mut all_ids = Vec::new();
    let mut msg_ids = Vec::new();
    let mut seq = 1u128;

    let mut roots = Vec::new();
    for i in 0u64..18 {
        let r = rep(&format!("{:08x}", 0x1000_0000 + i));
        let id = ev_id(1_700_000_000_000 + rng.range(500) as u64, seq);
        seq += 1;
        journal.add_segment(
            &encode_board_event(&checkpoint_ev(id, r, vec![])).unwrap(),
            r,
            "r",
        );
        roots.push(id);
        all_ids.push(id);
    }

    let r0 = rep("20000000");
    let root = ev_id(1_700_000_001_000, seq);
    seq += 1;
    journal.add_segment(
        &encode_board_event(&open_ev(
            root,
            (r0, "q"),
            roots,
            "diff",
            "root",
            "approval",
            &["a", "b"],
        ))
        .unwrap(),
        r0,
        "t",
    );
    all_ids.push(root);
    msg_ids.push(root);

    let mut repeated_deps: Option<Vec<EventId>> = None;
    for step in 0u64..42 {
        let rep_id = rep(&format!("{:08x}", 0x2000_0001 + (rng.range(6) as u64)));
        let id = ev_id(1_700_000_002_000 + rng.range(2000) as u64, seq);
        seq += 1;
        let deps = if step % 7 == 0 && repeated_deps.is_some() {
            repeated_deps.clone().unwrap()
        } else {
            let mut d = vec![root];
            let extra = 1 + rng.range(4);
            for _ in 0..extra {
                d.push(all_ids[rng.range(all_ids.len())]);
            }
            d.sort_unstable();
            d.dedup();
            if d.len() >= 2 && repeated_deps.is_none() {
                repeated_deps = Some(d.clone());
            }
            d
        };
        let ev = random_step_event(&mut rng, id, rep_id, root, deps, &mut msg_ids);
        journal.add_segment(&encode_board_event(&ev).unwrap(), rep_id, "step");
        if step == 20 {
            let alt_rep = rep("20000099");
            let alt = checkpoint_ev(id, alt_rep, vec![root]);
            journal.add_segment(&encode_board_event(&alt).unwrap(), alt_rep, "conflict");
        }
        all_ids.push(id);
    }
    journal
}

#[test]
fn seeded_random_dags_match_naive_reachability_kahn_awaiting_and_snapshot_round_trip() {
    for seed in 1u64..=32 {
        let proj = build_seeded_dag(seed).replay();
        let ancestry = proj.ancestry();
        let past = naive_strict_past(ancestry);
        let ids: Vec<EventId> = ancestry.placed_ids().collect();

        for &desc in &ids {
            for &anc in &ids {
                let expected = past[&desc].contains(&anc);
                assert_eq!(ancestry.reaches(desc, anc), expected, "seed {seed}");
            }
        }
        for thread in proj.threads().values() {
            assert_eq!(
                thread.message_order,
                naive_min_id_kahn(&thread.message_order, &past),
                "poset mismatch seed {seed}"
            );
            let retracted: BTreeSet<EventId> = thread
                .message_order
                .iter()
                .copied()
                .filter(|uid| proj.message(*uid).is_some_and(|m| m.is_retracted()))
                .collect();
            assert_eq!(
                thread.awaiting,
                naive_recompute_awaiting(&thread.await_ops, &retracted, &past),
                "awaiting mismatch seed {seed}"
            );
        }
        assert_eq!(
            BoardProjection::decode(&proj.encode()).unwrap(),
            proj,
            "snapshot mismatch seed {seed}"
        );
    }
}

#[test]
fn paired_replay_matches_independent_full_and_causal_past_projections() {
    let mut journal = build_seeded_dag(7);
    let replica = rep("20000098");
    let missing = ev_id(7, 1);
    let pending = ev_id(7, 2);
    journal.add_segment(b"{\n", replica, "invalid");
    journal.add_segment(
        &encode_board_event(&checkpoint_ev(pending, replica, vec![missing])).unwrap(),
        replica,
        "pending",
    );
    let full = journal.replay();
    let past = naive_strict_past(full.ancestry());
    let placed: Vec<_> = full.ancestry().placed_ids().collect();
    for anchor in placed.iter().copied().chain([missing, pending]) {
        let order: Vec<_> = placed
            .iter()
            .copied()
            .filter(|id| *id == anchor || past.get(&anchor).is_some_and(|deps| deps.contains(id)))
            .collect();
        let (current, historical) = journal.replay_with_anchor(anchor);
        assert_eq!(current, full);
        assert_eq!(
            historical,
            journal.replay_with_order(&order),
            "anchor {anchor}"
        );
        assert_eq!(historical, journal.replay_up_to(anchor));
    }
}

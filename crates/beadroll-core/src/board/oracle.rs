use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, VecDeque};

use super::{
    AwaitOpKind, AwaitOpRecord, AwaitTag, BoardAncestry, BoardProjection, ClearAwaiting,
    ThreadAwaiting,
};
use crate::id::EventId;
use crate::state::IdMap;

/// Compare small projections against explicit transitive closure, Kahn ordering, and OR-set replay.
pub fn assert_projection(proj: &BoardProjection, case: &str) {
    let ancestry = proj.ancestry();
    let past = strict_past(ancestry);
    let ids: Vec<EventId> = ancestry.placed_ids().collect();
    for &desc in &ids {
        assert!(!ancestry.reaches(desc, desc));
        assert!(ancestry.reaches_or_eq(desc, desc));
        for &anc in &ids {
            let expected = past[&desc].contains(&anc);
            assert_eq!(ancestry.reaches(desc, anc), expected, "{case}");
            assert_eq!(
                ancestry.reaches_or_eq(desc, anc),
                desc == anc || expected,
                "{case}"
            );
        }
    }

    let mut in_strict_past = BTreeSet::new();
    for ancestors in past.values() {
        in_strict_past.extend(ancestors.iter().copied());
    }
    let mut expected_frontier: Vec<EventId> = ids
        .iter()
        .copied()
        .filter(|id| !in_strict_past.contains(id))
        .collect();
    expected_frontier.sort_unstable();
    assert_eq!(ancestry.placed_frontier(), expected_frontier.as_slice());

    for thread in proj.threads().values() {
        assert_eq!(
            thread.message_order,
            min_id_kahn(&thread.message_order, &past),
            "{case}"
        );
        assert_antichain(ancestry, &thread.status_heads, "status_heads");
        assert_antichain(ancestry, &thread.kind_heads, "kind_heads");
        let mut retracted = super::choice::mismatched_answers(thread, proj.messages());
        for &uid in &thread.message_order {
            let msg = &proj.messages()[&uid];
            assert_eq!(msg.thread_uid, thread.uid);
            assert_antichain(ancestry, &msg.retract_heads, "retract_heads");
            if msg.is_retracted() {
                retracted.insert(uid);
            }
        }
        assert_awaiting(&thread.awaiting, &thread.await_ops, &retracted, &past, case);
    }
}

pub(super) fn strict_past(ancestry: &BoardAncestry) -> BTreeMap<EventId, BTreeSet<EventId>> {
    let mut past = BTreeMap::new();
    for id in ancestry.placed_ids() {
        let mut seen = BTreeSet::new();
        let mut queue = VecDeque::from([id]);
        while let Some(cur) = queue.pop_front() {
            if let Some(deps) = ancestry.deps_of(cur) {
                for &dep in deps {
                    if seen.insert(dep) {
                        queue.push_back(dep);
                    }
                }
            }
        }
        past.insert(id, seen);
    }
    past
}

fn min_id_kahn(nodes: &[EventId], past: &BTreeMap<EventId, BTreeSet<EventId>>) -> Vec<EventId> {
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

fn is_global_clear(op: &AwaitOpRecord) -> bool {
    match &op.kind {
        AwaitOpKind::ThreadClose => true,
        AwaitOpKind::MessageAdd { await_clear, .. }
        | AwaitOpKind::ThreadAwait { await_clear, .. } => await_clear.is_clear(),
        AwaitOpKind::ThreadOpen { .. } => false,
    }
}

fn is_replace_op(op: &AwaitOpRecord) -> bool {
    matches!(
        &op.kind,
        AwaitOpKind::ThreadAwait {
            await_replace: Some(_),
            await_clear: ClearAwaiting::Keep,
            ..
        }
    )
}

fn is_explicit_answer(op: &AwaitOpRecord, handle: &str) -> bool {
    matches!(
        &op.kind,
        AwaitOpKind::MessageAdd {
            await_answer: Some(ans),
            ..
        } if ans.includes_explicit() && op.actor.name == handle
    )
}

fn is_explicit_remover(op: &AwaitOpRecord, handle: &str) -> bool {
    is_global_clear(op)
        || matches!(
            &op.kind,
            AwaitOpKind::ThreadAwait {
                await_replace: Some(keep),
                await_clear: ClearAwaiting::Keep,
                ..
            } if !keep.iter().any(|h| h == handle)
        )
        || is_explicit_answer(op, handle)
}

fn assert_awaiting(
    actual: &ThreadAwaiting,
    ops: &[AwaitOpRecord],
    retracted: &BTreeSet<EventId>,
    past: &BTreeMap<EventId, BTreeSet<EventId>>,
    case: &str,
) {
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
                .filter(|r| reaches(r.event_id, op.event_id) && is_explicit_remover(r, handle))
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
                if !is_explicit_answer(cand, handle) || cand.actor.name == op.actor.name {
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
                        && (is_global_clear(k)
                            || is_replace_op(k)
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

    for (kind, actual, expected) in [
        ("explicit", &actual.explicit, &explicit),
        ("auto", &actual.auto, &auto),
    ] {
        assert!(
            actual.len() == expected.len()
                && expected.iter().all(|(handle, tags)| {
                    actual.get(handle).is_some_and(|got| got.iter().eq(tags))
                }),
            "{kind} awaiting {case} expected {expected:?}, got {actual:?}"
        );
    }
}

fn assert_antichain<H>(ancestry: &BoardAncestry, heads: &IdMap<H>, label: &str) {
    for (&a, _) in heads {
        assert!(ancestry.contains(a), "{label}: head {a} not placed");
        for (&b, _) in heads {
            if a != b {
                assert!(
                    !ancestry.reaches(a, b),
                    "{label}: {a} dominates {b} in register heads"
                );
            }
        }
    }
}

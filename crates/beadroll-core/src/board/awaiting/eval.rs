use std::collections::{BTreeMap, BTreeSet};

use super::super::ancestry::{BoardAncestry, BoardChainId, StrictPastClock};
use super::index::{AwaitIndex, ExplicitAddGroup, index_live_ops};
use super::{AwaitOpRecord, AwaitTag, ThreadAwaiting};
use crate::id::EventId;
use crate::state::IdMap;

#[derive(Clone, Copy)]
enum RemoverScope {
    Skip,
    Collect,
}

/// Pure closed-form recomputation of a thread's `explicit` and `auto` awaiting maps
/// strictly from `(await_ops, retracted_messages, ancestry)`. Provably invariant across
/// all topological orderings of the DAG.
pub fn recompute_awaiting(
    ops: &[AwaitOpRecord],
    retracted_messages: &BTreeSet<EventId>,
    ancestry: &BoardAncestry,
) -> ThreadAwaiting {
    let index = index_live_ops(ops, retracted_messages, ancestry);
    evaluate_all(&index, ancestry)
}

fn evaluate_all<'a>(index: &AwaitIndex<'a>, ancestry: &BoardAncestry) -> ThreadAwaiting {
    let mut explicit: BTreeMap<String, IdMap<AwaitTag>> = BTreeMap::new();
    let mut auto: BTreeMap<String, IdMap<AwaitTag>> = BTreeMap::new();
    let mut earliest_by_chain: BTreeMap<BoardChainId, (u32, Option<&'a AwaitOpRecord>)> =
        BTreeMap::new();
    let mut min_pos_by_chain: BTreeMap<BoardChainId, u32> = BTreeMap::new();
    let mut group_global: Vec<(BoardChainId, u32)> = Vec::new();
    let mut group_replace_k0: Vec<(BoardChainId, usize, usize)> = Vec::new();

    for group in &index.explicit_add_groups {
        let Some(add_node) = ancestry.get(group.event_id) else {
            continue;
        };
        let globally_removed = index.global_past.reaches_node(add_node);
        let any_replace_reaches = index.replace_past.reaches_node(add_node);

        let any_handle_may_emit_auto = group
            .handles
            .iter()
            .any(|h| h.as_str() != group.by && index.has_surviving_answer.contains(h.as_str()));
        let any_handle_kept = any_replace_reaches
            && group
                .handles
                .iter()
                .any(|h| index.replace_kept.contains_key(h.as_str()));
        if !any_handle_may_emit_auto
            && (globally_removed || (any_replace_reaches && !any_handle_kept))
        {
            continue;
        }

        let global_scope = if globally_removed {
            RemoverScope::Collect
        } else {
            RemoverScope::Skip
        };
        let replace_scope = if any_replace_reaches && (any_handle_may_emit_auto || any_handle_kept)
        {
            RemoverScope::Collect
        } else {
            RemoverScope::Skip
        };
        collect_group_removers(
            group.event_id,
            global_scope,
            replace_scope,
            index,
            ancestry,
            &mut group_global,
            &mut group_replace_k0,
        );

        let requester_auto_past = index.auto_answer_past.get(group.by);
        for handle in group.handles {
            let handle_str = handle.as_str();
            let may_emit_auto =
                handle_str != group.by && index.has_surviving_answer.contains(handle_str);
            if !may_emit_auto {
                let removed = globally_removed
                    || is_removed_by_replace(handle_str, &group_replace_k0, index)
                    || index
                        .explicit_answer_past
                        .get(handle_str)
                        .is_some_and(|past| past.reaches_node(add_node));
                if !removed {
                    insert_explicit_tag(&mut explicit, handle, group);
                }
                continue;
            }
            collect_handle_earliest(
                group.event_id,
                handle_str,
                &group_global,
                &group_replace_k0,
                index,
                ancestry,
                &mut earliest_by_chain,
            );
            if earliest_by_chain.is_empty() {
                insert_explicit_tag(&mut explicit, handle, group);
                continue;
            }
            emit_surviving_auto(
                group,
                &earliest_by_chain,
                &mut min_pos_by_chain,
                &index.global_or_replace_past,
                requester_auto_past,
                ancestry,
                &mut auto,
            );
        }
    }

    ThreadAwaiting { explicit, auto }
}

fn insert_explicit_tag(
    explicit: &mut BTreeMap<String, IdMap<AwaitTag>>,
    handle: &str,
    group: &ExplicitAddGroup<'_>,
) {
    explicit.entry(handle.to_owned()).or_default().insert(
        group.event_id,
        AwaitTag {
            by: group.by.to_owned(),
            at_ms: group.at_ms,
            origin_msg: group.origin_msg,
        },
    );
}

fn collect_group_removers(
    add_event: EventId,
    global_scope: RemoverScope,
    replace_scope: RemoverScope,
    index: &AwaitIndex<'_>,
    ancestry: &BoardAncestry,
    group_global: &mut Vec<(BoardChainId, u32)>,
    group_replace_k0: &mut Vec<(BoardChainId, usize, usize)>,
) {
    group_global.clear();
    if matches!(global_scope, RemoverScope::Collect) {
        for (&chain, list) in &index.global_by_chain {
            let k = list.partition_point(|&(_, id)| !ancestry.reaches(id, add_event));
            if let Some(&(pos, _)) = list.get(k) {
                group_global.push((chain, pos));
            }
        }
    }
    group_replace_k0.clear();
    if matches!(replace_scope, RemoverScope::Collect) {
        for (&chain, list) in &index.replace_by_chain {
            let k0 = list.partition_point(|&(_, (id, _))| !ancestry.reaches(id, add_event));
            if k0 < list.len() {
                group_replace_k0.push((chain, k0, list.len()));
            }
        }
    }
}

fn is_removed_by_replace(
    handle: &str,
    group_replace_k0: &[(BoardChainId, usize, usize)],
    index: &AwaitIndex<'_>,
) -> bool {
    if group_replace_k0.is_empty() {
        return false;
    }
    let Some(kept_map) = index.replace_kept.get(handle) else {
        return true;
    };
    if kept_map.len() < group_replace_k0.len() {
        return true;
    }
    group_replace_k0.iter().any(|&(chain, k0, list_len)| {
        first_unkept_index(k0, list_len, kept_map.get(&chain)).is_some()
    })
}

fn collect_handle_earliest<'a>(
    add_event: EventId,
    handle: &str,
    group_global: &[(BoardChainId, u32)],
    group_replace_k0: &[(BoardChainId, usize, usize)],
    index: &AwaitIndex<'a>,
    ancestry: &BoardAncestry,
    out: &mut BTreeMap<BoardChainId, (u32, Option<&'a AwaitOpRecord>)>,
) {
    out.clear();
    for &(chain, pos) in group_global {
        record_earliest_remover(out, chain, pos, None);
    }
    if !group_replace_k0.is_empty() {
        let kept_for_handle = index.replace_kept.get(handle);
        for &(chain, k0, list_len) in group_replace_k0 {
            if let Some(idx) =
                first_unkept_index(k0, list_len, kept_for_handle.and_then(|m| m.get(&chain)))
                && let Some(list) = index.replace_by_chain.get(&chain)
                && let Some(&(pos, _)) = list.get(idx)
            {
                record_earliest_remover(out, chain, pos, None);
            }
        }
    }
    if let Some(by_chain) = index.explicit_answers.get(handle) {
        for (&chain, list) in by_chain {
            let k = list.partition_point(|&(_, op)| !ancestry.reaches(op.event_id, add_event));
            if let Some(&(pos, op)) = list.get(k) {
                record_earliest_remover(out, chain, pos, Some(op));
            }
        }
    }
}

fn emit_surviving_auto(
    group: &ExplicitAddGroup<'_>,
    earliest_by_chain: &BTreeMap<BoardChainId, (u32, Option<&AwaitOpRecord>)>,
    min_pos_by_chain: &mut BTreeMap<BoardChainId, u32>,
    global_or_replace_past: &StrictPastClock,
    requester_auto_past: Option<&StrictPastClock>,
    ancestry: &BoardAncestry,
    auto: &mut BTreeMap<String, IdMap<AwaitTag>>,
) {
    min_pos_by_chain.clear();
    for (&chain, &(pos, _)) in earliest_by_chain {
        min_pos_by_chain.insert(chain, pos);
    }
    for (&chain, &(pos, maybe_ans)) in earliest_by_chain {
        let Some(ans_op) = maybe_ans else {
            continue;
        };
        if group.by == ans_op.actor.name
            || global_or_replace_past.reaches_chain_pos(chain, pos)
            || requester_auto_past.is_some_and(|past| past.reaches_chain_pos(chain, pos))
        {
            continue;
        }
        if !ancestry.reaches_any_chain_pos(ans_op.event_id, min_pos_by_chain) {
            auto.entry(group.by.to_owned()).or_default().insert(
                ans_op.event_id,
                AwaitTag {
                    by: ans_op.actor.name.clone(),
                    at_ms: ans_op.at_ms,
                    origin_msg: Some(ans_op.event_id),
                },
            );
        }
    }
}

fn record_earliest_remover<'a>(
    out: &mut BTreeMap<BoardChainId, (u32, Option<&'a AwaitOpRecord>)>,
    chain: BoardChainId,
    pos: u32,
    ans: Option<&'a AwaitOpRecord>,
) {
    out.entry(chain)
        .and_modify(|slot| {
            if pos < slot.0 || (pos == slot.0 && ans.is_some()) {
                *slot = (pos, ans);
            }
        })
        .or_insert((pos, ans));
}

fn first_unkept_index(k0: usize, list_len: usize, kept: Option<&Vec<usize>>) -> Option<usize> {
    if k0 >= list_len {
        return None;
    }
    let Some(ks) = kept else {
        return Some(k0);
    };
    let p = ks.partition_point(|&idx| idx < k0);
    let tail = ks.get(p..).unwrap_or_default();
    let (mut lo, mut hi) = (0usize, tail.len());
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if tail[mid] == k0 + mid {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    let candidate = k0 + lo;
    (candidate < list_len).then_some(candidate)
}

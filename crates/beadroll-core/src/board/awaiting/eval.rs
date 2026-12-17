use std::collections::{BTreeMap, BTreeSet};

use super::super::ancestry::{BoardAncestry, BoardChainId, BoardSetId, StrictPastClock};
use super::index::{AwaitIndex, ExplicitAddGroup, index_live_ops};
use super::{AwaitOpRecord, AwaitTag, ThreadAwaiting};
use crate::id::EventId;
use crate::state::IdMap;

#[derive(Clone, Copy)]
enum RemoverScope {
    Skip,
    Collect,
}

const MINIMAL_CACHE_ENTRY_CAP: usize = 65_536;

type TagAccumulator = BTreeMap<String, BTreeMap<EventId, AwaitTag>>;
type MinimalCacheKey<'a> = (&'a str, Box<[(BoardChainId, u32)]>);

struct AutoSink<'a> {
    auto_acc: TagAccumulator,
    emitted_counts: BTreeMap<(&'a str, &'a str), usize>,
    auto_cleared: BTreeMap<(&'a str, &'a str), BTreeSet<EventId>>,
    min_pos_by_chain: BTreeMap<BoardChainId, u32>,
    base_reaches_memo: BTreeMap<(BoardSetId, usize), bool>,
    minimal_cache: BTreeMap<MinimalCacheKey<'a>, Box<[&'a AwaitOpRecord]>>,
    minimal_cache_entries: usize,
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
    let mut explicit_acc: TagAccumulator = BTreeMap::new();
    let mut sink = AutoSink {
        auto_acc: BTreeMap::new(),
        emitted_counts: BTreeMap::new(),
        auto_cleared: BTreeMap::new(),
        min_pos_by_chain: BTreeMap::new(),
        base_reaches_memo: BTreeMap::new(),
        minimal_cache: BTreeMap::new(),
        minimal_cache_entries: 0,
    };
    let mut earliest_by_chain: BTreeMap<BoardChainId, (u32, Option<&'a AwaitOpRecord>)> =
        BTreeMap::new();
    let mut group_global: Vec<(BoardChainId, u32)> = Vec::new();
    let mut group_replace_k0: Vec<(BoardChainId, usize, usize)> = Vec::new();

    for group in &index.explicit_add_groups {
        let Some(add_node) = ancestry.get(group.event_id) else {
            continue;
        };
        let globally_removed = index.global_past.reaches_node(ancestry, add_node);
        let any_replace_reaches = index.replace_past.reaches_node(ancestry, add_node);

        let any_handle_may_emit_auto = group
            .handles
            .iter()
            .any(|h| handle_may_emit_new_auto(group.by, h.as_str(), index, &sink));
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
            let may_emit_auto = handle_may_emit_new_auto(group.by, handle_str, index, &sink);
            if !may_emit_auto {
                let removed = globally_removed
                    || is_removed_by_replace(handle_str, &group_replace_k0, index)
                    || index
                        .explicit_answer_past
                        .get(handle_str)
                        .is_some_and(|past| past.reaches_node(ancestry, add_node));
                if !removed {
                    insert_explicit_tag(&mut explicit_acc, handle_str, group);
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
                insert_explicit_tag(&mut explicit_acc, handle_str, group);
                continue;
            }
            emit_surviving_auto(
                group,
                handle_str,
                &earliest_by_chain,
                index,
                requester_auto_past,
                ancestry,
                &mut sink,
            );
        }
    }

    ThreadAwaiting {
        explicit: finalize_tag_map(explicit_acc),
        auto: finalize_tag_map(sink.auto_acc),
    }
}

fn handle_may_emit_new_auto<'a>(
    requester: &'a str,
    handle: &'a str,
    index: &AwaitIndex<'a>,
    sink: &AutoSink<'a>,
) -> bool {
    if requester == handle {
        return false;
    }
    let Some(&surviving) = index.surviving_answer_count.get(handle) else {
        return false;
    };
    let emitted = sink
        .emitted_counts
        .get(&(requester, handle))
        .copied()
        .unwrap_or(0);
    let cleared = sink
        .auto_cleared
        .get(&(requester, handle))
        .map_or(0, BTreeSet::len);
    emitted + cleared < surviving
}

fn finalize_tag_map(acc: TagAccumulator) -> BTreeMap<String, IdMap<AwaitTag>> {
    acc.into_iter()
        .filter_map(|(handle, tags)| {
            let entries: Vec<(EventId, AwaitTag)> = tags.into_iter().collect();
            (!entries.is_empty()).then(|| {
                let map = IdMap::from_ascending(entries).unwrap_or_default();
                (handle, map)
            })
        })
        .collect()
}

fn insert_explicit_tag(explicit: &mut TagAccumulator, handle: &str, group: &ExplicitAddGroup<'_>) {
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
    let Some(kept) = index.replace_kept.get(handle) else {
        return true;
    };
    if kept.full_chains.len() == index.replace_by_chain.len() {
        return false;
    }
    if kept.total_kept_chains() < group_replace_k0.len() {
        return true;
    }
    group_replace_k0.iter().any(|&(chain, k0, list_len)| {
        !kept.full_chains.contains(&chain)
            && first_unkept_index(k0, list_len, kept.partial_chains.get(&chain)).is_some()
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
        if kept_for_handle.is_none_or(|k| k.full_chains.len() < index.replace_by_chain.len()) {
            for &(chain, k0, list_len) in group_replace_k0 {
                if kept_for_handle.is_some_and(|k| k.full_chains.contains(&chain)) {
                    continue;
                }
                let partial = kept_for_handle.and_then(|k| k.partial_chains.get(&chain));
                if let Some(idx) = first_unkept_index(k0, list_len, partial)
                    && let Some(list) = index.replace_by_chain.get(&chain)
                    && let Some(&(pos, _)) = list.get(idx)
                {
                    record_earliest_remover(out, chain, pos, None);
                }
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

fn emit_surviving_auto<'a>(
    group: &ExplicitAddGroup<'a>,
    handle: &'a str,
    earliest_by_chain: &BTreeMap<BoardChainId, (u32, Option<&'a AwaitOpRecord>)>,
    index: &AwaitIndex<'a>,
    requester_auto_past: Option<&StrictPastClock>,
    ancestry: &BoardAncestry,
    sink: &mut AutoSink<'a>,
) {
    let key: Box<[(BoardChainId, u32)]> = earliest_by_chain
        .iter()
        .map(|(&chain, &(pos, _))| (chain, pos))
        .collect();
    let minimal: Box<[&'a AwaitOpRecord]> =
        if let Some(cached) = sink.minimal_cache.get(&(handle, key.clone())) {
            cached.clone()
        } else {
            let computed = compute_minimal_answers(earliest_by_chain, index, ancestry, sink);
            if sink.minimal_cache_entries + key.len() <= MINIMAL_CACHE_ENTRY_CAP {
                sink.minimal_cache_entries += key.len();
                sink.minimal_cache.insert((handle, key), computed.clone());
            }
            computed
        };

    for &ans_op in &minimal {
        if group.by == ans_op.actor.name
            || sink
                .auto_acc
                .get(group.by)
                .is_some_and(|tags| tags.contains_key(&ans_op.event_id))
        {
            continue;
        }
        let Some(desc) = ancestry.get(ans_op.event_id) else {
            continue;
        };
        if requester_auto_past.is_some_and(|past| past.reaches_node(ancestry, desc)) {
            sink.auto_cleared
                .entry((group.by, handle))
                .or_default()
                .insert(ans_op.event_id);
            continue;
        }
        let inserted = sink
            .auto_acc
            .entry(group.by.to_owned())
            .or_default()
            .insert(
                ans_op.event_id,
                AwaitTag {
                    by: ans_op.actor.name.clone(),
                    at_ms: ans_op.at_ms,
                    origin_msg: Some(ans_op.event_id),
                },
            )
            .is_none();
        if inserted {
            *sink.emitted_counts.entry((group.by, handle)).or_insert(0) += 1;
        }
    }
}

fn compute_minimal_answers<'a>(
    earliest_by_chain: &BTreeMap<BoardChainId, (u32, Option<&'a AwaitOpRecord>)>,
    index: &AwaitIndex<'a>,
    ancestry: &BoardAncestry,
    sink: &mut AutoSink<'a>,
) -> Box<[&'a AwaitOpRecord]> {
    sink.min_pos_by_chain.clear();
    sink.base_reaches_memo.clear();
    let mut blockers: Vec<(BoardChainId, u32)> = Vec::new();
    let mut candidates: Vec<(BoardChainId, u32, &'a AwaitOpRecord)> = Vec::new();
    for (&chain, &(pos, maybe_ans)) in earliest_by_chain {
        sink.min_pos_by_chain.insert(chain, pos);
        match maybe_ans {
            Some(ans_op)
                if !index
                    .global_or_replace_past
                    .reaches_chain_pos(ancestry, chain, pos) =>
            {
                candidates.push((chain, pos, ans_op));
            }
            _ => blockers.push((chain, pos)),
        }
    }
    let check_blockers_first =
        !blockers.is_empty() && blockers.len() * 4 < sink.min_pos_by_chain.len();
    let mut out = Vec::new();
    for (_, _, ans_op) in candidates {
        let Some(desc) = ancestry.get(ans_op.event_id) else {
            continue;
        };
        let view = ancestry.clock_view(desc);
        if check_blockers_first
            && blockers.iter().any(|&(c, p)| {
                if desc.chain == c {
                    desc.pos > p
                } else {
                    view.reached(c).is_some_and(|seen| seen >= p)
                }
            })
        {
            continue;
        }
        let dominated = sink
            .min_pos_by_chain
            .get(&desc.chain)
            .is_some_and(|&min_pos| desc.pos > min_pos)
            || view.patch_entries().any(|(c, seen)| {
                sink.min_pos_by_chain
                    .get(&c)
                    .is_some_and(|&min_pos| seen >= min_pos)
            })
            || *sink
                .base_reaches_memo
                .entry((desc.clock_set, desc.clock_start))
                .or_insert_with(|| {
                    ancestry.base_reaches_any_chain_pos(view.base, &sink.min_pos_by_chain)
                });
        if !dominated {
            out.push(ans_op);
        }
    }
    out.into_boxed_slice()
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

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use super::super::ancestry::{BoardAncestry, BoardChainId, BoardSetId, StrictPastClock};
use super::index::{
    AwaitIndex, AwaitScope, ExplicitAddGroup, first_unkept_index, index_ops, is_removed_by_replace,
};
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
type HandleMinimalCache<'a> = BTreeMap<Box<[(BoardChainId, u32)]>, Rc<[&'a AwaitOpRecord]>>;

struct AutoSink<'a> {
    auto_acc: TagAccumulator,
    emitted_counts: BTreeMap<&'a str, usize>,
    auto_cleared: BTreeMap<&'a str, BTreeSet<EventId>>,
    removers_key: Vec<(BoardChainId, u32)>,
    min_pos_by_chain: BTreeMap<BoardChainId, u32>,
    base_reaches_memo: BTreeMap<(BoardSetId, usize), bool>,
    minimal_cache: BTreeMap<&'a str, HandleMinimalCache<'a>>,
    minimal_cache_entries: usize,
    deferred_explicit: BTreeMap<&'a str, Vec<usize>>,
}

struct GroupScratch<'a> {
    earliest_by_chain: BTreeMap<BoardChainId, (u32, Option<&'a AwaitOpRecord>)>,
    group_global: Vec<(BoardChainId, u32)>,
    group_replace_k0: Vec<(BoardChainId, usize, usize)>,
}

/// Pure closed-form recomputation of a thread's `explicit` and `auto` awaiting maps
/// strictly from the operations, exclusions and ancestry. Provably invariant across
/// all topological orderings of the DAG.
pub fn recompute_awaiting(
    ops: &[AwaitOpRecord],
    excluded: &BTreeSet<EventId>,
    ancestry: &BoardAncestry,
) -> ThreadAwaiting {
    let index = index_ops(ops, excluded, ancestry, AwaitScope::Current);
    evaluate_all(&index, ancestry)
}

pub(super) fn evaluate_all<'a>(index: &AwaitIndex<'a>, ancestry: &BoardAncestry) -> ThreadAwaiting {
    let mut explicit_acc: TagAccumulator = BTreeMap::new();
    let mut sink = AutoSink {
        auto_acc: BTreeMap::new(),
        emitted_counts: BTreeMap::new(),
        auto_cleared: BTreeMap::new(),
        removers_key: Vec::new(),
        min_pos_by_chain: BTreeMap::new(),
        base_reaches_memo: BTreeMap::new(),
        minimal_cache: BTreeMap::new(),
        minimal_cache_entries: 0,
        deferred_explicit: BTreeMap::new(),
    };
    let mut scratch = GroupScratch {
        earliest_by_chain: BTreeMap::new(),
        group_global: Vec::new(),
        group_replace_k0: Vec::new(),
    };

    // Group additions by requester so per-requester discharge tracking and auto-answer
    // coverage clocks are discarded immediately between requesters.
    let mut by_requester: BTreeMap<&'a str, Vec<usize>> = BTreeMap::new();
    for (idx, group) in index.explicit_add_groups.iter().enumerate() {
        by_requester.entry(group.by).or_default().push(idx);
    }

    for (requester, group_indices) in by_requester {
        sink.emitted_counts.clear();
        sink.auto_cleared.clear();
        let requester_auto_past = index
            .auto_answer_tips
            .get(requester)
            .map(|tips| ancestry.strict_past_clock(tips.iter().copied()));
        for group_idx in group_indices {
            evaluate_group(
                group_idx,
                index,
                requester_auto_past.as_ref(),
                ancestry,
                &mut explicit_acc,
                &mut scratch,
                &mut sink,
            );
        }
    }

    // Resolve >8-chain explicit-answer survival checks batched by handle so each handle's
    // strict-past clock is constructed at most once and dropped immediately afterward.
    for (handle, group_indices) in sink.deferred_explicit {
        let Some(by_chain) = index.explicit_answers.get(handle) else {
            continue;
        };
        let clock = ancestry.strict_past_clock(
            by_chain
                .values()
                .filter_map(|list| list.last().map(|&(_, op)| op.event_id)),
        );
        for group_idx in group_indices {
            let group = &index.explicit_add_groups[group_idx];
            if let Some(add_node) = ancestry.get(group.event_id)
                && !clock.reaches_node(ancestry, add_node)
            {
                insert_explicit_tag(&mut explicit_acc, handle, group);
            }
        }
    }

    ThreadAwaiting {
        explicit: finalize_tag_map(explicit_acc),
        auto: finalize_tag_map(sink.auto_acc),
    }
}

fn evaluate_group<'a>(
    group_idx: usize,
    index: &AwaitIndex<'a>,
    requester_auto_past: Option<&StrictPastClock>,
    ancestry: &BoardAncestry,
    explicit_acc: &mut TagAccumulator,
    scratch: &mut GroupScratch<'a>,
    sink: &mut AutoSink<'a>,
) {
    let group = &index.explicit_add_groups[group_idx];
    let Some(add_node) = ancestry.get(group.event_id) else {
        return;
    };
    let globally_removed = index.global_past.reaches_node(ancestry, add_node);
    let any_replace_reaches = index.replace_past.reaches_node(ancestry, add_node);

    let any_handle_may_emit_auto = group
        .handles
        .iter()
        .any(|h| handle_may_emit_new_auto(group.by, h.as_str(), index, sink));
    let any_handle_kept = any_replace_reaches
        && group
            .handles
            .iter()
            .any(|h| index.replace_kept.contains_key(h.as_str()));
    if !any_handle_may_emit_auto && (globally_removed || (any_replace_reaches && !any_handle_kept))
    {
        return;
    }

    let global_scope = if globally_removed {
        RemoverScope::Collect
    } else {
        RemoverScope::Skip
    };
    let replace_scope = if any_replace_reaches && (any_handle_may_emit_auto || any_handle_kept) {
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
        &mut scratch.group_global,
        &mut scratch.group_replace_k0,
    );

    for handle in group.handles {
        let handle_str = handle.as_str();
        let may_emit_auto = handle_may_emit_new_auto(group.by, handle_str, index, sink);
        if !may_emit_auto {
            if globally_removed
                || is_removed_by_replace(handle_str, &scratch.group_replace_k0, index)
            {
                continue;
            }
            match index.explicit_answers.get(handle_str) {
                None => insert_explicit_tag(explicit_acc, handle_str, group),
                Some(by_chain) if by_chain.len() <= 8 => {
                    let answered = by_chain.values().any(|list| {
                        list.last()
                            .is_some_and(|&(_, op)| ancestry.reaches(op.event_id, group.event_id))
                    });
                    if !answered {
                        insert_explicit_tag(explicit_acc, handle_str, group);
                    }
                }
                Some(_) => {
                    sink.deferred_explicit
                        .entry(handle_str)
                        .or_default()
                        .push(group_idx);
                }
            }
            continue;
        }
        collect_handle_earliest(
            group.event_id,
            handle_str,
            &scratch.group_global,
            &scratch.group_replace_k0,
            index,
            ancestry,
            &mut scratch.earliest_by_chain,
        );
        if scratch.earliest_by_chain.is_empty() {
            insert_explicit_tag(explicit_acc, handle_str, group);
            continue;
        }
        emit_surviving_auto(
            group,
            handle_str,
            &scratch.earliest_by_chain,
            index,
            requester_auto_past,
            ancestry,
            sink,
        );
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
    let emitted = sink.emitted_counts.get(handle).copied().unwrap_or(0);
    let cleared = sink.auto_cleared.get(handle).map_or(0, BTreeSet::len);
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
    sink.removers_key.clear();
    sink.removers_key.extend(
        earliest_by_chain
            .iter()
            .map(|(&chain, &(pos, _))| (chain, pos)),
    );
    let minimal: Rc<[&'a AwaitOpRecord]> = if let Some(cached) = sink
        .minimal_cache
        .get(handle)
        .and_then(|by_removers| by_removers.get(sink.removers_key.as_slice()))
    {
        Rc::clone(cached)
    } else {
        let computed = compute_minimal_answers(earliest_by_chain, index, ancestry, sink);
        if sink.minimal_cache_entries + sink.removers_key.len() <= MINIMAL_CACHE_ENTRY_CAP {
            sink.minimal_cache_entries += sink.removers_key.len();
            let owned_key: Box<[(BoardChainId, u32)]> = sink.removers_key.as_slice().into();
            sink.minimal_cache
                .entry(handle)
                .or_default()
                .insert(owned_key, Rc::clone(&computed));
        }
        computed
    };

    for &ans_op in minimal.iter() {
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
                .entry(handle)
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
            *sink.emitted_counts.entry(handle).or_insert(0) += 1;
        }
    }
}

fn compute_minimal_answers<'a>(
    earliest_by_chain: &BTreeMap<BoardChainId, (u32, Option<&'a AwaitOpRecord>)>,
    index: &AwaitIndex<'a>,
    ancestry: &BoardAncestry,
    sink: &mut AutoSink<'a>,
) -> Rc<[&'a AwaitOpRecord]> {
    sink.min_pos_by_chain.clear();
    sink.base_reaches_memo.clear();
    let mut blockers: Vec<(BoardChainId, u32)> = Vec::new();
    let mut candidates: Vec<&'a AwaitOpRecord> = Vec::new();
    for (&chain, &(pos, maybe_ans)) in earliest_by_chain {
        sink.min_pos_by_chain.insert(chain, pos);
        match maybe_ans {
            Some(ans_op)
                if !index
                    .global_or_replace_past
                    .reaches_chain_pos(ancestry, chain, pos) =>
            {
                candidates.push(ans_op);
            }
            _ => blockers.push((chain, pos)),
        }
    }
    let mut out = Vec::new();
    for ans_op in candidates {
        let Some(desc) = ancestry.get(ans_op.event_id) else {
            continue;
        };
        let view = ancestry.clock_view(desc);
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
                    if !blockers.is_empty()
                        && blockers.len() < view.base.len().min(sink.min_pos_by_chain.len())
                        && blockers
                            .iter()
                            .any(|&(c, p)| view.base.reached(c).is_some_and(|seen| seen >= p))
                    {
                        return true;
                    }
                    ancestry.base_reaches_any_chain_pos(view.base, &sink.min_pos_by_chain)
                });
        if !dominated {
            out.push(ans_op);
        }
    }
    Rc::from(out)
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

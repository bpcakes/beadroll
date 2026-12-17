use std::collections::{BTreeMap, BTreeSet};

use super::super::ancestry::{BoardAncestry, BoardChainId};
use super::{AwaitOpKind, AwaitOpRecord, AwaitTag, ThreadAwaiting};
use crate::id::EventId;
use crate::state::IdMap;

struct ExplicitAddition<'a> {
    handle: &'a str,
    event_id: EventId,
    by: &'a str,
    at_ms: u64,
    origin_msg: Option<EventId>,
}

type ChainList<T> = BTreeMap<BoardChainId, Vec<(u32, T)>>;
type GeneratedAuto<'a> = BTreeMap<&'a str, BTreeMap<EventId, AwaitTag>>;

struct AwaitIndex<'a> {
    global_by_chain: ChainList<EventId>,
    replace_by_chain: ChainList<(EventId, &'a [String])>,
    replace_kept: BTreeMap<&'a str, BTreeMap<BoardChainId, Vec<usize>>>,
    explicit_answers: BTreeMap<&'a str, ChainList<&'a AwaitOpRecord>>,
    global_or_replace_tips: Vec<EventId>,
    auto_answer_tips: BTreeMap<&'a str, Vec<EventId>>,
    explicit_adds: Vec<ExplicitAddition<'a>>,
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
    let (explicit, generated_auto) = evaluate_explicit(&index, ancestry);
    let auto = filter_surviving_auto(generated_auto, &index, ancestry);
    ThreadAwaiting { explicit, auto }
}

fn index_live_ops<'a>(
    ops: &'a [AwaitOpRecord],
    retracted_messages: &BTreeSet<EventId>,
    ancestry: &BoardAncestry,
) -> AwaitIndex<'a> {
    let mut global_by_chain: ChainList<EventId> = BTreeMap::new();
    let mut replace_by_chain: ChainList<(EventId, &'a [String])> = BTreeMap::new();
    let mut explicit_answers: BTreeMap<&'a str, ChainList<&'a AwaitOpRecord>> = BTreeMap::new();
    let mut auto_answers: BTreeMap<&'a str, BTreeMap<BoardChainId, (u32, EventId)>> =
        BTreeMap::new();
    let mut explicit_adds: Vec<ExplicitAddition<'a>> = Vec::new();

    for op in ops {
        if retracted_messages.contains(&op.event_id) {
            continue;
        }
        let Some(node) = ancestry.get(op.event_id) else {
            continue;
        };
        let (chain, pos) = (node.chain, node.pos);
        match &op.kind {
            AwaitOpKind::ThreadOpen { awaiting } => {
                push_explicit_adds(&mut explicit_adds, awaiting, op, Some(op.event_id));
            }
            AwaitOpKind::MessageAdd {
                await_answer,
                await_add,
                await_clear,
            } => {
                if await_clear.is_clear() {
                    global_by_chain
                        .entry(chain)
                        .or_default()
                        .push((pos, op.event_id));
                }
                if let Some(answer) = await_answer {
                    if answer.includes_explicit() {
                        explicit_answers
                            .entry(op.actor.name.as_str())
                            .or_default()
                            .entry(chain)
                            .or_default()
                            .push((pos, op));
                    }
                    if answer.includes_auto() {
                        record_chain_tip(
                            auto_answers.entry(op.actor.name.as_str()).or_default(),
                            chain,
                            pos,
                            op.event_id,
                        );
                    }
                }
                push_explicit_adds(&mut explicit_adds, await_add, op, Some(op.event_id));
            }
            AwaitOpKind::ThreadAwait {
                await_replace,
                await_add,
                await_clear,
                kind: _,
            } => {
                if await_clear.is_clear() {
                    global_by_chain
                        .entry(chain)
                        .or_default()
                        .push((pos, op.event_id));
                } else if let Some(keep) = await_replace {
                    replace_by_chain
                        .entry(chain)
                        .or_default()
                        .push((pos, (op.event_id, keep.as_slice())));
                }
                push_explicit_adds(&mut explicit_adds, await_add, op, None);
            }
            AwaitOpKind::ThreadClose => {
                global_by_chain
                    .entry(chain)
                    .or_default()
                    .push((pos, op.event_id));
            }
        }
    }

    finalize_await_index(
        global_by_chain,
        replace_by_chain,
        explicit_answers,
        auto_answers,
        explicit_adds,
    )
}

fn finalize_await_index<'a>(
    mut global_by_chain: ChainList<EventId>,
    mut replace_by_chain: ChainList<(EventId, &'a [String])>,
    mut explicit_answers: BTreeMap<&'a str, ChainList<&'a AwaitOpRecord>>,
    auto_answers: BTreeMap<&'a str, BTreeMap<BoardChainId, (u32, EventId)>>,
    explicit_adds: Vec<ExplicitAddition<'a>>,
) -> AwaitIndex<'a> {
    let mut global_or_replace_map: BTreeMap<BoardChainId, (u32, EventId)> = BTreeMap::new();
    for (&chain, list) in &mut global_by_chain {
        list.sort_unstable_by_key(|&(pos, _)| pos);
        if let Some(&(pos, id)) = list.last() {
            record_chain_tip(&mut global_or_replace_map, chain, pos, id);
        }
    }

    let mut replace_kept: BTreeMap<&'a str, BTreeMap<BoardChainId, Vec<usize>>> = BTreeMap::new();
    for (&chain, list) in &mut replace_by_chain {
        list.sort_unstable_by_key(|&(pos, _)| pos);
        if let Some(&(pos, (id, _))) = list.last() {
            record_chain_tip(&mut global_or_replace_map, chain, pos, id);
        }
        for (idx, &(_, (_, keep))) in list.iter().enumerate() {
            for handle in keep {
                replace_kept
                    .entry(handle.as_str())
                    .or_default()
                    .entry(chain)
                    .or_default()
                    .push(idx);
            }
        }
    }

    for by_chain in explicit_answers.values_mut() {
        for list in by_chain.values_mut() {
            list.sort_unstable_by_key(|&(pos, _)| pos);
        }
    }

    let global_or_replace_tips = global_or_replace_map
        .into_values()
        .map(|(_, id)| id)
        .collect();
    let auto_answer_tips = auto_answers
        .into_iter()
        .map(|(handle, tips)| (handle, tips.into_values().map(|(_, id)| id).collect()))
        .collect();

    AwaitIndex {
        global_by_chain,
        replace_by_chain,
        replace_kept,
        explicit_answers,
        global_or_replace_tips,
        auto_answer_tips,
        explicit_adds,
    }
}

fn record_chain_tip(
    tips: &mut BTreeMap<BoardChainId, (u32, EventId)>,
    chain: BoardChainId,
    pos: u32,
    id: EventId,
) {
    tips.entry(chain)
        .and_modify(|slot| {
            if pos > slot.0 {
                *slot = (pos, id);
            }
        })
        .or_insert((pos, id));
}

fn push_explicit_adds<'a>(
    out: &mut Vec<ExplicitAddition<'a>>,
    handles: &'a [String],
    op: &'a AwaitOpRecord,
    origin_msg: Option<EventId>,
) {
    for handle in handles {
        out.push(ExplicitAddition {
            handle,
            event_id: op.event_id,
            by: op.actor.name.as_str(),
            at_ms: op.at_ms,
            origin_msg,
        });
    }
}

fn evaluate_explicit<'a>(
    index: &AwaitIndex<'a>,
    ancestry: &BoardAncestry,
) -> (BTreeMap<String, IdMap<AwaitTag>>, GeneratedAuto<'a>) {
    let mut explicit: BTreeMap<String, IdMap<AwaitTag>> = BTreeMap::new();
    let mut generated_auto: GeneratedAuto<'a> = BTreeMap::new();
    let mut earliest_by_chain: BTreeMap<BoardChainId, (u32, Option<&'a AwaitOpRecord>)> =
        BTreeMap::new();
    let mut min_pos_by_chain: BTreeMap<BoardChainId, u32> = BTreeMap::new();

    for add in &index.explicit_adds {
        collect_earliest_per_chain(add, index, ancestry, &mut earliest_by_chain);
        if earliest_by_chain.is_empty() {
            explicit.entry(add.handle.to_owned()).or_default().insert(
                add.event_id,
                AwaitTag {
                    by: add.by.to_owned(),
                    at_ms: add.at_ms,
                    origin_msg: add.origin_msg,
                },
            );
            continue;
        }
        min_pos_by_chain.clear();
        for (&chain, &(pos, _)) in &earliest_by_chain {
            min_pos_by_chain.insert(chain, pos);
        }
        for &(_, maybe_ans) in earliest_by_chain.values() {
            let Some(ans_op) = maybe_ans else {
                continue;
            };
            if add.by == ans_op.actor.name {
                continue;
            }
            if !ancestry.reaches_any_chain_pos(ans_op.event_id, &min_pos_by_chain) {
                generated_auto
                    .entry(add.by)
                    .or_default()
                    .entry(ans_op.event_id)
                    .or_insert_with(|| AwaitTag {
                        by: ans_op.actor.name.clone(),
                        at_ms: ans_op.at_ms,
                        origin_msg: Some(ans_op.event_id),
                    });
            }
        }
    }
    (explicit, generated_auto)
}

fn collect_earliest_per_chain<'a>(
    add: &ExplicitAddition<'a>,
    index: &AwaitIndex<'a>,
    ancestry: &BoardAncestry,
    out: &mut BTreeMap<BoardChainId, (u32, Option<&'a AwaitOpRecord>)>,
) {
    out.clear();
    for (&chain, list) in &index.global_by_chain {
        let k = list.partition_point(|&(_, id)| !ancestry.reaches(id, add.event_id));
        if let Some(&(pos, _)) = list.get(k) {
            record_earliest_remover(out, chain, pos, None);
        }
    }
    let kept_for_handle = index.replace_kept.get(add.handle);
    for (&chain, list) in &index.replace_by_chain {
        let k0 = list.partition_point(|&(_, (id, _))| !ancestry.reaches(id, add.event_id));
        if let Some(idx) =
            first_unkept_index(k0, list.len(), kept_for_handle.and_then(|m| m.get(&chain)))
            && let Some(&(pos, _)) = list.get(idx)
        {
            record_earliest_remover(out, chain, pos, None);
        }
    }
    if let Some(by_chain) = index.explicit_answers.get(add.handle) {
        for (&chain, list) in by_chain {
            let k = list.partition_point(|&(_, op)| !ancestry.reaches(op.event_id, add.event_id));
            if let Some(&(pos, op)) = list.get(k) {
                record_earliest_remover(out, chain, pos, Some(op));
            }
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

fn filter_surviving_auto(
    generated_auto: GeneratedAuto<'_>,
    index: &AwaitIndex<'_>,
    ancestry: &BoardAncestry,
) -> BTreeMap<String, IdMap<AwaitTag>> {
    let mut auto: BTreeMap<String, IdMap<AwaitTag>> = BTreeMap::new();
    for (requester, candidates) in generated_auto {
        let requester_tips = index.auto_answer_tips.get(requester).map(Vec::as_slice);
        for (ans_id, tag) in candidates {
            let removed = index
                .global_or_replace_tips
                .iter()
                .any(|&tip| ancestry.reaches(tip, ans_id))
                || requester_tips
                    .is_some_and(|tips| tips.iter().any(|&tip| ancestry.reaches(tip, ans_id)));
            if !removed {
                auto.entry(requester.to_owned())
                    .or_default()
                    .insert(ans_id, tag);
            }
        }
    }
    auto
}

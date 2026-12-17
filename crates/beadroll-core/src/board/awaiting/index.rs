use std::collections::{BTreeMap, BTreeSet};

use super::super::ancestry::{BoardAncestry, BoardChainId, PlacedEvent, StrictPastClock};
use super::{AwaitOpKind, AwaitOpRecord};
use crate::id::EventId;

const EXPLICIT_PAST_BUDGET: usize = 65_536;

pub(super) struct ExplicitAddGroup<'a> {
    pub(super) event_id: EventId,
    pub(super) by: &'a str,
    pub(super) at_ms: u64,
    pub(super) origin_msg: Option<EventId>,
    pub(super) handles: &'a [String],
}

pub(super) type ChainList<T> = BTreeMap<BoardChainId, Vec<(u32, T)>>;

#[derive(Default)]
pub(super) struct ReplaceKeptHandle {
    pub(super) full_chains: BTreeSet<BoardChainId>,
    pub(super) partial_chains: BTreeMap<BoardChainId, Vec<usize>>,
}

impl ReplaceKeptHandle {
    pub(super) fn total_kept_chains(&self) -> usize {
        self.full_chains.len() + self.partial_chains.len()
    }
}

pub(super) struct AwaitIndex<'a> {
    pub(super) global_by_chain: ChainList<EventId>,
    pub(super) replace_by_chain: ChainList<(EventId, &'a [String])>,
    pub(super) replace_kept: BTreeMap<&'a str, ReplaceKeptHandle>,
    pub(super) explicit_answers: BTreeMap<&'a str, ChainList<&'a AwaitOpRecord>>,
    pub(super) global_past: StrictPastClock,
    pub(super) replace_past: StrictPastClock,
    pub(super) global_or_replace_past: StrictPastClock,
    pub(super) auto_answer_tips: BTreeMap<&'a str, Vec<EventId>>,
    pub(super) surviving_answer_count: BTreeMap<&'a str, usize>,
    pub(super) explicit_add_groups: Vec<ExplicitAddGroup<'a>>,
}

#[derive(Default)]
pub(super) struct ExplicitPastCache<'a> {
    cached: BTreeMap<&'a str, StrictPastClock>,
    budget_used: usize,
    last: Option<(&'a str, StrictPastClock)>,
}

impl<'a> ExplicitPastCache<'a> {
    pub(super) fn reaches_add(
        &mut self,
        handle: &'a str,
        add_id: EventId,
        add_node: &PlacedEvent,
        index: &AwaitIndex<'a>,
        ancestry: &BoardAncestry,
    ) -> bool {
        let Some(by_chain) = index.explicit_answers.get(handle) else {
            return false;
        };
        if by_chain.len() <= 8 {
            return by_chain.values().any(|list| {
                list.last()
                    .is_some_and(|&(_, op)| ancestry.reaches(op.event_id, add_id))
            });
        }
        if let Some(clock) = self.cached.get(handle) {
            return clock.reaches_node(ancestry, add_node);
        }
        if let Some((last_handle, clock)) = &self.last
            && *last_handle == handle
        {
            return clock.reaches_node(ancestry, add_node);
        }
        let clock = ancestry.strict_past_clock(
            by_chain
                .values()
                .filter_map(|list| list.last().map(|&(_, op)| op.event_id)),
        );
        let reached = clock.reaches_node(ancestry, add_node);
        let weight = clock.retained_entries();
        if self.budget_used + weight <= EXPLICIT_PAST_BUDGET {
            self.budget_used += weight;
            self.cached.insert(handle, clock);
        } else {
            self.last = Some((handle, clock));
        }
        reached
    }
}

pub(super) fn index_live_ops<'a>(
    ops: &'a [AwaitOpRecord],
    retracted_messages: &BTreeSet<EventId>,
    ancestry: &BoardAncestry,
) -> AwaitIndex<'a> {
    let mut global_by_chain: ChainList<EventId> = BTreeMap::new();
    let mut replace_by_chain: ChainList<(EventId, &'a [String])> = BTreeMap::new();
    let mut explicit_answers: BTreeMap<&'a str, ChainList<&'a AwaitOpRecord>> = BTreeMap::new();
    let mut auto_answers: BTreeMap<&'a str, BTreeMap<BoardChainId, (u32, EventId)>> =
        BTreeMap::new();
    let mut explicit_add_groups: Vec<ExplicitAddGroup<'a>> = Vec::new();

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
                push_add_group(&mut explicit_add_groups, op, Some(op.event_id), awaiting);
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
                push_add_group(&mut explicit_add_groups, op, Some(op.event_id), await_add);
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
                push_add_group(&mut explicit_add_groups, op, None, await_add);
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
        explicit_add_groups,
        ancestry,
    )
}

fn push_add_group<'a>(
    out: &mut Vec<ExplicitAddGroup<'a>>,
    op: &'a AwaitOpRecord,
    origin_msg: Option<EventId>,
    handles: &'a [String],
) {
    if !handles.is_empty() {
        out.push(ExplicitAddGroup {
            event_id: op.event_id,
            by: op.actor.name.as_str(),
            at_ms: op.at_ms,
            origin_msg,
            handles,
        });
    }
}

fn finalize_await_index<'a>(
    mut global_by_chain: ChainList<EventId>,
    mut replace_by_chain: ChainList<(EventId, &'a [String])>,
    mut explicit_answers: BTreeMap<&'a str, ChainList<&'a AwaitOpRecord>>,
    auto_answers: BTreeMap<&'a str, BTreeMap<BoardChainId, (u32, EventId)>>,
    explicit_add_groups: Vec<ExplicitAddGroup<'a>>,
    ancestry: &BoardAncestry,
) -> AwaitIndex<'a> {
    let mut global_tips = Vec::with_capacity(global_by_chain.len());
    for list in global_by_chain.values_mut() {
        list.sort_unstable_by_key(|&(pos, _)| pos);
        if let Some(&(_, id)) = list.last() {
            global_tips.push(id);
        }
    }

    let mut replace_tips = Vec::with_capacity(replace_by_chain.len());
    let mut raw_kept: BTreeMap<&'a str, BTreeMap<BoardChainId, Vec<usize>>> = BTreeMap::new();
    for (&chain, list) in &mut replace_by_chain {
        list.sort_unstable_by_key(|&(pos, _)| pos);
        if let Some(&(_, (id, _))) = list.last() {
            replace_tips.push(id);
        }
        for (idx, &(_, (_, keep))) in list.iter().enumerate() {
            for handle in keep {
                let kept_idxs = raw_kept
                    .entry(handle.as_str())
                    .or_default()
                    .entry(chain)
                    .or_default();
                if kept_idxs.last() != Some(&idx) {
                    kept_idxs.push(idx);
                }
            }
        }
    }
    let mut replace_kept: BTreeMap<&'a str, ReplaceKeptHandle> = BTreeMap::new();
    for (handle, by_chain) in raw_kept {
        let mut entry = ReplaceKeptHandle::default();
        for (chain, idxs) in by_chain {
            let chain_len = replace_by_chain.get(&chain).map_or(0, Vec::len);
            if idxs.len() == chain_len {
                entry.full_chains.insert(chain);
            } else {
                entry.partial_chains.insert(chain, idxs);
            }
        }
        replace_kept.insert(handle, entry);
    }

    let global_past = ancestry.strict_past_clock(global_tips);
    let replace_past = ancestry.strict_past_clock(replace_tips);
    let global_or_replace_past = global_past.union_with(ancestry, &replace_past);

    let mut surviving_answer_count: BTreeMap<&'a str, usize> = BTreeMap::new();
    for (&handle, by_chain) in &mut explicit_answers {
        let mut live_count = 0usize;
        for (&chain, list) in by_chain.iter_mut() {
            list.sort_unstable_by_key(|&(pos, _)| pos);
            live_count += list
                .iter()
                .filter(|&&(pos, _)| {
                    !global_or_replace_past.reaches_chain_pos(ancestry, chain, pos)
                })
                .count();
        }
        if live_count > 0 {
            surviving_answer_count.insert(handle, live_count);
        }
    }

    let auto_answer_tips = auto_answers
        .into_iter()
        .map(|(handle, tips)| (handle, tips.into_values().map(|(_, id)| id).collect()))
        .collect();

    AwaitIndex {
        global_by_chain,
        replace_by_chain,
        replace_kept,
        explicit_answers,
        global_past,
        replace_past,
        global_or_replace_past,
        auto_answer_tips,
        surviving_answer_count,
        explicit_add_groups,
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

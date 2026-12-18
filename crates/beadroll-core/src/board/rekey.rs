mod chain;
mod dag;
mod dag_dp;
mod diff;
mod encode;
mod history;
mod remap;
mod scc;
mod viability;

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::ancestry::{BoardAncestry, StrictPastClock};
use super::event::BoardOp;
use super::state::BoardProjection;
use crate::id::{EventId, ReplicaId};
use chain::{DepCapacity, SettledCandidate, settle_and_select_chain};
use encode::{EncodedRecovered, encode_recovered_batch};

pub use diff::{
    CandidateLine, CandidateOrigin, OldSegmentTruncate, ReplicaSegmentDiff, ReplicaSegmentRelation,
    SegmentData, diff_replica_segments,
};
pub use history::BoardHistoricalGraph;
use history::CycleBarriers;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuarantinedLine {
    pub file: String,
    pub event_id: Option<EventId>,
    pub raw: Vec<u8>,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RekeyedEvent {
    pub old_id: EventId,
    pub new_id: EventId,
    pub origin: CandidateOrigin,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardRekeyPlan {
    pub new_replica: ReplicaId,
    pub reemitted_lines: Vec<Vec<u8>>,
    pub reemitted: Vec<RekeyedEvent>,
    pub checkpoints: Vec<EventId>,
    pub quarantined: Vec<QuarantinedLine>,
    pub degraded_await_stripped: usize,
}

impl BoardRekeyPlan {
    pub fn has_staged_work(&self) -> bool {
        !self.reemitted_lines.is_empty() || !self.quarantined.is_empty()
    }

    pub fn reemitted_published_count(&self) -> usize {
        self.reemitted
            .iter()
            .filter(|ev| ev.origin == CandidateOrigin::PublishedPrefix)
            .count()
    }
}

pub(super) struct RekeyContext<'a> {
    pub(super) surviving: &'a BoardProjection,
    pub(super) history: &'a mut BoardHistoricalGraph,
    pub(super) new_replica: ReplicaId,
    remapped: BTreeMap<EventId, EventId>,
    pub(super) remapped_threads: BTreeMap<EventId, EventId>,
    pub(super) remapped_messages: BTreeMap<EventId, (EventId, EventId)>,
    pub(super) pending_ids: BTreeSet<EventId>,
    pub(super) candidate_ids: BTreeSet<EventId>,
    barriers: CycleBarriers,
    pub(super) used_ids: BTreeSet<EventId>,
    prev_chain_id: Option<EventId>,
    pub(super) last_new_id: Option<EventId>,
    seen_past: BTreeSet<EventId>,
    base_visited: BTreeSet<EventId>,
    pending_unemitted_bases: Vec<EventId>,
    pending_bases_reduced_len: usize,
    pending_base_cover: StrictPastClock,
    last_new_base_cover: StrictPastClock,
    reemitted_lines: Vec<Vec<u8>>,
    reemitted: Vec<RekeyedEvent>,
    checkpoints: Vec<EventId>,
    quarantined: Vec<QuarantinedLine>,
    degraded_await_stripped: usize,
}

pub fn plan_board_rekey(
    surviving: &BoardProjection,
    old_replica: ReplicaId,
    new_replica: ReplicaId,
    diff: &ReplicaSegmentDiff,
    history: &mut BoardHistoricalGraph,
    mut mint_id: impl FnMut(u64) -> EventId,
) -> BoardRekeyPlan {
    let settled = settle_and_select_chain(surviving, old_replica, new_replica, diff, history);
    let pending_ids: BTreeSet<EventId> = surviving.pending().iter().copied().collect();

    let mut ctx = RekeyContext {
        surviving,
        history,
        new_replica,
        remapped: BTreeMap::new(),
        remapped_threads: BTreeMap::new(),
        remapped_messages: BTreeMap::new(),
        pending_ids,
        candidate_ids: settled.candidate_ids,
        barriers: settled.barriers,
        used_ids: BTreeSet::new(),
        prev_chain_id: None,
        last_new_id: None,
        seen_past: BTreeSet::new(),
        base_visited: BTreeSet::new(),
        pending_unemitted_bases: Vec::new(),
        pending_bases_reduced_len: 0,
        pending_base_cover: StrictPastClock::default(),
        last_new_base_cover: StrictPastClock::default(),
        reemitted_lines: Vec::new(),
        reemitted: Vec::new(),
        checkpoints: Vec::new(),
        quarantined: settled.quarantined,
        degraded_await_stripped: 0,
    };

    for candidate in settled.chain {
        emit_recovered_event(candidate, &mut ctx, &mut mint_id);
    }

    BoardRekeyPlan {
        new_replica,
        reemitted_lines: ctx.reemitted_lines,
        reemitted: ctx.reemitted,
        checkpoints: ctx.checkpoints,
        quarantined: ctx.quarantined,
        degraded_await_stripped: ctx.degraded_await_stripped,
    }
}

fn quarantine_candidate(ctx: &mut RekeyContext<'_>, cand: SettledCandidate, reason: String) {
    ctx.quarantined.push(QuarantinedLine {
        file: cand.file,
        event_id: Some(cand.id),
        raw: cand.raw,
        reason,
    });
}

fn collect_incremental_past(
    cand_id: EventId,
    seen_past: &BTreeSet<EventId>,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
    barriers: &CycleBarriers,
) -> BTreeSet<EventId> {
    history.ensure_settled();
    let mut delta = BTreeSet::new();
    let mut queue = VecDeque::new();
    for &dep in history
        .traversable_deps(cand_id, surviving, barriers)
        .as_ref()
    {
        if !seen_past.contains(&dep) && delta.insert(dep) {
            queue.push_back(dep);
        }
    }
    while let Some(id) = queue.pop_front() {
        for &parent in history.traversable_deps(id, surviving, barriers).as_ref() {
            if !seen_past.contains(&parent) && delta.insert(parent) {
                queue.push_back(parent);
            }
        }
    }
    delta
}

fn emit_recovered_event(
    cand: SettledCandidate,
    ctx: &mut RekeyContext<'_>,
    mint_id: &mut impl FnMut(u64) -> EventId,
) {
    let delta_past = collect_incremental_past(
        cand.id,
        &ctx.seen_past,
        ctx.surviving,
        ctx.history,
        &ctx.barriers,
    );
    if delta_past.contains(&cand.id) {
        quarantine_candidate(ctx, cand, "event has a causal dependency cycle".to_owned());
        return;
    }
    if let Some(prev_chain) = ctx.prev_chain_id
        && !delta_past.contains(&prev_chain)
    {
        quarantine_candidate(
            ctx,
            cand,
            "candidate does not causally descend from prior recovered event".to_owned(),
        );
        return;
    }

    // Advance `seen_past`, `prev_chain_id`, and `base_visited` monotonically across EVERY
    // causal-chain candidate (emitted or quarantined) so runs of quarantined events stay O(H + N).
    ctx.seen_past.extend(delta_past);
    ctx.prev_chain_id = Some(cand.id);
    collect_new_surviving_bases(cand.id, ctx);

    let remapped = {
        let seen_snapshot = std::mem::take(&mut ctx.seen_past);
        let mapped = remap::remap_op(&cand.op, &seen_snapshot, ctx);
        ctx.seen_past = seen_snapshot;
        match mapped {
            Ok(mapped) => mapped,
            Err(reason) => {
                quarantine_candidate(ctx, cand, reason);
                return;
            }
        }
    };

    let ancestry = ctx.surviving.ancestry();
    for target in &remapped.surviving_targets {
        let reached = ancestry.get(*target).is_some_and(|node| {
            ctx.last_new_base_cover.reaches_node(ancestry, node)
                || ctx.pending_base_cover.reaches_node(ancestry, node)
        });
        if !reached {
            quarantine_candidate(
                ctx,
                cand,
                format!("surviving target {target} is not causally reached by surviving past"),
            );
            return;
        }
    }

    if cand.dep_capacity == DepCapacity::ZeroDepsOnly
        && (ctx.last_new_id.is_some() || !ctx.pending_unemitted_bases.is_empty())
    {
        quarantine_candidate(
            ctx,
            cand,
            "could not re-encode recovered event with required causal dependency".to_owned(),
        );
        return;
    }

    let raw_bases = std::mem::take(&mut ctx.pending_unemitted_bases);
    let base_deps = if raw_bases.len() == ctx.pending_bases_reduced_len {
        raw_bases
    } else {
        reduce_maximal_base(ctx.surviving.ancestry(), raw_bases)
    };
    let orig_ms = cand.id.millis();
    let encoded_batch =
        match encode_recovered_batch(orig_ms, &base_deps, &cand.actor, remapped.op, ctx, mint_id) {
            Ok(batch) => batch,
            Err(reason) => {
                ctx.pending_bases_reduced_len = base_deps.len();
                ctx.pending_unemitted_bases = base_deps;
                quarantine_candidate(ctx, cand, reason);
                return;
            }
        };
    let ancestry = ctx.surviving.ancestry();
    for &base in &base_deps {
        ctx.last_new_base_cover.add_inclusive(ancestry, base);
    }
    ctx.pending_bases_reduced_len = 0;
    ctx.pending_base_cover = StrictPastClock::default();
    record_emitted_event(cand, encoded_batch, ctx);
}

fn record_emitted_event(
    cand: SettledCandidate,
    batch: EncodedRecovered,
    ctx: &mut RekeyContext<'_>,
) {
    let new_id = batch.event.id;
    for &cp_id in &batch.staged_checkpoints {
        ctx.used_ids.insert(cp_id);
    }
    ctx.used_ids.insert(new_id);
    ctx.reemitted_lines.extend(batch.staged_lines);
    ctx.reemitted_lines.push(batch.encoded);
    ctx.checkpoints.extend(batch.staged_checkpoints);
    ctx.reemitted.push(RekeyedEvent {
        old_id: cand.id,
        new_id,
        origin: cand.origin,
    });
    if cand.degraded_await.is_some() {
        ctx.degraded_await_stripped += 1;
    }
    ctx.remapped.insert(cand.id, new_id);
    match &batch.event.op {
        BoardOp::ThreadOpen { .. } => {
            ctx.remapped_threads.insert(cand.id, new_id);
            ctx.remapped_messages.insert(cand.id, (new_id, new_id));
        }
        BoardOp::MessageAdd { thread_uid, .. } => {
            ctx.remapped_messages.insert(cand.id, (new_id, *thread_uid));
        }
        _ => {}
    }
    ctx.last_new_id = Some(new_id);
}

fn collect_new_surviving_bases(cand_id: EventId, ctx: &mut RekeyContext<'_>) {
    ctx.history.ensure_settled();
    let mut queue: VecDeque<EventId> = VecDeque::new();
    let initial: Vec<EventId> = ctx
        .history
        .traversable_deps(cand_id, ctx.surviving, &ctx.barriers)
        .into_owned();
    for dep in initial {
        if !ctx.remapped.contains_key(&dep) && ctx.base_visited.insert(dep) {
            queue.push_back(dep);
        }
    }
    while let Some(id) = queue.pop_front() {
        if ctx.remapped.contains_key(&id) {
            continue;
        }
        if ctx.history.is_verified_surviving(id, ctx.surviving) {
            let ancestry = ctx.surviving.ancestry();
            if let Some(node) = ancestry.get(id)
                && !ctx.last_new_base_cover.reaches_node(ancestry, node)
                && !ctx.pending_base_cover.reaches_node(ancestry, node)
            {
                ctx.pending_base_cover.add_inclusive(ancestry, id);
                ctx.pending_unemitted_bases.push(id);
            }
            continue;
        }
        let parents: Vec<EventId> = ctx
            .history
            .traversable_deps(id, ctx.surviving, &ctx.barriers)
            .into_owned();
        for parent in parents {
            if !ctx.remapped.contains_key(&parent) && ctx.base_visited.insert(parent) {
                queue.push_back(parent);
            }
        }
    }
}

fn reduce_maximal_base(ancestry: &BoardAncestry, mut ids: Vec<EventId>) -> Vec<EventId> {
    ids.sort_unstable();
    ids.dedup();
    if ids.len() <= 1 {
        return ids;
    }
    let cover = ancestry.strict_past_clock(ids.iter().copied());
    ids.into_iter()
        .filter(|&id| {
            ancestry
                .get(id)
                .is_some_and(|node| !cover.reaches_chain_pos(ancestry, node.chain, node.pos))
        })
        .collect()
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_causal;
#[cfg(test)]
mod tests_causal_barriers;
#[cfg(test)]
mod tests_causal_edge;
#[cfg(test)]
mod tests_causal_hardening;
#[cfg(test)]
mod tests_causal_overflow;
#[cfg(test)]
mod tests_causal_preflight;
#[cfg(test)]
mod tests_causal_scale;
#[cfg(test)]
mod tests_causal_snapshots;
#[cfg(test)]
mod tests_causal_standin;

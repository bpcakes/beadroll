mod diff;
mod remap;

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::ancestry::{PlacedKind, StrictPastClock, maximal_ids};
use super::batch::{BoardBatch, encode_board_batch};
use super::digest::normal_content_digest;
use super::event::{ActorMeta, BoardOp};
use super::parse::{ParsedHomeRecord, ParsedLine, ParsedPayload, parse_board_line};
use super::state::BoardProjection;
use crate::id::{EventId, ReplicaId};

pub use diff::{
    CandidateLine, CandidateOrigin, OldSegmentTruncate, ReplicaSegmentDiff, ReplicaSegmentRelation,
    SegmentData, diff_replica_segments,
};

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
    pub fn reemitted_published_count(&self) -> usize {
        self.reemitted
            .iter()
            .filter(|ev| ev.origin == CandidateOrigin::PublishedPrefix)
            .count()
    }
}

struct HomeVariant {
    record: ParsedHomeRecord,
    file: String,
    raw: Vec<u8>,
    origin: CandidateOrigin,
    matches_remote: bool,
}

struct CandidateEvent {
    id: EventId,
    deps: Box<[EventId]>,
    actor: ActorMeta,
    op: BoardOp,
    degraded_await: Option<String>,
    file: String,
    raw: Vec<u8>,
    origin: CandidateOrigin,
}

struct RekeyContext<'a> {
    surviving: &'a BoardProjection,
    new_replica: ReplicaId,
    remapped_threads: BTreeMap<EventId, EventId>,
    remapped_messages: BTreeMap<EventId, (EventId, EventId)>,
    pending_ids: BTreeSet<EventId>,
    candidate_ids: BTreeSet<EventId>,
    blocked_survivors: BTreeSet<EventId>,
    used_ids: BTreeSet<EventId>,
    last_new_id: Option<EventId>,
    prev_emitted_old_id: Option<EventId>,
    last_new_base_cover: StrictPastClock,
    rejected_walk_memo: BTreeMap<EventId, (bool, Vec<EventId>)>,
    reemitted_lines: Vec<Vec<u8>>,
    reemitted: Vec<RekeyedEvent>,
    checkpoints: Vec<EventId>,
    quarantined: Vec<QuarantinedLine>,
    degraded_await_stripped: usize,
}

struct OwnPastWalk {
    cyclic: bool,
    reached_prev: bool,
    direct_surviving: Vec<EventId>,
}

struct CollectedCandidates {
    own_deps: BTreeMap<EventId, Box<[EventId]>>,
    candidate_ids: BTreeSet<EventId>,
    blocked_survivors: BTreeSet<EventId>,
    candidates: Vec<CandidateEvent>,
    quarantined: Vec<QuarantinedLine>,
}

/// Conservatively plan recovery of unpublished or stranded `old_replica` events onto
/// `new_replica` atop `surviving`.
///
/// Only walks `old_replica`'s own non-conflicting records and surviving placed ancestors in
/// `surviving`—never widening an event's causal past onto unrelated concurrent frontier events
/// and quarantining any event whose target, causal bridge, or linear chain continuity vanished.
pub fn plan_board_rekey(
    surviving: &BoardProjection,
    old_replica: ReplicaId,
    new_replica: ReplicaId,
    diff: &ReplicaSegmentDiff,
    mut mint_id: impl FnMut(u64) -> EventId,
) -> BoardRekeyPlan {
    let collected = collect_candidates(surviving, old_replica, diff);
    let mut ctx = RekeyContext {
        surviving,
        new_replica,
        remapped_threads: BTreeMap::new(),
        remapped_messages: BTreeMap::new(),
        pending_ids: surviving.pending().iter().copied().collect(),
        candidate_ids: collected.candidate_ids,
        blocked_survivors: collected.blocked_survivors,
        used_ids: BTreeSet::new(),
        last_new_id: None,
        prev_emitted_old_id: None,
        last_new_base_cover: StrictPastClock::default(),
        rejected_walk_memo: BTreeMap::new(),
        reemitted_lines: Vec::new(),
        reemitted: Vec::new(),
        checkpoints: Vec::new(),
        quarantined: collected.quarantined,
        degraded_await_stripped: 0,
    };

    for cand in collected.candidates {
        emit_candidate(cand, &collected.own_deps, &mut ctx, &mut mint_id);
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

fn collect_candidates(
    surviving: &BoardProjection,
    old_replica: ReplicaId,
    diff: &ReplicaSegmentDiff,
) -> CollectedCandidates {
    let mut quarantined = Vec::new();
    let mut blocked_survivors = BTreeSet::new();
    let mut seen_order: Vec<EventId> = Vec::new();
    let mut home_by_id: BTreeMap<EventId, BTreeMap<[u8; 32], HomeVariant>> = BTreeMap::new();

    for line in &diff.lines {
        collect_candidate_line(
            line,
            old_replica,
            &mut seen_order,
            &mut home_by_id,
            &mut blocked_survivors,
            &mut quarantined,
        );
    }

    let mut own_deps: BTreeMap<EventId, Box<[EventId]>> = BTreeMap::new();
    let mut candidate_ids: BTreeSet<EventId> = BTreeSet::new();
    let mut candidates: Vec<CandidateEvent> = Vec::new();
    let ancestry = surviving.ancestry();
    blocked_survivors.retain(|id| {
        !home_by_id.contains_key(id)
            && ancestry
                .get(*id)
                .is_some_and(|ev| ev.replica == Some(old_replica))
    });

    for id in seen_order {
        let Some(variants) = home_by_id.remove(&id) else {
            continue;
        };
        candidate_ids.insert(id);
        let placed = ancestry.get(id);
        if variants.len() > 1 {
            if placed.is_some() {
                blocked_survivors.insert(id);
            }
            for v in variants.into_values() {
                if !v.matches_remote || placed.is_none() {
                    quarantined.push(QuarantinedLine {
                        file: v.file,
                        event_id: Some(id),
                        raw: v.raw,
                        reason: "conflicting home records share event id".to_owned(),
                    });
                }
            }
            continue;
        }
        let Some(variant) = variants.into_values().next() else {
            continue;
        };
        if let Some(node) = placed {
            if node.kind == PlacedKind::StandIn || !variant.matches_remote {
                blocked_survivors.insert(id);
            }
            if !variant.matches_remote {
                quarantined.push(QuarantinedLine {
                    file: variant.file,
                    event_id: Some(id),
                    raw: variant.raw,
                    reason: "event id already exists in surviving board".to_owned(),
                });
            }
            continue;
        }

        own_deps.insert(id, variant.record.deps.clone());
        match variant.record.payload {
            ParsedPayload::Flaw { reason, .. } => {
                quarantined.push(QuarantinedLine {
                    file: variant.file,
                    event_id: Some(id),
                    raw: variant.raw,
                    reason,
                });
            }
            ParsedPayload::Op {
                op: BoardOp::Checkpoint,
                ..
            } => {}
            ParsedPayload::Op {
                actor,
                op,
                degraded_await,
            } => {
                candidates.push(CandidateEvent {
                    id,
                    deps: variant.record.deps,
                    actor,
                    op,
                    degraded_await,
                    file: variant.file,
                    raw: variant.raw,
                    origin: variant.origin,
                });
            }
        }
    }

    // A surviving descendant would bring the conflicting event back into the recovered past.
    if !blocked_survivors.is_empty() {
        for (id, node) in ancestry.placed_events() {
            if node.deps.iter().any(|dep| blocked_survivors.contains(dep)) {
                blocked_survivors.insert(id);
            }
        }
    }

    CollectedCandidates {
        own_deps,
        candidate_ids,
        blocked_survivors,
        candidates,
        quarantined,
    }
}

fn collect_candidate_line(
    line: &CandidateLine,
    old_replica: ReplicaId,
    seen_order: &mut Vec<EventId>,
    home_by_id: &mut BTreeMap<EventId, BTreeMap<[u8; 32], HomeVariant>>,
    invalid_ids: &mut BTreeSet<EventId>,
    quarantined: &mut Vec<QuarantinedLine>,
) {
    match parse_board_line(&line.raw, old_replica) {
        ParsedLine::Blank => {}
        ParsedLine::Invalid { event, problem } => {
            invalid_ids.extend(event);
            if line.origin == CandidateOrigin::UnpublishedSuffix {
                quarantined.push(QuarantinedLine {
                    file: line.file.clone(),
                    event_id: event,
                    raw: line.raw.clone(),
                    reason: problem,
                });
            }
        }
        ParsedLine::Home(record) => {
            let record = *record;
            let id = record.id;
            let digest = normal_content_digest(&record.raw);
            let entry = home_by_id.entry(id).or_insert_with(|| {
                seen_order.push(id);
                BTreeMap::new()
            });
            if let Some(existing) = entry.get_mut(&digest) {
                if line.origin == CandidateOrigin::PublishedPrefix {
                    existing.origin = CandidateOrigin::PublishedPrefix;
                }
                existing.matches_remote |= line.matches_remote;
                return;
            }
            entry.insert(
                digest,
                HomeVariant {
                    record,
                    file: line.file.clone(),
                    raw: line.raw.clone(),
                    origin: line.origin,
                    matches_remote: line.matches_remote,
                },
            );
        }
    }
}

fn walk_own_past(
    cand: &CandidateEvent,
    own_deps: &BTreeMap<EventId, Box<[EventId]>>,
    ctx: &RekeyContext<'_>,
) -> OwnPastWalk {
    let ancestry = ctx.surviving.ancestry();
    let mut visited: BTreeSet<EventId> = BTreeSet::new();
    let mut queue: VecDeque<EventId> = VecDeque::new();
    let mut direct_surviving: Vec<EventId> = Vec::new();
    let mut reached_prev = ctx.prev_emitted_old_id.is_none();

    for &dep in &cand.deps {
        if visited.insert(dep) {
            queue.push_back(dep);
        }
    }
    while let Some(id) = queue.pop_front() {
        if id == cand.id {
            return OwnPastWalk {
                cyclic: true,
                reached_prev: false,
                direct_surviving: Vec::new(),
            };
        }
        if ctx.prev_emitted_old_id == Some(id) {
            reached_prev = true;
            continue;
        }
        if ancestry.contains(id) {
            if !ctx.blocked_survivors.contains(&id) {
                direct_surviving.push(id);
            }
            continue;
        }
        if let Some((memo_reached, memo_surviving)) = ctx.rejected_walk_memo.get(&id) {
            reached_prev |= *memo_reached;
            direct_surviving.extend(memo_surviving.iter().copied());
            continue;
        }
        if let Some(parents) = own_deps.get(&id) {
            for &parent in parents {
                if visited.insert(parent) {
                    queue.push_back(parent);
                }
            }
        }
    }

    OwnPastWalk {
        cyclic: false,
        reached_prev,
        direct_surviving,
    }
}

fn memoize_rejected_walk(ctx: &mut RekeyContext<'_>, cand_id: EventId, walk: OwnPastWalk) {
    let reduced = maximal_ids(ctx.surviving.ancestry(), walk.direct_surviving);
    ctx.rejected_walk_memo
        .insert(cand_id, (walk.reached_prev, reduced));
}

fn emit_candidate(
    cand: CandidateEvent,
    own_deps: &BTreeMap<EventId, Box<[EventId]>>,
    ctx: &mut RekeyContext<'_>,
    mint_id: &mut impl FnMut(u64) -> EventId,
) {
    let walk = walk_own_past(&cand, own_deps, ctx);
    if walk.cyclic {
        quarantine(ctx, cand, "event has a causal dependency cycle".to_owned());
        return;
    }
    if !walk.reached_prev {
        let cand_id = cand.id;
        quarantine(
            ctx,
            cand,
            "candidate does not causally descend from prior recovered event".to_owned(),
        );
        memoize_rejected_walk(ctx, cand_id, walk);
        return;
    }

    let remapped_op = match remap::remap_op(&cand.op, &walk.direct_surviving, ctx) {
        Ok(op) => op,
        Err(reason) => {
            let cand_id = cand.id;
            quarantine(ctx, cand, reason);
            memoize_rejected_walk(ctx, cand_id, walk);
            return;
        }
    };

    let ancestry = ctx.surviving.ancestry();
    let uncovered = walk.direct_surviving.iter().copied().filter(|&id| {
        ancestry
            .get(id)
            .is_some_and(|node| !ctx.last_new_base_cover.reaches_node(ancestry, node))
    });
    let base_deps = maximal_ids(ancestry, uncovered);

    let batch = match encode_board_batch(
        ctx.new_replica,
        &cand.actor,
        remapped_op,
        &base_deps,
        ctx.last_new_id,
        || {
            let id = mint_id(cand.id.millis());
            (!ancestry.contains(id)
                && !ctx.pending_ids.contains(&id)
                && !ctx.candidate_ids.contains(&id)
                && !ctx.used_ids.contains(&id))
            .then_some(id)
        },
    ) {
        Ok(batch) => batch,
        Err(err) => {
            let cand_id = cand.id;
            quarantine(ctx, cand, err.recovery_reason());
            memoize_rejected_walk(ctx, cand_id, walk);
            return;
        }
    };

    for &base in &base_deps {
        ctx.last_new_base_cover.add_inclusive(ancestry, base);
    }
    record_emitted(cand, batch, ctx);
}

fn quarantine(ctx: &mut RekeyContext<'_>, cand: CandidateEvent, reason: String) {
    ctx.quarantined.push(QuarantinedLine {
        file: cand.file,
        event_id: Some(cand.id),
        raw: cand.raw,
        reason,
    });
}

fn record_emitted(cand: CandidateEvent, batch: BoardBatch, ctx: &mut RekeyContext<'_>) {
    let new_id = batch.event.id;
    ctx.used_ids.extend(batch.checkpoints.iter().copied());
    ctx.used_ids.insert(new_id);
    ctx.reemitted_lines.extend(batch.lines);
    ctx.checkpoints.extend(batch.checkpoints);
    ctx.reemitted.push(RekeyedEvent {
        old_id: cand.id,
        new_id,
        origin: cand.origin,
    });
    if cand.degraded_await.is_some() {
        ctx.degraded_await_stripped += 1;
    }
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
    ctx.prev_emitted_old_id = Some(cand.id);
    ctx.rejected_walk_memo.clear();
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_edge;

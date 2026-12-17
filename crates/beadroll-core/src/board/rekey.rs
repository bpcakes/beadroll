mod diff;
mod remap;

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::ancestry::BoardAncestry;
use super::event::{ActorMeta, BoardEvent, BoardOp, encode_board_event};
use super::grammar::BOARD_MAX_DEPS;
use super::parse::{ParsedLine, ParsedPayload, parse_board_line};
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
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardRekeyPlan {
    pub new_replica: ReplicaId,
    pub reemitted_lines: Vec<Vec<u8>>,
    pub reemitted: Vec<RekeyedEvent>,
    pub checkpoints: Vec<EventId>,
    pub quarantined: Vec<QuarantinedLine>,
}

impl BoardRekeyPlan {
    pub fn has_staged_work(&self) -> bool {
        !self.reemitted_lines.is_empty() || !self.quarantined.is_empty()
    }
}

pub fn collect_historical_deps(
    replica: ReplicaId,
    bytes: &[u8],
    out: &mut BTreeMap<EventId, Box<[EventId]>>,
) {
    for raw_line in bytes.split(|&byte| byte == b'\n') {
        if let ParsedLine::Home(record) = parse_board_line(raw_line, replica) {
            out.entry(record.id).or_insert(record.deps);
        }
    }
}

pub(super) struct RekeyContext<'a> {
    pub(super) surviving: &'a BoardProjection,
    new_replica: ReplicaId,
    historical_deps: BTreeMap<EventId, Box<[EventId]>>,
    remapped: BTreeMap<EventId, EventId>,
    pub(super) remapped_threads: BTreeMap<EventId, EventId>,
    pub(super) remapped_messages: BTreeMap<EventId, (EventId, EventId)>,
    used_ids: BTreeSet<EventId>,
    last_new_id: Option<EventId>,
    last_new_base_frontier: Vec<EventId>,
    reemitted_lines: Vec<Vec<u8>>,
    reemitted: Vec<RekeyedEvent>,
    checkpoints: Vec<EventId>,
    quarantined: Vec<QuarantinedLine>,
}

pub fn plan_board_rekey(
    surviving: &BoardProjection,
    old_replica: ReplicaId,
    new_replica: ReplicaId,
    diff: &ReplicaSegmentDiff,
    mut historical_deps: BTreeMap<EventId, Box<[EventId]>>,
    mut mint_id: impl FnMut() -> EventId,
) -> BoardRekeyPlan {
    let mut candidates: Vec<&CandidateLine> = Vec::new();
    for line in &diff.published_lines {
        if let ParsedLine::Home(record) = parse_board_line(&line.raw, old_replica) {
            historical_deps
                .entry(record.id)
                .or_insert_with(|| record.deps.clone());
            if !surviving.ancestry().contains(record.id) {
                candidates.push(line);
            }
        }
    }
    for line in &diff.suffix_lines {
        if let ParsedLine::Home(record) = parse_board_line(&line.raw, old_replica) {
            historical_deps
                .entry(record.id)
                .or_insert_with(|| record.deps.clone());
        }
        candidates.push(line);
    }

    let mut ctx = RekeyContext {
        surviving,
        new_replica,
        historical_deps,
        remapped: BTreeMap::new(),
        remapped_threads: BTreeMap::new(),
        remapped_messages: BTreeMap::new(),
        used_ids: BTreeSet::new(),
        last_new_id: None,
        last_new_base_frontier: Vec::new(),
        reemitted_lines: Vec::new(),
        reemitted: Vec::new(),
        checkpoints: Vec::new(),
        quarantined: Vec::new(),
    };

    for candidate in candidates {
        process_candidate(candidate, old_replica, &mut ctx, &mut mint_id);
    }

    BoardRekeyPlan {
        new_replica,
        reemitted_lines: ctx.reemitted_lines,
        reemitted: ctx.reemitted,
        checkpoints: ctx.checkpoints,
        quarantined: ctx.quarantined,
    }
}

fn process_candidate(
    candidate: &CandidateLine,
    old_replica: ReplicaId,
    ctx: &mut RekeyContext<'_>,
    mint_id: &mut impl FnMut() -> EventId,
) {
    let record = match parse_board_line(&candidate.raw, old_replica) {
        ParsedLine::Blank => return,
        ParsedLine::Invalid { event, problem } => {
            ctx.quarantined.push(QuarantinedLine {
                file: candidate.file.clone(),
                event_id: event,
                raw: candidate.raw.clone(),
                reason: problem,
            });
            return;
        }
        ParsedLine::Home(record) => record,
    };

    if ctx.remapped.contains_key(&record.id) {
        return;
    }

    let (actor, op) = match record.payload {
        ParsedPayload::Flaw { reason, .. } => {
            ctx.quarantined.push(QuarantinedLine {
                file: candidate.file.clone(),
                event_id: Some(record.id),
                raw: candidate.raw.clone(),
                reason,
            });
            return;
        }
        ParsedPayload::Op {
            degraded_await: Some(reason),
            ..
        } => {
            ctx.quarantined.push(QuarantinedLine {
                file: candidate.file.clone(),
                event_id: Some(record.id),
                raw: candidate.raw.clone(),
                reason,
            });
            return;
        }
        ParsedPayload::Op {
            op: BoardOp::Checkpoint,
            ..
        } => return,
        ParsedPayload::Op {
            actor,
            op,
            degraded_await: None,
        } => (actor, op),
    };

    let (remapped_op, required_targets) = match remap::remap_op(&op, ctx) {
        Ok(mapped) => mapped,
        Err(reason) => {
            ctx.quarantined.push(QuarantinedLine {
                file: candidate.file.clone(),
                event_id: Some(record.id),
                raw: candidate.raw.clone(),
                reason,
            });
            return;
        }
    };

    let recovered = RecoveredEvent {
        old_id: record.id,
        original_deps: &record.deps,
        actor,
        op: remapped_op,
        required_targets,
        candidate,
    };
    emit_recovered_event(recovered, ctx, mint_id);
}

struct RecoveredEvent<'a> {
    old_id: EventId,
    original_deps: &'a [EventId],
    actor: ActorMeta,
    op: BoardOp,
    required_targets: Vec<EventId>,
    candidate: &'a CandidateLine,
}

fn emit_recovered_event(
    recovered: RecoveredEvent<'_>,
    ctx: &mut RekeyContext<'_>,
    mint_id: &mut impl FnMut() -> EventId,
) {
    let RecoveredEvent {
        old_id,
        original_deps,
        actor,
        op,
        required_targets,
        candidate,
    } = recovered;
    let base_deps = maximal_surviving_base_deps(original_deps, &required_targets, ctx);
    let mut remaining = base_deps.clone();
    let mut staged_lines: Vec<Vec<u8>> = Vec::new();
    let mut staged_checkpoints: Vec<EventId> = Vec::new();
    let mut current_pred = ctx.last_new_id;

    while remaining.len() + usize::from(current_pred.is_some()) > BOARD_MAX_DEPS {
        let take_count = if current_pred.is_some() {
            BOARD_MAX_DEPS - 1
        } else {
            BOARD_MAX_DEPS
        };
        let mut cp_deps: Vec<EventId> = remaining.drain(..take_count).collect();
        if let Some(pred) = current_pred {
            cp_deps.push(pred);
        }
        cp_deps.sort_unstable();
        let cp_id = mint_unique_id(ctx, &staged_checkpoints, mint_id);
        let cp_event = BoardEvent {
            id: cp_id,
            replica: ctx.new_replica,
            deps: cp_deps,
            actor: actor.clone(),
            op: BoardOp::Checkpoint,
        };
        match encode_board_event(&cp_event) {
            Ok(bytes) => {
                staged_lines.push(bytes);
                staged_checkpoints.push(cp_id);
                current_pred = Some(cp_id);
            }
            Err(err) => {
                ctx.quarantined.push(QuarantinedLine {
                    file: candidate.file.clone(),
                    event_id: Some(old_id),
                    raw: candidate.raw.clone(),
                    reason: format!("could not encode rekey checkpoint: {err}"),
                });
                return;
            }
        }
    }

    let mut final_deps = remaining;
    if let Some(pred) = current_pred {
        final_deps.push(pred);
    }
    final_deps.sort_unstable();
    final_deps.dedup();

    let new_id = mint_unique_id(ctx, &staged_checkpoints, mint_id);
    let event = BoardEvent {
        id: new_id,
        replica: ctx.new_replica,
        deps: final_deps,
        actor,
        op,
    };
    let encoded = match encode_board_event(&event) {
        Ok(bytes) => bytes,
        Err(err) => {
            ctx.quarantined.push(QuarantinedLine {
                file: candidate.file.clone(),
                event_id: Some(old_id),
                raw: candidate.raw.clone(),
                reason: format!("could not re-encode recovered event: {err}"),
            });
            return;
        }
    };

    for &cp_id in &staged_checkpoints {
        ctx.used_ids.insert(cp_id);
    }
    ctx.used_ids.insert(new_id);
    ctx.reemitted_lines.extend(staged_lines);
    ctx.reemitted_lines.push(encoded);
    ctx.checkpoints.extend(staged_checkpoints);
    ctx.reemitted.push(RekeyedEvent { old_id, new_id });
    ctx.remapped.insert(old_id, new_id);
    match &event.op {
        BoardOp::ThreadOpen { .. } => {
            ctx.remapped_threads.insert(old_id, new_id);
            ctx.remapped_messages.insert(old_id, (new_id, new_id));
        }
        BoardOp::MessageAdd { thread_uid, .. } => {
            ctx.remapped_messages.insert(old_id, (new_id, *thread_uid));
        }
        _ => {}
    }
    ctx.last_new_id = Some(new_id);
    let mut combined_base = std::mem::take(&mut ctx.last_new_base_frontier);
    combined_base.extend(base_deps);
    ctx.last_new_base_frontier = reduce_maximal_base(ctx.surviving.ancestry(), combined_base);
}

fn maximal_surviving_base_deps(
    original_deps: &[EventId],
    required_targets: &[EventId],
    ctx: &RekeyContext<'_>,
) -> Vec<EventId> {
    let ancestry = ctx.surviving.ancestry();
    let mut visited: BTreeSet<EventId> = BTreeSet::new();
    let mut queue: VecDeque<EventId> = VecDeque::new();
    let mut base_candidates: Vec<EventId> = Vec::new();

    for &dep in original_deps {
        if visited.insert(dep) {
            queue.push_back(dep);
        }
    }
    while let Some(id) = queue.pop_front() {
        if ctx.remapped.contains_key(&id) {
            continue;
        }
        if ancestry.contains(id) {
            base_candidates.push(id);
            continue;
        }
        if let Some(parents) = ctx.historical_deps.get(&id) {
            for &parent in parents {
                if visited.insert(parent) {
                    queue.push_back(parent);
                }
            }
        }
    }
    for &target in required_targets {
        if ancestry.contains(target) {
            base_candidates.push(target);
        }
    }

    let maximal = reduce_maximal_base(ancestry, base_candidates);
    maximal
        .into_iter()
        .filter(|&id| {
            !ctx.last_new_base_frontier
                .iter()
                .any(|&covered| ancestry.reaches_or_eq(covered, id))
        })
        .collect()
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

fn mint_unique_id(
    ctx: &RekeyContext<'_>,
    staged_checkpoints: &[EventId],
    mint_id: &mut impl FnMut() -> EventId,
) -> EventId {
    for _ in 0..64 {
        let id = mint_id();
        if !ctx.surviving.ancestry().contains(id)
            && !ctx.used_ids.contains(&id)
            && !staged_checkpoints.contains(&id)
        {
            return id;
        }
    }
    mint_id()
}

#[cfg(test)]
mod tests;

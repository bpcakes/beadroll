mod foreign;

pub use foreign::{ForeignHistory, ForeignPast};

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::ancestry::{BoardAncestry, ClockScratch, PlacedKind};
use super::apply::{ApplyContext, apply_op, op_target};
use super::digest::{normal_content_digest, stand_in_content_digest};
use super::event::{BoardDiagnostic, BoardOp, TroubleKind};
use super::order::order_settled;
use super::parse::{ParsedHomeRecord, ParsedLine, ParsedPayload, parse_board_line};
use super::state::{
    BoardMessage, BoardProjection, BoardThread, KindHead, RegisterCandidates, RetractHead,
    StatusHead, finalize_register,
};
use crate::id::{EventId, ReplicaId};

#[derive(Clone, Debug)]
pub(crate) struct LineOrigin {
    segment: Arc<str>,
    number: usize,
}

impl LineOrigin {
    fn render(&self) -> String {
        format!("{}:{}", self.segment, self.number)
    }
}

type HomeEntry = (ParsedHomeRecord, LineOrigin);

#[derive(Clone, Debug, Default)]
pub struct BoardJournal {
    home_records: BTreeMap<EventId, Vec<HomeEntry>>,
    replica_order: BTreeMap<ReplicaId, Vec<EventId>>,
    replica_seen_raw: BTreeMap<ReplicaId, BTreeSet<(EventId, [u8; 32])>>,
    invalid_diagnostics: Vec<BoardDiagnostic>,
}

pub(crate) enum SettledRecord<'a> {
    Unique {
        record: &'a ParsedHomeRecord,
        origin: &'a LineOrigin,
    },
    StandIn {
        replica: Option<ReplicaId>,
        deps: Box<[EventId]>,
        content_digest: [u8; 32],
    },
}

impl SettledRecord<'_> {
    pub(crate) fn deps(&self) -> &[EventId] {
        match self {
            Self::Unique { record, .. } => &record.deps,
            Self::StandIn { deps, .. } => deps,
        }
    }
}

struct ReplayPlan<'a> {
    settled: BTreeMap<EventId, SettledRecord<'a>>,
    ordered: Vec<EventId>,
    diagnostics: Vec<BoardDiagnostic>,
}

struct ReplayState {
    ancestry: BoardAncestry,
    scratch: ClockScratch,
    threads: BTreeMap<EventId, BoardThread>,
    linear_tip: BTreeMap<EventId, EventId>,
    messages: BTreeMap<EventId, BoardMessage>,
    status_candidates: BTreeMap<EventId, RegisterCandidates<StatusHead>>,
    kind_candidates: BTreeMap<EventId, RegisterCandidates<KindHead>>,
    retract_candidates: BTreeMap<EventId, RegisterCandidates<RetractHead>>,
    diagnostics: Vec<BoardDiagnostic>,
}

impl BoardJournal {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.home_records.is_empty() && self.invalid_diagnostics.is_empty()
    }

    /// Feed raw bytes for one segment of `segment_replica`.
    /// Callers must pass each replica's segments in ascending segment-number order
    /// so `replica_last` and `chain_breaks` reflect physical append order.
    pub fn add_segment(&mut self, data: &[u8], segment_replica: ReplicaId, origin: &str) {
        let segment: Arc<str> = origin.into();
        for (line_idx, raw_line) in data.split(|b| *b == b'\n').enumerate() {
            let line_origin = || LineOrigin {
                segment: Arc::clone(&segment),
                number: line_idx + 1,
            };
            match parse_board_line(raw_line, segment_replica) {
                ParsedLine::Blank => {}
                ParsedLine::Invalid { event, problem } => {
                    self.invalid_diagnostics.push(BoardDiagnostic {
                        kind: TroubleKind::Invalid,
                        event,
                        target: None,
                        origin: Some(line_origin().render()),
                        problem,
                    });
                }
                ParsedLine::Home(record) => {
                    let record = *record;
                    let raw_digest = normal_content_digest(&record.raw);
                    let seen = self.replica_seen_raw.entry(segment_replica).or_default();
                    if seen.insert((record.id, raw_digest)) {
                        self.replica_order
                            .entry(segment_replica)
                            .or_default()
                            .push(record.id);
                    }
                    self.home_records
                        .entry(record.id)
                        .or_default()
                        .push((record, line_origin()));
                }
            }
        }
    }

    fn prepare_replay(&self) -> ReplayPlan<'_> {
        let mut diagnostics = self.invalid_diagnostics.clone();
        let mut settled = settle_home_records(&self.home_records, &mut diagnostics);
        let ordered = order_settled(&mut settled);
        ReplayPlan {
            settled,
            ordered,
            diagnostics,
        }
    }

    pub fn replay(&self) -> BoardProjection {
        let plan = self.prepare_replay();
        self.replay_ordered(&plan.settled, &plan.ordered, plan.diagnostics)
    }

    /// Build the current and historical projections from one settlement and event order.
    pub fn replay_with_anchor(&self, anchor: EventId) -> (BoardProjection, BoardProjection) {
        let plan = self.prepare_replay();
        let full = self.replay_ordered(&plan.settled, &plan.ordered, plan.diagnostics.clone());
        (full, self.replay_anchor(plan, anchor))
    }

    /// Replay strictly the downward-closed causal past of `anchor` (inclusive), reconstructing the
    /// exact historical state (messages, retractions, status, kind, awaiting) at `anchor`'s
    /// frontier. Returns an empty projection if `anchor` is not settled/placed in this journal.
    #[cfg(test)]
    pub(crate) fn replay_up_to(&self, anchor: EventId) -> BoardProjection {
        self.replay_anchor(self.prepare_replay(), anchor)
    }

    fn replay_anchor(&self, plan: ReplayPlan<'_>, anchor: EventId) -> BoardProjection {
        // In reverse topological order every dependency is still ahead of us.
        let mut needed = BTreeSet::from([anchor]);
        let mut past = Vec::new();
        for &id in plan.ordered.iter().rev() {
            if !needed.remove(&id) {
                continue;
            }
            past.push(id);
            if let Some(record) = plan.settled.get(&id) {
                needed.extend(record.deps());
            }
            if needed.is_empty() {
                break;
            }
        }
        past.reverse();
        self.replay_ordered(&plan.settled, &past, plan.diagnostics)
    }

    #[cfg(test)]
    pub(crate) fn replay_with_order(&self, custom_order: &[EventId]) -> BoardProjection {
        let mut diagnostics = self.invalid_diagnostics.clone();
        let settled = settle_home_records(&self.home_records, &mut diagnostics);
        self.replay_ordered(&settled, custom_order, diagnostics)
    }

    fn replay_ordered(
        &self,
        settled: &BTreeMap<EventId, SettledRecord<'_>>,
        ordered: &[EventId],
        diagnostics: Vec<BoardDiagnostic>,
    ) -> BoardProjection {
        let mut state = ReplayState {
            ancestry: BoardAncestry::default(),
            scratch: ClockScratch::default(),
            threads: BTreeMap::new(),
            linear_tip: BTreeMap::new(),
            messages: BTreeMap::new(),
            status_candidates: BTreeMap::new(),
            kind_candidates: BTreeMap::new(),
            retract_candidates: BTreeMap::new(),
            diagnostics,
        };

        for &id in ordered {
            if let Some(item) = settled.get(&id) {
                place_and_apply_record(id, item, &mut state);
            }
        }

        state.ancestry.finalize_frontier();
        for (msg_uid, candidates) in state.retract_candidates {
            if let Some(msg) = state.messages.get_mut(&msg_uid) {
                msg.retract_heads = finalize_register(candidates, &state.ancestry);
            }
        }
        for (&thread_uid, thread) in &mut state.threads {
            if let Some(candidates) = state.status_candidates.remove(&thread_uid) {
                thread.status_heads = finalize_register(candidates, &state.ancestry);
            }
            if let Some(candidates) = state.kind_candidates.remove(&thread_uid) {
                thread.kind_heads = finalize_register(candidates, &state.ancestry);
            }
            if thread.had_branch {
                thread.message_order = state.ancestry.poset_order(&thread.message_order);
            }
            if let Some(order) = thread.reordered_retraction_ids(&state.ancestry) {
                let mut by_id: BTreeMap<_, _> = thread
                    .retractions
                    .drain(..)
                    .map(|op| (op.event_id, op))
                    .collect();
                thread
                    .retractions
                    .extend(order.into_iter().filter_map(|id| by_id.remove(&id)));
            }
            thread.await_ops.sort_unstable_by_key(|op| op.event_id);
            thread.recompute_awaiting(&state.messages, &state.ancestry);
        }

        let mut pending: Vec<EventId> = settled
            .keys()
            .copied()
            .filter(|id| !state.ancestry.contains(*id))
            .collect();
        pending.sort_unstable();

        let (replica_last, chain_breaks) =
            detect_chain_breaks(&self.replica_order, &state.ancestry, &mut state.diagnostics);

        let history_digest = state.ancestry.compute_history_digest(&pending);
        let mut projection = BoardProjection {
            ancestry: state.ancestry,
            history_digest,
            pending,
            replica_last,
            chain_breaks,
            threads: state.threads,
            messages: state.messages,
            diagnostics: state.diagnostics,
            thread_ids: Default::default(),
            reply_ids: Default::default(),
        };
        projection.rebuild_short_ids();
        projection
    }
}

fn place_and_apply_record(id: EventId, item: &SettledRecord<'_>, state: &mut ReplayState) {
    match item {
        SettledRecord::StandIn {
            replica,
            deps,
            content_digest,
            ..
        } => {
            state.ancestry.place_event(
                id,
                *replica,
                deps.clone(),
                *content_digest,
                PlacedKind::StandIn,
                &mut state.scratch,
            );
        }
        SettledRecord::Unique { record, origin } => {
            let content_digest = normal_content_digest(&record.raw);
            let initial_kind = match &record.payload {
                ParsedPayload::Flaw { target, .. } => PlacedKind::Flaw { target: *target },
                ParsedPayload::Op {
                    op: BoardOp::Checkpoint,
                    ..
                } => PlacedKind::Checkpoint,
                ParsedPayload::Op { .. } => PlacedKind::Applied,
            };
            state.ancestry.place_event(
                id,
                Some(record.replica),
                record.deps.clone(),
                content_digest,
                initial_kind,
                &mut state.scratch,
            );
            match &record.payload {
                ParsedPayload::Flaw { target, reason } => {
                    state.diagnostics.push(BoardDiagnostic {
                        kind: TroubleKind::Flaw,
                        event: Some(id),
                        target: *target,
                        origin: Some(origin.render()),
                        problem: reason.clone(),
                    });
                }
                ParsedPayload::Op {
                    actor,
                    op,
                    degraded_await,
                } => {
                    if let Some(reason) = degraded_await {
                        state.diagnostics.push(BoardDiagnostic {
                            kind: TroubleKind::Flaw,
                            event: Some(id),
                            target: op_target(id, op),
                            origin: Some(origin.render()),
                            problem: reason.clone(),
                        });
                    }
                    let mut ctx = ApplyContext {
                        ancestry: &state.ancestry,
                        threads: &mut state.threads,
                        linear_tip: &mut state.linear_tip,
                        messages: &mut state.messages,
                        status_candidates: &mut state.status_candidates,
                        kind_candidates: &mut state.kind_candidates,
                        retract_candidates: &mut state.retract_candidates,
                    };
                    if let Err(problem) = apply_op(id, actor, op, &mut ctx) {
                        let target = op_target(id, op);
                        state.ancestry.mark_flaw(id, target);
                        state.diagnostics.push(BoardDiagnostic {
                            kind: TroubleKind::Flaw,
                            event: Some(id),
                            target,
                            origin: Some(origin.render()),
                            problem,
                        });
                    }
                }
            }
        }
    }
}

fn detect_chain_breaks(
    replica_order: &BTreeMap<ReplicaId, Vec<EventId>>,
    ancestry: &BoardAncestry,
    diagnostics: &mut Vec<BoardDiagnostic>,
) -> (
    BTreeMap<ReplicaId, EventId>,
    BTreeMap<ReplicaId, Vec<EventId>>,
) {
    let mut replica_last = BTreeMap::new();
    let mut chain_breaks: BTreeMap<ReplicaId, Vec<EventId>> = BTreeMap::new();
    for (&replica, ids) in replica_order {
        if let Some(&last) = ids.last() {
            replica_last.insert(replica, last);
        }
        let mut seen_breaks = BTreeSet::new();
        for pair in ids.windows(2) {
            let [prev, curr] = pair else {
                continue;
            };
            if ancestry.contains(*curr)
                && (!ancestry.contains(*prev) || !ancestry.reaches(*curr, *prev))
                && seen_breaks.insert(*curr)
            {
                chain_breaks.entry(replica).or_default().push(*curr);
                diagnostics.push(BoardDiagnostic {
                    kind: TroubleKind::Flaw,
                    event: Some(*curr),
                    target: None,
                    origin: None,
                    problem: format!(
                        "journal chain broken at {curr} on replica {replica} (does not reach {prev})"
                    ),
                });
            }
        }
    }
    (replica_last, chain_breaks)
}

fn settle_home_records<'a>(
    home_records: &'a BTreeMap<EventId, Vec<HomeEntry>>,
    diagnostics: &mut Vec<BoardDiagnostic>,
) -> BTreeMap<EventId, SettledRecord<'a>> {
    let mut settled = BTreeMap::new();
    for (&id, entries) in home_records {
        if let [(record, origin)] = entries.as_slice() {
            settled.insert(id, SettledRecord::Unique { record, origin });
            continue;
        }
        let mut sorted: Vec<_> = entries.iter().collect();
        sorted.sort_unstable_by(|a, b| a.0.raw.cmp(&b.0.raw));
        // Identical records use the lexically first rendered path and line as their origin.
        let distinct: Vec<_> = sorted
            .chunk_by(|a, b| a.0.raw == b.0.raw)
            .filter_map(|group| {
                group
                    .iter()
                    .copied()
                    .min_by_key(|(_, origin)| origin.render())
            })
            .collect();
        match distinct.as_slice() {
            [] => {}
            [(record, origin)] => {
                settled.insert(id, SettledRecord::Unique { record, origin });
            }
            variants => {
                let origin = variants.first().map(|(_, origin)| origin.render());
                diagnostics.push(BoardDiagnostic {
                    kind: TroubleKind::Quarantined,
                    event: Some(id),
                    target: None,
                    origin,
                    problem: format!(
                        "conflicting home records for event {id} ({} distinct variants)",
                        variants.len()
                    ),
                });
                let deps = intersect_deps(variants);
                let raw_slices: Vec<&[u8]> = variants
                    .iter()
                    .map(|(record, _)| record.raw.as_slice())
                    .collect();
                let content_digest = stand_in_content_digest(&raw_slices);
                let first_replica = variants[0].0.replica;
                let replica = variants
                    .iter()
                    .all(|(record, _)| record.replica == first_replica)
                    .then_some(first_replica);
                settled.insert(
                    id,
                    SettledRecord::StandIn {
                        replica,
                        deps,
                        content_digest,
                    },
                );
            }
        }
    }
    settled
}

fn intersect_deps(variants: &[&HomeEntry]) -> Box<[EventId]> {
    let Some((first, _)) = variants.first() else {
        return Box::new([]);
    };
    let mut common: Vec<EventId> = first.deps.to_vec();
    for (variant, _) in variants.iter().skip(1) {
        common.retain(|dep| variant.deps.binary_search(dep).is_ok());
    }
    common.into_boxed_slice()
}

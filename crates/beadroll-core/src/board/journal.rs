use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};

use super::ancestry::{BoardAncestry, ClockScratch, PlacedKind};
use super::apply::{ApplyContext, apply_op, op_target};
use super::digest::{normal_content_digest, stand_in_content_digest};
use super::event::{BoardDiagnostic, BoardOp, TroubleKind};
use super::parse::{ParsedHomeRecord, ParsedLine, ParsedPayload, parse_board_line};
use super::state::{BoardMessage, BoardProjection, BoardThread};
use crate::id::{EventId, ReplicaId};

#[derive(Clone, Debug, Default)]
pub struct BoardJournal {
    home_records: BTreeMap<EventId, Vec<(ParsedHomeRecord, String)>>,
    replica_order: BTreeMap<ReplicaId, Vec<EventId>>,
    replica_seen: BTreeMap<ReplicaId, BTreeSet<EventId>>,
    invalid_diagnostics: Vec<BoardDiagnostic>,
}

enum SettledRecord {
    Unique {
        record: Box<ParsedHomeRecord>,
        origin: String,
    },
    StandIn {
        id: EventId,
        replica: Option<ReplicaId>,
        deps: Box<[EventId]>,
        content_digest: [u8; 32],
    },
}

impl SettledRecord {
    fn id(&self) -> EventId {
        match self {
            Self::Unique { record, .. } => record.id,
            Self::StandIn { id, .. } => *id,
        }
    }

    fn deps(&self) -> &[EventId] {
        match self {
            Self::Unique { record, .. } => &record.deps,
            Self::StandIn { deps, .. } => deps,
        }
    }
}

struct ReplayState {
    ancestry: BoardAncestry,
    scratch: ClockScratch,
    threads: BTreeMap<EventId, BoardThread>,
    msg_heads: BTreeMap<EventId, Vec<EventId>>,
    messages: BTreeMap<EventId, BoardMessage>,
    diagnostics: Vec<BoardDiagnostic>,
}

impl BoardJournal {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_segment(&mut self, data: &[u8], segment_replica: ReplicaId, origin: &str) {
        for (line_idx, raw_line) in data.split(|b| *b == b'\n').enumerate() {
            let line_origin = format!("{origin}:{}", line_idx + 1);
            match parse_board_line(raw_line, segment_replica) {
                ParsedLine::Blank => {}
                ParsedLine::Invalid { event, problem } => {
                    self.invalid_diagnostics.push(BoardDiagnostic {
                        kind: TroubleKind::Invalid,
                        event,
                        target: None,
                        origin: Some(line_origin),
                        problem,
                    });
                }
                ParsedLine::Home(record) => {
                    let record = *record;
                    let seen = self.replica_seen.entry(segment_replica).or_default();
                    if seen.insert(record.id) {
                        self.replica_order
                            .entry(segment_replica)
                            .or_default()
                            .push(record.id);
                    }
                    self.home_records
                        .entry(record.id)
                        .or_default()
                        .push((record, line_origin));
                }
            }
        }
    }

    pub fn replay(&self) -> BoardProjection {
        let mut diagnostics = self.invalid_diagnostics.clone();
        let mut settled = settle_home_records(&self.home_records, &mut diagnostics);
        let ordered = order_settled(&mut settled);
        self.replay_ordered(&settled, &ordered, diagnostics)
    }

    #[cfg(test)]
    pub(crate) fn replay_with_order(&self, custom_order: &[EventId]) -> BoardProjection {
        let mut diagnostics = self.invalid_diagnostics.clone();
        let settled = settle_home_records(&self.home_records, &mut diagnostics);
        self.replay_ordered(&settled, custom_order, diagnostics)
    }

    fn replay_ordered(
        &self,
        settled: &BTreeMap<EventId, SettledRecord>,
        ordered: &[EventId],
        diagnostics: Vec<BoardDiagnostic>,
    ) -> BoardProjection {
        let mut state = ReplayState {
            ancestry: BoardAncestry::default(),
            scratch: ClockScratch::default(),
            threads: BTreeMap::new(),
            msg_heads: BTreeMap::new(),
            messages: BTreeMap::new(),
            diagnostics,
        };

        for &id in ordered {
            if let Some(item) = settled.get(&id) {
                place_and_apply_record(id, item, &mut state);
            }
        }

        state.ancestry.finalize_frontier();
        for thread in state.threads.values_mut() {
            if thread.had_branch {
                thread.message_order = state.ancestry.poset_order(&thread.message_order);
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

fn place_and_apply_record(id: EventId, item: &SettledRecord, state: &mut ReplayState) {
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
                        origin: Some(origin.clone()),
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
                            origin: Some(origin.clone()),
                            problem: reason.clone(),
                        });
                    }
                    let mut ctx = ApplyContext {
                        ancestry: &state.ancestry,
                        threads: &mut state.threads,
                        msg_heads: &mut state.msg_heads,
                        messages: &mut state.messages,
                    };
                    if let Err(problem) = apply_op(id, actor, op, &mut ctx) {
                        let target = op_target(id, op);
                        state.ancestry.mark_flaw(id, target);
                        state.diagnostics.push(BoardDiagnostic {
                            kind: TroubleKind::Flaw,
                            event: Some(id),
                            target,
                            origin: Some(origin.clone()),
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
        for pair in ids.windows(2) {
            let [prev, curr] = pair else {
                continue;
            };
            if ancestry.contains(*curr)
                && (!ancestry.contains(*prev) || !ancestry.reaches(*curr, *prev))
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

fn settle_home_records(
    home_records: &BTreeMap<EventId, Vec<(ParsedHomeRecord, String)>>,
    diagnostics: &mut Vec<BoardDiagnostic>,
) -> BTreeMap<EventId, SettledRecord> {
    let mut settled = BTreeMap::new();
    for (&id, entries) in home_records {
        let mut sorted: Vec<&(ParsedHomeRecord, String)> = entries.iter().collect();
        sorted.sort_unstable_by(|a, b| a.0.raw.cmp(&b.0.raw).then_with(|| a.1.cmp(&b.1)));
        let mut distinct: Vec<&(ParsedHomeRecord, String)> = Vec::new();
        for entry in sorted {
            if distinct.last().is_none_or(|prev| prev.0.raw != entry.0.raw) {
                distinct.push(entry);
            }
        }
        match distinct.as_slice() {
            [] => {}
            [(record, origin)] => {
                settled.insert(
                    id,
                    SettledRecord::Unique {
                        record: Box::new(record.clone()),
                        origin: origin.clone(),
                    },
                );
            }
            variants => {
                let origin = variants.first().map(|(_, o)| o.clone());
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
                        id,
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

fn intersect_deps(variants: &[&(ParsedHomeRecord, String)]) -> Box<[EventId]> {
    let Some((first, _)) = variants.first() else {
        return Box::new([]);
    };
    let mut common: Vec<EventId> = first.deps.to_vec();
    for (variant, _) in variants.iter().skip(1) {
        common.retain(|dep| variant.deps.binary_search(dep).is_ok());
    }
    common.into_boxed_slice()
}

fn order_settled(settled: &mut BTreeMap<EventId, SettledRecord>) -> Vec<EventId> {
    let mut ordered = kahn_pass(settled);
    let placed: BTreeSet<EventId> = ordered.iter().copied().collect();
    let cyclic_stand_ins: Vec<EventId> = settled
        .values()
        .filter(|rec| matches!(rec, SettledRecord::StandIn { .. }))
        .map(SettledRecord::id)
        .filter(|id| !placed.contains(id) && !reaches_missing_dep(*id, settled))
        .collect();
    if !cyclic_stand_ins.is_empty() {
        for id in cyclic_stand_ins {
            if let Some(SettledRecord::StandIn { deps, .. }) = settled.get_mut(&id) {
                *deps = Box::new([]);
            }
        }
        ordered = kahn_pass(settled);
    }
    ordered
}

fn reaches_missing_dep(start: EventId, settled: &BTreeMap<EventId, SettledRecord>) -> bool {
    let mut visited = BTreeSet::new();
    let mut stack = vec![start];
    while let Some(id) = stack.pop() {
        if !visited.insert(id) {
            continue;
        }
        let Some(rec) = settled.get(&id) else {
            return true;
        };
        for &dep in rec.deps() {
            if !settled.contains_key(&dep) {
                return true;
            }
            if !visited.contains(&dep) {
                stack.push(dep);
            }
        }
    }
    false
}

fn kahn_pass(settled: &BTreeMap<EventId, SettledRecord>) -> Vec<EventId> {
    let mut in_deg: BTreeMap<EventId, usize> = BTreeMap::new();
    let mut dependents: BTreeMap<EventId, Vec<EventId>> = BTreeMap::new();
    let mut ready: BinaryHeap<Reverse<EventId>> = BinaryHeap::new();

    for (&id, rec) in settled {
        let deps = rec.deps();
        if deps.iter().any(|dep| !settled.contains_key(dep)) {
            continue;
        }
        in_deg.insert(id, deps.len());
        if deps.is_empty() {
            ready.push(Reverse(id));
        } else {
            for &dep in deps {
                dependents.entry(dep).or_default().push(id);
            }
        }
    }

    let mut ordered = Vec::with_capacity(in_deg.len());
    while let Some(Reverse(id)) = ready.pop() {
        ordered.push(id);
        if let Some(children) = dependents.get(&id) {
            for &child in children {
                if let Some(deg) = in_deg.get_mut(&child) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        ready.push(Reverse(child));
                    }
                }
            }
        }
    }
    ordered
}

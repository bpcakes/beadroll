use std::collections::{BTreeMap, BTreeSet};

use super::super::ancestry::PlacedKind;
use super::super::digest::normal_content_digest;
use super::super::event::{ActorMeta, BoardEvent, BoardOp, encode_board_event};
use super::super::parse::{ParsedHomeRecord, ParsedLine, ParsedPayload, parse_board_line};
use super::super::state::BoardProjection;
use super::QuarantinedLine;
use super::dag::select_causal_chain;
use super::diff::{CandidateLine, CandidateOrigin, ReplicaSegmentDiff};
use super::history::{BoardHistoricalGraph, CycleBarriers};
use crate::id::{EventId, ReplicaId};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DepCapacity {
    Any,
    ZeroDepsOnly,
}

pub(super) struct SettledCandidate {
    pub(super) id: EventId,
    pub(super) actor: ActorMeta,
    pub(super) op: BoardOp,
    pub(super) dep_capacity: DepCapacity,
    pub(super) degraded_await: Option<String>,
    pub(super) file: String,
    pub(super) raw: Vec<u8>,
    pub(super) origin: CandidateOrigin,
}

pub(super) struct SettledCandidates {
    pub(super) chain: Vec<SettledCandidate>,
    pub(super) candidate_ids: BTreeSet<EventId>,
    pub(super) barriers: CycleBarriers,
    pub(super) quarantined: Vec<QuarantinedLine>,
}

struct HomeVariant {
    record: ParsedHomeRecord,
    digest: [u8; 32],
    file: String,
    raw: Vec<u8>,
    origin: CandidateOrigin,
}

pub(super) fn settle_and_select_chain(
    surviving: &BoardProjection,
    old_replica: ReplicaId,
    new_replica: ReplicaId,
    diff: &ReplicaSegmentDiff,
    history: &mut BoardHistoricalGraph,
) -> SettledCandidates {
    let mut quarantined = Vec::new();
    let mut seen_order: Vec<EventId> = Vec::new();
    let mut home_by_id: BTreeMap<EventId, BTreeMap<[u8; 32], HomeVariant>> = BTreeMap::new();

    for line in diff.published_lines.iter().chain(&diff.suffix_lines) {
        record_candidate_line(
            line,
            old_replica,
            history,
            &mut seen_order,
            &mut home_by_id,
            &mut quarantined,
        );
    }

    // Single O(H) cycle analysis across local, archive, and post-merge barriers before admission.
    let barriers = history.cycle_barriers_for(surviving);

    let mut recoverable = Vec::new();
    let mut candidate_ids = BTreeSet::new();

    for id in seen_order {
        let Some(variant_map) = home_by_id.remove(&id) else {
            continue;
        };
        let is_stand_in = surviving
            .ancestry()
            .get(id)
            .is_some_and(|placed| placed.kind == PlacedKind::StandIn);
        let has_conflict = variant_map.len() > 1
            || is_stand_in
            || variant_map
                .values()
                .next()
                .is_some_and(|v| history.has_conflict_with(id, &v.record.raw, v.digest));
        if has_conflict {
            quarantine_conflicting_variants(
                id,
                variant_map.into_values().collect(),
                surviving,
                history,
                &mut quarantined,
            );
            continue;
        }
        let Some(mut variant) = variant_map.into_values().next() else {
            continue;
        };

        // Already-placed events in `surviving`:
        // - PublishedPrefix remains physically on `old_replica` -> never re-emit.
        // - UnpublishedSuffix: skip if verified surviving OR byte-identical to the remote home
        //   record (e.g., rotated segment boundary); otherwise quarantine instead of duplicating
        //   or resurrecting a conflicting record under a fresh EventId.
        if surviving.ancestry().contains(id) {
            match variant.origin {
                CandidateOrigin::PublishedPrefix => continue,
                CandidateOrigin::UnpublishedSuffix => {
                    if history.is_verified_surviving(id, surviving)
                        || history.has_remote_exact_match(id, &variant.record.raw, variant.digest)
                    {
                        continue;
                    }
                    quarantined.push(QuarantinedLine {
                        file: variant.file,
                        event_id: Some(id),
                        raw: variant.raw,
                        reason: "event id already placed in surviving board with unverified or differing content"
                            .to_owned(),
                    });
                    continue;
                }
            }
        } else if variant.origin == CandidateOrigin::UnpublishedSuffix
            && history.has_remote_exact_match(id, &variant.record.raw, variant.digest)
        {
            // A rotated pending event whose exact copy is already present on remote `old_replica`
            // carries the same future-duplicate caveat as a published-prefix pending event.
            variant.origin = CandidateOrigin::PublishedPrefix;
        }

        candidate_ids.insert(id);
        admit_unique_variant(
            id,
            new_replica,
            variant,
            surviving,
            &barriers,
            &mut recoverable,
            &mut quarantined,
        );
    }

    let chain = select_causal_chain(recoverable, surviving, history, &barriers, &mut quarantined);
    SettledCandidates {
        chain,
        candidate_ids,
        barriers,
        quarantined,
    }
}

fn quarantine_conflicting_variants(
    id: EventId,
    variants: Vec<HomeVariant>,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
    quarantined: &mut Vec<QuarantinedLine>,
) {
    if history.is_verified_surviving(id, surviving) {
        return;
    }
    let in_surviving = surviving.ancestry().contains(id);
    for variant in variants {
        if variant.origin == CandidateOrigin::UnpublishedSuffix || !in_surviving {
            quarantined.push(QuarantinedLine {
                file: variant.file,
                event_id: Some(id),
                raw: variant.raw,
                reason: "conflicting home records share event id".to_owned(),
            });
        }
    }
}

fn admit_unique_variant(
    id: EventId,
    new_replica: ReplicaId,
    variant: HomeVariant,
    surviving: &BoardProjection,
    barriers: &CycleBarriers,
    recoverable: &mut Vec<SettledCandidate>,
    quarantined: &mut Vec<QuarantinedLine>,
) {
    if barriers.is_blocked(id) {
        if variant.origin == CandidateOrigin::UnpublishedSuffix
            || !surviving.ancestry().contains(id)
        {
            quarantined.push(QuarantinedLine {
                file: variant.file,
                event_id: Some(id),
                raw: variant.raw,
                reason: "event has a causal dependency cycle".to_owned(),
            });
        }
        return;
    }
    match variant.record.payload {
        ParsedPayload::Flaw { reason, .. } => {
            if variant.origin == CandidateOrigin::UnpublishedSuffix
                || !surviving.ancestry().contains(id)
            {
                quarantined.push(QuarantinedLine {
                    file: variant.file,
                    event_id: Some(id),
                    raw: variant.raw,
                    reason,
                });
            }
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
            // Preflight writer-side encoding limits (e.g., 32-handle awaiting cap and max line
            // size) using valid UUIDv7 probe IDs distinct from all op targets before DAG scoring.
            let (probe_id, dep_probe_id) = probe_ids_avoiding(&op);
            let probe_zero = BoardEvent {
                id: probe_id,
                replica: new_replica,
                deps: Vec::new(),
                actor: actor.clone(),
                op: op.clone(),
            };
            if let Err(err) = encode_board_event(&probe_zero) {
                quarantined.push(QuarantinedLine {
                    file: variant.file,
                    event_id: Some(id),
                    raw: variant.raw,
                    reason: format!("could not re-encode recovered event: {err}"),
                });
                return;
            }
            let probe_one = BoardEvent {
                id: probe_id,
                replica: new_replica,
                deps: vec![dep_probe_id],
                actor: actor.clone(),
                op: op.clone(),
            };
            let dep_capacity = if encode_board_event(&probe_one).is_ok() {
                DepCapacity::Any
            } else {
                DepCapacity::ZeroDepsOnly
            };
            recoverable.push(SettledCandidate {
                id,
                actor,
                op,
                dep_capacity,
                degraded_await,
                file: variant.file,
                raw: variant.raw,
                origin: variant.origin,
            });
        }
    }
}

fn record_candidate_line(
    line: &CandidateLine,
    old_replica: ReplicaId,
    history: &mut BoardHistoricalGraph,
    seen_order: &mut Vec<EventId>,
    home_by_id: &mut BTreeMap<EventId, BTreeMap<[u8; 32], HomeVariant>>,
    quarantined: &mut Vec<QuarantinedLine>,
) {
    match parse_board_line(&line.raw, old_replica) {
        ParsedLine::Blank => {}
        ParsedLine::Invalid { event, problem } => {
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
            history.record_local_line(old_replica, &line.raw);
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
                return;
            }
            entry.insert(
                digest,
                HomeVariant {
                    record,
                    digest,
                    file: line.file.clone(),
                    raw: line.raw.clone(),
                    origin: line.origin,
                },
            );
        }
    }
}

fn probe_ids_avoiding(op: &BoardOp) -> (EventId, EventId) {
    let targets: [Option<EventId>; 2] = match op {
        BoardOp::ThreadOpen { .. } | BoardOp::Checkpoint => [None, None],
        BoardOp::MessageAdd {
            thread_uid,
            reply_to,
            ..
        } => [Some(*thread_uid), *reply_to],
        BoardOp::ThreadStatus { thread_uid, .. } | BoardOp::ThreadAwait { thread_uid, .. } => {
            [Some(*thread_uid), None]
        }
        BoardOp::MessageRetract { message_uid, .. } => [Some(*message_uid), None],
    };
    let mut picked = [EventId::from_u128(0); 2];
    let mut count = 0usize;
    for seq in 1u128..=8 {
        let candidate = EventId::from_u128(0x0195_0000_0000_7000_8000_0000_0000_0000 | seq);
        if targets.iter().flatten().all(|&t| t != candidate) {
            picked[count] = candidate;
            count += 1;
            if count == 2 {
                break;
            }
        }
    }
    (picked[0], picked[1])
}

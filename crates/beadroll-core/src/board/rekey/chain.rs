use std::collections::{BTreeMap, BTreeSet};

use super::super::ancestry::PlacedKind;
use super::super::digest::normal_content_digest;
use super::super::event::{ActorMeta, BoardOp};
use super::super::parse::{ParsedHomeRecord, ParsedLine, ParsedPayload, parse_board_line};
use super::super::state::BoardProjection;
use super::QuarantinedLine;
use super::dag::select_causal_chain;
use super::diff::{CandidateLine, CandidateOrigin, ReplicaSegmentDiff};
use super::history::BoardHistoricalGraph;
use crate::id::{EventId, ReplicaId};

pub(super) struct SettledCandidate {
    pub(super) id: EventId,
    pub(super) deps: Box<[EventId]>,
    pub(super) actor: ActorMeta,
    pub(super) op: BoardOp,
    pub(super) degraded_await: Option<String>,
    pub(super) file: String,
    pub(super) raw: Vec<u8>,
    pub(super) origin: CandidateOrigin,
}

pub(super) struct SettledCandidates {
    pub(super) chain: Vec<SettledCandidate>,
    pub(super) candidate_ids: BTreeSet<EventId>,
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
    diff: &ReplicaSegmentDiff,
    history: &mut BoardHistoricalGraph,
) -> SettledCandidates {
    let mut quarantined = Vec::new();
    let mut seen_order: Vec<EventId> = Vec::new();
    let mut home_by_id: BTreeMap<EventId, Vec<HomeVariant>> = BTreeMap::new();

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

    let mut recoverable = Vec::new();
    let mut candidate_ids = BTreeSet::new();

    for id in seen_order {
        let Some(variants) = home_by_id.remove(&id) else {
            continue;
        };
        let is_stand_in = surviving
            .ancestry()
            .get(id)
            .is_some_and(|placed| placed.kind == PlacedKind::StandIn);
        if variants.len() > 1 || history.has_local_conflict(id) || is_stand_in {
            quarantine_conflicting_variants(id, variants, surviving, history, &mut quarantined);
            continue;
        }
        let Some(variant) = variants.into_iter().next() else {
            continue;
        };
        // Separate publication dedup from ancestry verification: already-placed published events
        // remain on `old_replica` and must never be re-emitted; unpublished suffix events are
        // skipped only when verified identical in `surviving` (e.g., rotated segment boundary).
        let already_present = match variant.origin {
            CandidateOrigin::PublishedPrefix => surviving.ancestry().contains(id),
            CandidateOrigin::UnpublishedSuffix => history.is_verified_surviving(id, surviving),
        };
        if already_present {
            continue;
        }
        candidate_ids.insert(id);
        admit_unique_variant(
            id,
            variant,
            surviving,
            history,
            &mut recoverable,
            &mut quarantined,
        );
    }

    let chain = select_causal_chain(recoverable, surviving, history, &mut quarantined);
    SettledCandidates {
        chain,
        candidate_ids,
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
    variant: HomeVariant,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
    recoverable: &mut Vec<SettledCandidate>,
    quarantined: &mut Vec<QuarantinedLine>,
) {
    if history.reaches(id, id) {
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
            recoverable.push(SettledCandidate {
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

fn record_candidate_line(
    line: &CandidateLine,
    old_replica: ReplicaId,
    history: &mut BoardHistoricalGraph,
    seen_order: &mut Vec<EventId>,
    home_by_id: &mut BTreeMap<EventId, Vec<HomeVariant>>,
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
                Vec::new()
            });
            if let Some(existing) = entry
                .iter_mut()
                .find(|v| v.digest == digest && v.record.raw == record.raw)
            {
                if line.origin == CandidateOrigin::PublishedPrefix {
                    existing.origin = CandidateOrigin::PublishedPrefix;
                }
                return;
            }
            entry.push(HomeVariant {
                record,
                digest,
                file: line.file.clone(),
                raw: line.raw.clone(),
                origin: line.origin,
            });
        }
    }
}

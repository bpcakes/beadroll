use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};

use super::super::digest::normal_content_digest;
use super::super::event::{ActorMeta, BoardOp};
use super::super::parse::{ParsedHomeRecord, ParsedLine, ParsedPayload, parse_board_line};
use super::super::state::BoardProjection;
use super::QuarantinedLine;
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
        if variants.len() > 1 {
            if !history.is_verified_surviving(id, surviving) {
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
            continue;
        }
        let Some(variant) = variants.into_iter().next() else {
            continue;
        };
        if history.is_verified_surviving(id, surviving) {
            continue;
        }
        candidate_ids.insert(id);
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

    let chain = select_causal_chain(recoverable, history, &mut quarantined);
    SettledCandidates {
        chain,
        candidate_ids,
        quarantined,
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

fn select_causal_chain(
    mut candidates: Vec<SettledCandidate>,
    history: &mut BoardHistoricalGraph,
    quarantined: &mut Vec<QuarantinedLine>,
) -> Vec<SettledCandidate> {
    if candidates.len() <= 1 || is_strictly_linear(&candidates, history) {
        return candidates;
    }

    // Broken own chain: compute induced causal DAG on candidates, pick the longest causal chain
    // (tie-breaking by larger tip EventId), and quarantine concurrent off-chain branches so rekey
    // never fabricates causal edges between concurrent operations.
    let dag = build_candidate_dag(&candidates, history);
    let chosen_indices = longest_chain_indices(&candidates, &dag);
    let chosen_set: BTreeSet<usize> = chosen_indices.iter().copied().collect();

    let mut slots: Vec<Option<SettledCandidate>> = candidates.drain(..).map(Some).collect();
    for (idx, slot) in slots.iter_mut().enumerate() {
        if !chosen_set.contains(&idx)
            && let Some(cand) = slot.take()
        {
            quarantined.push(QuarantinedLine {
                file: cand.file,
                event_id: Some(cand.id),
                raw: cand.raw,
                reason: "concurrent broken own-chain branch quarantined to preserve causal partial order"
                    .to_owned(),
            });
        }
    }

    chosen_indices
        .into_iter()
        .filter_map(|idx| slots[idx].take())
        .collect()
}

fn is_strictly_linear(candidates: &[SettledCandidate], history: &mut BoardHistoricalGraph) -> bool {
    (1..candidates.len()).all(|idx| history.reaches(candidates[idx].id, candidates[idx - 1].id))
}

struct CandidateDag {
    parents: Vec<Vec<usize>>,
    topo: Vec<usize>,
}

fn build_candidate_dag(
    candidates: &[SettledCandidate],
    history: &mut BoardHistoricalGraph,
) -> CandidateDag {
    let n = candidates.len();
    let mut parents: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut indegree: Vec<usize> = vec![0; n];

    for (j, cand_j) in candidates.iter().enumerate() {
        let past = history.collect_reachable_past(&cand_j.deps);
        for (i, cand_i) in candidates.iter().enumerate() {
            if i != j && past.contains(&cand_i.id) {
                parents[j].push(i);
                children[i].push(j);
                indegree[j] += 1;
            }
        }
    }

    let mut ready: BinaryHeap<Reverse<(EventId, usize)>> = BinaryHeap::new();
    for (idx, &deg) in indegree.iter().enumerate() {
        if deg == 0 {
            ready.push(Reverse((candidates[idx].id, idx)));
        }
    }
    let mut topo = Vec::with_capacity(n);
    while let Some(Reverse((_, u))) = ready.pop() {
        topo.push(u);
        for &v in &children[u] {
            indegree[v] -= 1;
            if indegree[v] == 0 {
                ready.push(Reverse((candidates[v].id, v)));
            }
        }
    }
    CandidateDag { parents, topo }
}

fn longest_chain_indices(candidates: &[SettledCandidate], dag: &CandidateDag) -> Vec<usize> {
    let n = candidates.len();
    let mut best_len: Vec<usize> = vec![0; n];
    let mut best_prev: Vec<Option<usize>> = vec![None; n];
    let mut best_tip: Option<usize> = None;

    for &u in &dag.topo {
        let (len, prev) = best_parent_for(&dag.parents[u], &best_len, candidates);
        best_len[u] = len;
        best_prev[u] = prev;
        let tip_better = best_tip.is_none_or(|cur| {
            len > best_len[cur] || (len == best_len[cur] && candidates[u].id > candidates[cur].id)
        });
        if tip_better {
            best_tip = Some(u);
        }
    }

    let mut chosen = Vec::new();
    let mut cursor = best_tip;
    while let Some(idx) = cursor {
        chosen.push(idx);
        cursor = best_prev[idx];
    }
    chosen.reverse();
    chosen
}

fn best_parent_for(
    parents: &[usize],
    best_len: &[usize],
    candidates: &[SettledCandidate],
) -> (usize, Option<usize>) {
    let mut len = 1usize;
    let mut prev: Option<usize> = None;
    for &p in parents {
        let cand_len = best_len[p] + 1;
        let better = prev.is_none_or(|cur_p| {
            cand_len > len || (cand_len == len && candidates[p].id > candidates[cur_p].id)
        });
        if better {
            len = cand_len;
            prev = Some(p);
        }
    }
    (len, prev)
}

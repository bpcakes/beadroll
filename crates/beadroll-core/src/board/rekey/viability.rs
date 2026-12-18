use std::collections::{BTreeMap, BTreeSet};

use super::super::event::BoardOp;
use super::super::state::BoardProjection;
use super::chain::SettledCandidate;
use super::dag::{ConnectorDag, DagNodeKind};
use super::history::BoardHistoricalGraph;
use crate::id::EventId;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum NodeViability {
    Viable,
    Unviable,
}

pub(super) fn compute_candidate_viability(
    candidates: &[SettledCandidate],
    dag: &ConnectorDag,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
) -> Vec<NodeViability> {
    let mut viable = vec![NodeViability::Unviable; candidates.len()];
    let mut viable_threads: BTreeSet<EventId> = BTreeSet::new();
    let mut viable_messages: BTreeMap<EventId, EventId> = BTreeMap::new();

    for &node in &dag.topo {
        let DagNodeKind::Candidate(u) = dag.node_kinds[node] else {
            continue;
        };
        let cand = &candidates[u];
        let ok = match &cand.op {
            BoardOp::ThreadOpen { .. } => true,
            BoardOp::MessageAdd {
                thread_uid,
                reply_to,
                ..
            } => {
                let thread_ok =
                    target_thread_viable(*thread_uid, cand.id, &viable_threads, surviving, history);
                let reply_ok = reply_to.is_none_or(|rt| {
                    target_reply_viable(
                        rt,
                        *thread_uid,
                        cand.id,
                        &viable_messages,
                        surviving,
                        history,
                    )
                });
                thread_ok && reply_ok
            }
            BoardOp::ThreadStatus { thread_uid, .. } | BoardOp::ThreadAwait { thread_uid, .. } => {
                target_thread_viable(*thread_uid, cand.id, &viable_threads, surviving, history)
            }
            BoardOp::MessageRetract { message_uid, .. } => {
                target_message_viable(*message_uid, cand.id, &viable_messages, surviving, history)
            }
            BoardOp::Checkpoint => false,
        };
        if ok {
            viable[u] = NodeViability::Viable;
            match &cand.op {
                BoardOp::ThreadOpen { .. } => {
                    viable_threads.insert(cand.id);
                    viable_messages.insert(cand.id, cand.id);
                }
                BoardOp::MessageAdd { thread_uid, .. } => {
                    viable_messages.insert(cand.id, *thread_uid);
                }
                _ => {}
            }
        }
    }
    viable
}

fn target_thread_viable(
    thread_uid: EventId,
    cand_id: EventId,
    viable_threads: &BTreeSet<EventId>,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
) -> bool {
    if !history.reaches(cand_id, thread_uid) {
        return false;
    }
    viable_threads.contains(&thread_uid)
        || (surviving.thread(thread_uid).is_some()
            && history.is_verified_surviving(thread_uid, surviving))
}

fn target_message_viable(
    msg_uid: EventId,
    cand_id: EventId,
    viable_messages: &BTreeMap<EventId, EventId>,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
) -> bool {
    if !history.reaches(cand_id, msg_uid) {
        return false;
    }
    viable_messages.contains_key(&msg_uid)
        || (surviving.message(msg_uid).is_some()
            && history.is_verified_surviving(msg_uid, surviving))
}

fn target_reply_viable(
    reply_uid: EventId,
    thread_uid: EventId,
    cand_id: EventId,
    viable_messages: &BTreeMap<EventId, EventId>,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
) -> bool {
    if !history.reaches(cand_id, reply_uid) {
        return false;
    }
    viable_messages.get(&reply_uid) == Some(&thread_uid)
        || (surviving
            .message(reply_uid)
            .is_some_and(|m| m.thread_uid == thread_uid)
            && history.is_verified_surviving(reply_uid, surviving))
}

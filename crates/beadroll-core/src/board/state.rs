use std::collections::{BTreeMap, BTreeSet};

use super::ancestry::{BoardAncestry, BoardChainId};
use super::awaiting::{
    ActionableSummary, AwaitOpKind, AwaitOpRecord, ThreadAwaiting, recompute_awaiting,
};
use super::digest::Digest128;
use super::event::{ActorMeta, BoardDiagnostic, DEFAULT_THREAD_KIND, RetractState, ThreadStatus};
use super::grammar::{
    IdLookupError, REPLY_SHORT_ID_MIN_LEN, ShortIdTable, THREAD_SHORT_ID_MIN_LEN, TargetError,
    TargetMatch, is_valid_board_channel, looks_like_reply_id, looks_like_thread_id,
};
use crate::id::{EventId, ReplicaId};
use crate::state::IdMap;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusHead {
    pub status: ThreadStatus,
    pub reason: Option<String>,
    pub by: String,
    pub at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KindHead {
    pub kind: String,
    pub by: String,
    pub at_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MessageRetraction {
    pub event_id: EventId,
    pub message_uid: EventId,
    pub state: RetractState,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetractHead {
    pub state: RetractState,
    pub reason: Option<String>,
    pub by: String,
    pub at_ms: u64,
}

impl RetractHead {
    pub const fn is_retracted(&self) -> bool {
        self.state.is_retracted()
    }
}

pub fn kind_rank(kind: &str) -> u8 {
    match kind {
        "blocker" => 0,
        "approval" => 1,
        "decision" => 2,
        "question" => 3,
        _ => 4,
    }
}

pub(crate) type RegisterCandidates<H> = BTreeMap<BoardChainId, (u32, EventId, H)>;

pub(crate) fn record_register_candidate<H>(
    candidates: &mut RegisterCandidates<H>,
    id: EventId,
    head: H,
    ancestry: &BoardAncestry,
) {
    let Some(node) = ancestry.get(id) else {
        return;
    };
    match candidates.entry(node.chain) {
        std::collections::btree_map::Entry::Vacant(slot) => {
            slot.insert((node.pos, id, head));
        }
        std::collections::btree_map::Entry::Occupied(mut slot) => {
            if node.pos > slot.get().0 {
                slot.insert((node.pos, id, head));
            }
        }
    }
}

pub(crate) fn finalize_register<H>(
    candidates: RegisterCandidates<H>,
    ancestry: &BoardAncestry,
) -> IdMap<H> {
    if candidates.is_empty() {
        return IdMap::default();
    }
    if candidates.len() == 1 {
        return match candidates.into_iter().next() {
            Some((_, (_, id, head))) => IdMap::of(id, head),
            None => IdMap::default(),
        };
    }
    let mut survivors: Vec<(EventId, H)> = if candidates.len() <= 8 {
        let ids: Vec<EventId> = candidates.values().map(|&(_, id, _)| id).collect();
        candidates
            .into_iter()
            .filter_map(|(_, (_, id, head))| {
                let dominated = ids.iter().any(|&other| ancestry.reaches(other, id));
                (!dominated).then_some((id, head))
            })
            .collect()
    } else {
        let cover = ancestry.strict_past_clock(candidates.values().map(|&(_, id, _)| id));
        candidates
            .into_iter()
            .filter_map(|(chain, (pos, id, head))| {
                (!cover.reaches_chain_pos(ancestry, chain, pos)).then_some((id, head))
            })
            .collect()
    };
    survivors.sort_unstable_by_key(|(id, _)| *id);
    IdMap::from_ascending(survivors).unwrap_or_default()
}

#[derive(Clone, Debug, PartialEq)]
pub struct BoardMessage {
    pub uid: EventId,
    pub thread_uid: EventId,
    pub reply_to: Option<EventId>,
    pub actor: ActorMeta,
    pub at_ms: u64,
    pub body: String,
    pub mentions: Vec<String>,
    pub retract_heads: IdMap<RetractHead>,
}

impl BoardMessage {
    pub fn is_root(&self) -> bool {
        self.uid == self.thread_uid
    }

    pub fn retract_winner(&self) -> Option<(EventId, &RetractHead)> {
        self.retract_heads.last().map(|(&id, head)| (id, head))
    }

    pub fn is_retracted(&self) -> bool {
        self.retract_winner()
            .is_some_and(|(_, head)| head.is_retracted())
    }

    pub fn visible_body(&self) -> Option<&str> {
        (!self.is_retracted()).then_some(self.body.as_str())
    }

    pub fn visible_mentions(&self) -> &[String] {
        if self.is_retracted() {
            &[]
        } else {
            &self.mentions
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct BoardThread {
    pub uid: EventId,
    pub channel: String,
    pub opening_kind: String,
    pub message_order: Vec<EventId>,
    /// All applied withdrawals and restores in causal order, including superseded changes.
    pub retractions: Vec<MessageRetraction>,
    pub had_branch: bool,
    pub status_heads: IdMap<StatusHead>,
    pub kind_heads: IdMap<KindHead>,
    pub awaiting: ThreadAwaiting,
    pub await_ops: Vec<AwaitOpRecord>,
}

impl BoardThread {
    pub(crate) fn reordered_retraction_ids(
        &self,
        ancestry: &BoardAncestry,
    ) -> Option<Vec<EventId>> {
        if self
            .retractions
            .windows(2)
            .all(|pair| matches!(pair, [a, b] if ancestry.reaches(b.event_id, a.event_id)))
        {
            return None;
        }
        let ids: Vec<_> = self.retractions.iter().map(|op| op.event_id).collect();
        let ordered = ancestry.poset_order(&ids);
        (ordered != ids).then_some(ordered)
    }

    pub fn status_winner(&self) -> Option<(EventId, &StatusHead)> {
        self.status_heads.last().map(|(&id, head)| (id, head))
    }

    pub fn status(&self) -> ThreadStatus {
        self.status_winner()
            .map_or(ThreadStatus::Open, |(_, head)| head.status)
    }

    pub(super) fn await_op(&self, id: EventId) -> Option<&AwaitOpRecord> {
        let index = self
            .await_ops
            .binary_search_by_key(&id, |op| op.event_id)
            .ok()?;
        Some(&self.await_ops[index])
    }

    pub fn kind_change(&self, id: EventId) -> Option<&str> {
        if id == self.uid {
            return Some(&self.opening_kind);
        }
        match &self.await_op(id)?.kind {
            AwaitOpKind::ThreadAwait { kind, .. } => kind.as_deref(),
            _ => None,
        }
    }

    pub fn kind_winner(&self) -> Option<(EventId, &KindHead)> {
        self.kind_heads.last().map(|(&id, head)| (id, head))
    }

    pub fn kind(&self) -> &str {
        self.kind_winner()
            .map_or(DEFAULT_THREAD_KIND, |(_, head)| head.kind.as_str())
    }

    pub fn kind_rank(&self) -> u8 {
        kind_rank(self.kind())
    }

    pub fn recompute_awaiting(
        &mut self,
        messages: &BTreeMap<EventId, BoardMessage>,
        ancestry: &BoardAncestry,
    ) {
        let excluded = self.excluded_await_ops(messages);
        self.awaiting = recompute_awaiting(&self.await_ops, &excluded, ancestry);
    }

    pub(super) fn excluded_await_ops(
        &self,
        messages: &BTreeMap<EventId, BoardMessage>,
    ) -> BTreeSet<EventId> {
        let mut excluded = super::choice::mismatched_answers(self, messages);
        excluded.extend(
            self.message_order
                .iter()
                .copied()
                .filter(|uid| messages.get(uid).is_some_and(BoardMessage::is_retracted)),
        );
        excluded
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardCauses {
    pub frontier: Vec<EventId>,
    pub predecessor: Option<EventId>,
    pub predecessor_placed: bool,
    pub has_chain_break: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingItem {
    pub thread_uid: EventId,
    pub kind: String,
    pub kind_rank: u8,
    pub earliest_at_ms: u64,
    pub actionable: ActionableSummary,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BoardProjection {
    pub(crate) ancestry: BoardAncestry,
    pub(crate) history_digest: Digest128,
    pub(crate) pending: Vec<EventId>,
    pub(crate) replica_last: BTreeMap<ReplicaId, EventId>,
    pub(crate) chain_breaks: BTreeMap<ReplicaId, Vec<EventId>>,
    pub(crate) threads: BTreeMap<EventId, BoardThread>,
    pub(crate) messages: BTreeMap<EventId, BoardMessage>,
    pub(crate) diagnostics: Vec<BoardDiagnostic>,
    pub(crate) thread_ids: ShortIdTable,
    pub(crate) reply_ids: ShortIdTable,
}

impl BoardProjection {
    pub fn ancestry(&self) -> &BoardAncestry {
        &self.ancestry
    }

    pub fn history_digest(&self) -> Digest128 {
        self.history_digest
    }

    pub fn placed_frontier(&self) -> &[EventId] {
        self.ancestry.placed_frontier()
    }

    pub fn pending(&self) -> &[EventId] {
        &self.pending
    }

    pub fn replica_last(&self) -> &BTreeMap<ReplicaId, EventId> {
        &self.replica_last
    }

    pub fn chain_breaks(&self) -> &BTreeMap<ReplicaId, Vec<EventId>> {
        &self.chain_breaks
    }

    pub fn has_chain_break(&self, replica: ReplicaId) -> bool {
        self.chain_breaks
            .get(&replica)
            .is_some_and(|breaks| !breaks.is_empty())
    }

    pub fn causes_for(&self, replica: ReplicaId) -> BoardCauses {
        let predecessor = self.replica_last.get(&replica).copied();
        let predecessor_placed = predecessor.is_none_or(|id| self.ancestry.contains(id));
        BoardCauses {
            frontier: self.ancestry.placed_frontier().to_vec(),
            predecessor,
            predecessor_placed,
            has_chain_break: self.has_chain_break(replica),
        }
    }

    pub fn threads(&self) -> &BTreeMap<EventId, BoardThread> {
        &self.threads
    }

    pub fn thread(&self, uid: EventId) -> Option<&BoardThread> {
        self.threads.get(&uid)
    }

    pub fn messages(&self) -> &BTreeMap<EventId, BoardMessage> {
        &self.messages
    }

    pub fn message(&self, uid: EventId) -> Option<&BoardMessage> {
        self.messages.get(&uid)
    }

    pub fn diagnostics(&self) -> &[BoardDiagnostic] {
        &self.diagnostics
    }

    pub fn root_retracted(&self, thread_uid: EventId) -> bool {
        self.messages
            .get(&thread_uid)
            .is_some_and(BoardMessage::is_retracted)
    }

    pub fn actionable_for(&self, thread_uid: EventId, handle: &str) -> ActionableSummary {
        if self.root_retracted(thread_uid) {
            return ActionableSummary::default();
        }
        self.threads
            .get(&thread_uid)
            .map_or_else(ActionableSummary::default, |thread| {
                thread.awaiting.actionable_for(handle)
            })
    }

    pub fn pending_for(&self, handle: &str) -> Vec<PendingItem> {
        let mut items = Vec::new();
        for (&thread_uid, thread) in &self.threads {
            if self.root_retracted(thread_uid) {
                continue;
            }
            let actionable = thread.awaiting.actionable_for(handle);
            let Some(earliest_at_ms) = actionable.earliest_at_ms else {
                continue;
            };
            items.push(PendingItem {
                thread_uid,
                kind: thread.kind().to_owned(),
                kind_rank: thread.kind_rank(),
                earliest_at_ms,
                actionable,
            });
        }
        items.sort_unstable_by(|a, b| {
            a.kind_rank
                .cmp(&b.kind_rank)
                .then_with(|| a.earliest_at_ms.cmp(&b.earliest_at_ms))
                .then_with(|| a.thread_uid.cmp(&b.thread_uid))
        });
        items
    }

    pub fn thread_short_id(&self, prefix: &str, uid: EventId) -> Option<String> {
        self.thread_ids.format_with(prefix, uid)
    }

    pub fn reply_short_id(&self, uid: EventId) -> Option<String> {
        self.reply_ids.format_with("m", uid)
    }

    pub fn message_short_id(&self, prefix: &str, uid: EventId) -> Option<String> {
        let msg = self.messages.get(&uid)?;
        if msg.is_root() {
            self.thread_short_id(prefix, uid)
        } else {
            self.reply_short_id(uid)
        }
    }

    pub fn resolve_thread_id(&self, prefix: &str, input: &str) -> Result<EventId, IdLookupError> {
        self.thread_ids.resolve_prefixed(prefix, input)
    }

    pub fn resolve_message_id(&self, prefix: &str, input: &str) -> Result<EventId, IdLookupError> {
        if let Some(uid) = EventId::parse(input) {
            return self
                .messages
                .contains_key(&uid)
                .then_some(uid)
                .ok_or(IdLookupError::NotFound);
        }
        if looks_like_reply_id(input) {
            return self.reply_ids.resolve_prefixed("m", input);
        }
        self.thread_ids.resolve_prefixed(prefix, input)
    }

    #[cfg(test)]
    pub(crate) fn known_channels(&self) -> BTreeSet<&str> {
        self.threads
            .values()
            .map(|thread| thread.channel.as_str())
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn visible_channels(&self) -> BTreeSet<&str> {
        self.threads
            .values()
            .filter(|thread| !self.root_retracted(thread.uid))
            .map(|thread| thread.channel.as_str())
            .collect()
    }

    pub fn resolve_target(&self, prefix: &str, input: &str) -> Result<TargetMatch, TargetError> {
        if input.contains('/') {
            return if is_valid_board_channel(input) {
                Ok(TargetMatch::Channel(input.to_owned()))
            } else {
                Err(TargetError::InvalidChannel)
            };
        }
        let thread_result = self.resolve_thread_id(prefix, input);
        let is_known_channel = self.threads.values().any(|thread| thread.channel == input);
        match (thread_result, is_known_channel) {
            (Ok(thread), true) => Err(TargetError::AmbiguousTarget {
                threads: vec![thread],
                channel: input.to_owned(),
            }),
            (Err(IdLookupError::Ambiguous(threads)), true) => Err(TargetError::AmbiguousTarget {
                threads,
                channel: input.to_owned(),
            }),
            (Ok(thread), false) => Ok(TargetMatch::Thread(thread)),
            (Err(IdLookupError::Ambiguous(threads)), false) => {
                Err(TargetError::AmbiguousId(threads))
            }
            (Err(IdLookupError::NotFound), true) => Ok(TargetMatch::Channel(input.to_owned())),
            (Err(IdLookupError::NotFound), false) => {
                if looks_like_thread_id(prefix, input) {
                    Err(TargetError::ThreadNotFound)
                } else if is_valid_board_channel(input) {
                    Ok(TargetMatch::Channel(input.to_owned()))
                } else {
                    Err(TargetError::InvalidChannel)
                }
            }
        }
    }

    pub(crate) fn rebuild_short_ids(&mut self) {
        self.thread_ids =
            ShortIdTable::build(self.threads.keys().copied(), THREAD_SHORT_ID_MIN_LEN);
        self.reply_ids = ShortIdTable::build(
            self.messages
                .values()
                .filter(|msg| !msg.is_root())
                .map(|msg| msg.uid),
            REPLY_SHORT_ID_MIN_LEN,
        );
    }
}

const _: () = {
    const fn shareable<T: Send + Sync>() {}
    shareable::<BoardProjection>();
};

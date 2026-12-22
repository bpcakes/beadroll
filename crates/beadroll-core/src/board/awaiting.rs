mod eval;
mod index;

use std::collections::{BTreeMap, BTreeSet};

use super::ancestry::BoardAncestry;
use super::event::{ActorMeta, AwaitAnswerKind, ClearAwaiting};
use crate::id::EventId;
use crate::state::IdMap;

pub use eval::recompute_awaiting;

// A replacement can add a fresh ask in the same event. Only its strict past is removed.
pub(super) fn permanent_ask_removals(
    ops: &[AwaitOpRecord],
    ancestry: &BoardAncestry,
    handle: &str,
) -> impl Fn(EventId) -> bool {
    let removers = ops
        .iter()
        .filter(|op| op.kind.permanently_removes_ask_for(handle))
        .map(|op| op.event_id);
    let removed = ancestry.strict_past_clock(removers);
    move |id| {
        ancestry
            .get(id)
            .is_some_and(|node| removed.reaches_node(ancestry, node))
    }
}

// Message clears and acknowledgments can be retracted. Keep permanent removers
// and discard retired answers before they can mask a later, restorable return.
pub(super) fn has_potential_return(
    ops: &[AwaitOpRecord],
    excluded: &BTreeSet<EventId>,
    ancestry: &BoardAncestry,
    requester: &str,
) -> bool {
    let mut index = index::index_ops(ops, excluded, ancestry, index::AwaitScope::PotentialReturns);
    index
        .explicit_add_groups
        .retain(|group| group.by == requester);
    for chains in index.explicit_answers.values_mut() {
        for (&chain, answers) in chains {
            answers.retain(|&(pos, _)| {
                !index
                    .global_or_replace_past
                    .reaches_chain_pos(ancestry, chain, pos)
            });
        }
    }
    eval::evaluate_all(&index, ancestry)
        .auto
        .contains_key(requester)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AwaitTag {
    pub by: String,
    pub at_ms: u64,
    pub origin_msg: Option<EventId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HandoffKind {
    Explicit,
    Auto,
}

impl HandoffKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Explicit => "explicit",
            Self::Auto => "auto",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionableTag {
    pub event_id: EventId,
    pub handoff: HandoffKind,
    pub by: String,
    pub at_ms: u64,
    pub origin_msg: Option<EventId>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActionableSummary {
    pub answer_kind: Option<AwaitAnswerKind>,
    pub earliest_at_ms: Option<u64>,
    pub tags: Vec<ActionableTag>,
}

impl ActionableSummary {
    pub fn is_actionable(&self) -> bool {
        self.answer_kind.is_some()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AwaitOpKind {
    ThreadOpen {
        awaiting: Vec<String>,
    },
    MessageAdd {
        await_answer: Option<AwaitAnswerKind>,
        await_add: Vec<String>,
        await_clear: ClearAwaiting,
    },
    ThreadAwait {
        await_replace: Option<Vec<String>>,
        await_add: Vec<String>,
        await_clear: ClearAwaiting,
        kind: Option<String>,
    },
    ThreadClose,
}

impl AwaitOpKind {
    pub fn requested_handles(&self) -> &[String] {
        match self {
            Self::ThreadOpen { awaiting } => awaiting,
            Self::MessageAdd { await_add, .. } | Self::ThreadAwait { await_add, .. } => await_add,
            Self::ThreadClose => &[],
        }
    }

    /// Retires causally earlier explicit asks for this handle. Message clears
    /// and answers are excluded because they can be retracted.
    pub fn permanently_removes_ask_for(&self, handle: &str) -> bool {
        match self {
            Self::ThreadClose => true,
            Self::ThreadAwait {
                await_clear,
                await_replace,
                ..
            } => {
                await_clear.is_clear()
                    || await_replace
                        .as_ref()
                        .is_some_and(|keep| !keep.iter().any(|h| h == handle))
            }
            Self::ThreadOpen { .. } | Self::MessageAdd { .. } => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AwaitOpRecord {
    pub event_id: EventId,
    pub actor: ActorMeta,
    pub at_ms: u64,
    pub kind: AwaitOpKind,
}

impl AwaitOpRecord {
    pub fn is_standalone_ask_for(&self, handle: &str) -> bool {
        matches!(&self.kind, AwaitOpKind::ThreadAwait { await_add, .. }
            if await_add.iter().any(|h| h == handle))
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ThreadAwaiting {
    pub explicit: BTreeMap<String, IdMap<AwaitTag>>,
    pub auto: BTreeMap<String, IdMap<AwaitTag>>,
}

impl ThreadAwaiting {
    pub fn is_empty(&self) -> bool {
        self.explicit.is_empty() && self.auto.is_empty()
    }

    pub fn has_explicit_by(&self, requester: &str) -> bool {
        self.explicit
            .values()
            .any(|tags| tags.values().any(|tag| tag.by == requester))
    }

    pub fn actionable_for(&self, handle: &str) -> ActionableSummary {
        let mut tags = Vec::new();
        let mut has_explicit = false;
        let mut has_auto = false;
        let mut earliest: Option<u64> = None;

        if let Some(explicit_tags) = self.explicit.get(handle) {
            for (&event_id, tag) in explicit_tags {
                has_explicit = true;
                earliest = Some(earliest.map_or(tag.at_ms, |prev| prev.min(tag.at_ms)));
                tags.push(ActionableTag {
                    event_id,
                    handoff: HandoffKind::Explicit,
                    by: tag.by.clone(),
                    at_ms: tag.at_ms,
                    origin_msg: tag.origin_msg,
                });
            }
        }

        if let Some(auto_tags) = self.auto.get(handle)
            && !self.has_explicit_by(handle)
        {
            for (&event_id, tag) in auto_tags {
                has_auto = true;
                earliest = Some(earliest.map_or(tag.at_ms, |prev| prev.min(tag.at_ms)));
                tags.push(ActionableTag {
                    event_id,
                    handoff: HandoffKind::Auto,
                    by: tag.by.clone(),
                    at_ms: tag.at_ms,
                    origin_msg: tag.origin_msg,
                });
            }
        }

        tags.sort_unstable_by(|a, b| {
            a.at_ms
                .cmp(&b.at_ms)
                .then_with(|| a.event_id.cmp(&b.event_id))
                .then_with(|| a.handoff.cmp(&b.handoff))
        });

        let answer_kind = match (has_explicit, has_auto) {
            (false, false) => None,
            (true, false) => Some(AwaitAnswerKind::Explicit),
            (false, true) => Some(AwaitAnswerKind::Auto),
            (true, true) => Some(AwaitAnswerKind::Both),
        };

        ActionableSummary {
            answer_kind,
            earliest_at_ms: earliest,
            tags,
        }
    }

    pub fn actionable_handles(&self) -> Vec<String> {
        let mut handles = BTreeSet::new();
        let mut active_requesters = BTreeSet::new();
        for (handle, tags) in &self.explicit {
            if tags.is_empty() {
                continue;
            }
            handles.insert(handle.clone());
            for tag in tags.values() {
                active_requesters.insert(tag.by.as_str());
            }
        }
        for (handle, tags) in &self.auto {
            if !tags.is_empty() && !active_requesters.contains(handle.as_str()) {
                handles.insert(handle.clone());
            }
        }
        handles.into_iter().collect()
    }
}

mod asks;
mod baseline;
mod codec;
mod commit;
mod coverage;
mod encode;
pub(super) mod fields;
mod flaws;
mod inbox;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_asks;
#[cfg(test)]
mod tests_coverage;
#[cfg(test)]
mod tests_deferred;
#[cfg(test)]
mod tests_inbox;
#[cfg(test)]
mod tests_invariants;
#[cfg(test)]
mod tests_overflow;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::num::NonZeroUsize;

use sha2::{Digest as _, Sha256};
use unicode_segmentation::UnicodeSegmentation as _;

use super::ancestry::BoardAncestry;
use super::awaiting::AwaitOpKind;
use super::digest::Digest128;
use super::event::ActorMeta;
use super::manifest::is_valid_board_handle;
use super::state::{BoardProjection, BoardThread};
use crate::id::EventId;

pub use super::ancestry::maximal_ids;
pub use codec::CursorError;
pub use commit::{BoardInboxDelta, DeliveryCaps, ThreadDeliveryDelta};
pub use coverage::ValidatedCoverage;
pub(super) use encode::write_bounded_cursor;
pub use flaws::resolve_flaw_thread;
pub use inbox::{
    AwaitKindTag, ThreadUnseen, classify_standalone_await_tag, count_thread_unseen,
    is_unseen_event, message_priority, plan_board_inbox, plan_multi_board_inbox,
};

pub const BOARD_CURSOR_VERSION: u64 = 1;
pub const BASELINE_WINDOW_MS: u64 = 24 * 60 * 60 * 1_000;
pub const DEFAULT_INBOX_LIMIT: usize = 30;
pub const INBOX_BODY_BUDGET_BYTES: usize = 32 * 1024;
pub const DEFAULT_MAX_DEFERRED_PER_THREAD: usize = 4_096;
pub const DEFAULT_MAX_UNASSIGNED_UNKNOWN: usize = 4_096;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum InboxPriority {
    AwaitingYou,
    Mentioned,
    RepliedToYou,
    Participated,
    ProjectChannel,
    Elsewhere,
}

impl InboxPriority {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AwaitingYou => "awaiting_you",
            Self::Mentioned => "mentioned",
            Self::RepliedToYou => "replied_to_you",
            Self::Participated => "participated",
            Self::ProjectChannel => "project_channel",
            Self::Elsewhere => "elsewhere",
        }
    }

    pub const fn is_mine(self) -> bool {
        matches!(
            self,
            Self::AwaitingYou | Self::Mentioned | Self::RepliedToYou | Self::Participated
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InboxItemKind {
    ThreadOpen {
        channel: String,
        kind: String,
    },
    Reply {
        reply_to: Option<EventId>,
    },
    AwaitAdded {
        added_handles: Vec<String>,
    },
    Escalated {
        kind: String,
    },
    AwaitAndEscalate {
        added_handles: Vec<String>,
        kind: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InboxItem {
    pub board_alias: String,
    pub thread_uid: EventId,
    pub event_id: EventId,
    pub channel: String,
    pub actor: ActorMeta,
    pub at_ms: u64,
    pub priority: InboxPriority,
    pub kind: InboxItemKind,
    pub body_preview: Option<String>,
    pub truncated: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InboxLimit {
    Unlimited,
    Max(NonZeroUsize),
}

impl InboxLimit {
    /// Follow the CLI convention where `0` means unlimited and any positive count caps items.
    pub const fn from_cli(value: usize) -> Self {
        match NonZeroUsize::new(value) {
            Some(max) => Self::Max(max),
            None => Self::Unlimited,
        }
    }

    pub const fn reached(self, count: usize) -> bool {
        match self {
            Self::Unlimited => false,
            Self::Max(max) => count >= max.get(),
        }
    }
}

impl Default for InboxLimit {
    fn default() -> Self {
        Self::from_cli(DEFAULT_INBOX_LIMIT)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InboxScope {
    #[default]
    All,
    /// Threads that ask, mention, or reply to the caller, or that the caller participated in.
    Mine,
}

impl InboxScope {
    pub const fn includes(self, highest_priority: InboxPriority) -> bool {
        match self {
            Self::All => true,
            Self::Mine => highest_priority.is_mine(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InboxOptions {
    pub limit: InboxLimit,
    pub body_budget_bytes: usize,
    pub scope: InboxScope,
}

impl Default for InboxOptions {
    fn default() -> Self {
        Self {
            limit: InboxLimit::default(),
            body_budget_bytes: INBOX_BODY_BUDGET_BYTES,
            scope: InboxScope::default(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct BoardInboxInput<'a> {
    pub board_alias: &'a str,
    pub projection: &'a super::state::BoardProjection,
    pub cursor: &'a BoardCursor,
    pub caller: &'a BoardCaller,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InboxPlan {
    pub items: Vec<InboxItem>,
    pub total_unseen: usize,
    pub has_more: bool,
    pub limited_by_count: bool,
    pub deltas: BTreeMap<String, BoardInboxDelta>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallerOwnership {
    Handle,
    Session { agent: String, thread: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardCaller {
    key: String,
    handle: String,
    ownership: CallerOwnership,
}

impl BoardCaller {
    pub fn by_handle(handle: impl Into<String>) -> Option<Self> {
        let handle = handle.into();
        if !is_valid_board_handle(&handle) {
            return None;
        }
        let key = format!("handle:{handle}");
        Some(Self {
            key,
            handle,
            ownership: CallerOwnership::Handle,
        })
    }

    pub fn by_session(
        agent: impl Into<String>,
        thread: impl Into<String>,
        handle: impl Into<String>,
    ) -> Option<Self> {
        let agent = agent.into();
        let thread = thread.into();
        let handle = handle.into();
        if agent.is_empty()
            || thread.is_empty()
            || agent.contains(':')
            || !is_valid_board_handle(&handle)
        {
            return None;
        }
        let key = format!("session:{agent}:{thread}:{handle}");
        Some(Self {
            key,
            handle,
            ownership: CallerOwnership::Session { agent, thread },
        })
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    pub fn handle(&self) -> &str {
        &self.handle
    }

    pub fn ownership(&self) -> &CallerOwnership {
        &self.ownership
    }

    pub fn is_session(&self) -> bool {
        matches!(self.ownership, CallerOwnership::Session { .. })
    }

    pub fn handle_caller(&self) -> Option<Self> {
        Self::by_handle(self.handle.clone())
    }

    pub fn hash(&self) -> String {
        caller_hash(&self.key)
    }

    pub fn owns(&self, actor: &ActorMeta) -> bool {
        match &self.ownership {
            CallerOwnership::Handle => actor.name == self.handle,
            CallerOwnership::Session { agent, thread } => {
                actor.agent.as_deref() == Some(agent.as_str())
                    && actor.thread.as_deref() == Some(thread.as_str())
            }
        }
    }
}

pub fn caller_hash(caller_key: &str) -> String {
    let digest = Sha256::digest(caller_key.as_bytes());
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DepDigest {
    pub id: EventId,
    pub ancestry_digest: Digest128,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadRef {
    pub id: EventId,
    pub deps: Vec<DepDigest>,
    pub ancestry_digest: Digest128,
}

impl HeadRef {
    pub fn from_ancestry(ancestry: &BoardAncestry, id: EventId) -> Option<Self> {
        let node = ancestry.get(id)?;
        let mut deps = Vec::with_capacity(node.deps.len());
        for &dep_id in &node.deps {
            let dep_digest = ancestry.ancestry_digest(dep_id)?;
            deps.push(DepDigest {
                id: dep_id,
                ancestry_digest: dep_digest,
            });
        }
        deps.sort_unstable();
        deps.dedup();
        Some(Self {
            id,
            deps,
            ancestry_digest: node.ancestry_digest,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ThreadCursor {
    pub heads: Vec<HeadRef>,
    pub deferred_retracted: BTreeSet<EventId>,
    pub deferred_unknown: BTreeSet<EventId>,
    pub retracted_overflow_digest: Option<Digest128>,
    pub unknown_overflow_digest: Option<Digest128>,
}

impl ThreadCursor {
    pub fn is_empty(&self) -> bool {
        self.heads.is_empty()
            && self.deferred_retracted.is_empty()
            && self.deferred_unknown.is_empty()
            && self.retracted_overflow_digest.is_none()
            && self.unknown_overflow_digest.is_none()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardCursor {
    pub version: u64,
    pub caller: String,
    pub handle: String,
    pub last_used_ms: u64,
    pub baseline_heads: Vec<HeadRef>,
    pub unassigned_unknown: BTreeSet<EventId>,
    pub unassigned_unknown_overflow_digest: Option<Digest128>,
    pub threads: BTreeMap<EventId, ThreadCursor>,
}

impl BoardCursor {
    pub fn empty(caller: &BoardCaller, now_ms: u64) -> Self {
        Self {
            version: BOARD_CURSOR_VERSION,
            caller: caller.key().to_owned(),
            handle: caller.handle().to_owned(),
            last_used_ms: now_ms,
            baseline_heads: Vec::new(),
            unassigned_unknown: BTreeSet::new(),
            unassigned_unknown_overflow_digest: None,
            threads: BTreeMap::new(),
        }
    }

    pub fn seeded_from_handle(handle_cursor: &Self, caller: &BoardCaller, now_ms: u64) -> Self {
        Self {
            version: BOARD_CURSOR_VERSION,
            caller: caller.key().to_owned(),
            handle: caller.handle().to_owned(),
            last_used_ms: now_ms,
            baseline_heads: handle_cursor.baseline_heads.clone(),
            unassigned_unknown: handle_cursor.unassigned_unknown.clone(),
            unassigned_unknown_overflow_digest: handle_cursor.unassigned_unknown_overflow_digest,
            threads: handle_cursor.threads.clone(),
        }
    }

    pub fn matches_caller(&self, caller: &BoardCaller) -> bool {
        self.caller == caller.key() && self.handle == caller.handle()
    }
}

/// Return the longest prefix of whole graphemes within the byte budget.
pub fn truncate_utf8_preview(body: &str, max_bytes: usize) -> (&str, bool) {
    if body.len() <= max_bytes {
        return (body, false);
    }
    let end = body
        .grapheme_indices(true)
        .map(|(start, _)| start)
        .take_while(|&start| start <= max_bytes)
        .last()
        .unwrap_or(0);
    (&body[..end], true)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ThreadAwaitingState {
    AwaitingCaller,
    NotAwaitingCaller,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Participation {
    Participated,
    Observer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ChannelScope {
    CurrentProject,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThreadContext {
    pub(super) awaiting: ThreadAwaitingState,
    pub(super) participation: Participation,
    pub(super) channel_scope: ChannelScope,
}

impl ThreadContext {
    pub fn for_thread(
        projection: &BoardProjection,
        thread: &BoardThread,
        caller: &BoardCaller,
        current_project: Option<&str>,
    ) -> Self {
        Self {
            awaiting: if thread
                .awaiting
                .actionable_for(caller.handle())
                .is_actionable()
            {
                ThreadAwaitingState::AwaitingCaller
            } else {
                ThreadAwaitingState::NotAwaitingCaller
            },
            participation: if caller_participated(projection, thread, caller) {
                Participation::Participated
            } else {
                Participation::Observer
            },
            channel_scope: if channel_matches_project(&thread.channel, current_project) {
                ChannelScope::CurrentProject
            } else {
                ChannelScope::Other
            },
        }
    }

    pub const fn thread_priority(self) -> InboxPriority {
        if matches!(self.awaiting, ThreadAwaitingState::AwaitingCaller) {
            return InboxPriority::AwaitingYou;
        }
        if matches!(self.participation, Participation::Participated) {
            return InboxPriority::Participated;
        }
        if matches!(self.channel_scope, ChannelScope::CurrentProject) {
            return InboxPriority::ProjectChannel;
        }
        InboxPriority::Elsewhere
    }
}

fn caller_participated(
    projection: &BoardProjection,
    thread: &BoardThread,
    caller: &BoardCaller,
) -> bool {
    let in_messages = thread.message_order.iter().any(|&uid| {
        projection
            .message(uid)
            .is_some_and(|msg| !msg.is_retracted() && caller.owns(&msg.actor))
    });
    if in_messages {
        return true;
    }
    thread
        .await_ops
        .iter()
        .any(|op| matches!(op.kind, AwaitOpKind::ThreadAwait { .. }) && caller.owns(&op.actor))
}

fn channel_matches_project(channel: &str, current_project: Option<&str>) -> bool {
    let Some(project) = current_project else {
        return false;
    };
    channel == project
        || channel
            .strip_prefix(project)
            .is_some_and(|rest| rest.starts_with('/'))
}

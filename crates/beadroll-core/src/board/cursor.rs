mod baseline;
mod codec;
mod commit;
mod inbox;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_deferred;
#[cfg(test)]
mod tests_inbox;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use sha2::{Digest as _, Sha256};

use super::ancestry::BoardAncestry;
use super::digest::Digest128;
use super::event::ActorMeta;
use super::manifest::is_valid_board_handle;
use crate::id::EventId;

pub use baseline::{ValidatedCoverage, resolve_flaw_thread};
pub use codec::CursorError;
pub use commit::{BoardInboxDelta, DeliveryCaps, ThreadDeliveryDelta};
pub use inbox::{plan_board_inbox, plan_multi_board_inbox};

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
pub struct InboxOptions {
    pub limit: usize,
    pub body_budget_bytes: usize,
}

impl Default for InboxOptions {
    fn default() -> Self {
        Self {
            limit: DEFAULT_INBOX_LIMIT,
            body_budget_bytes: INBOX_BODY_BUDGET_BYTES,
        }
    }
}

#[derive(Clone, Debug)]
pub struct BoardInboxInput<'a> {
    pub board_alias: &'a str,
    pub projection: &'a super::state::BoardProjection,
    pub cursor: &'a BoardCursor,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InboxPlan {
    pub items: Vec<InboxItem>,
    pub total_unseen: usize,
    pub has_more: bool,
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
}

impl ThreadCursor {
    pub fn is_empty(&self) -> bool {
        self.heads.is_empty()
            && self.deferred_retracted.is_empty()
            && self.deferred_unknown.is_empty()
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
            threads: handle_cursor.threads.clone(),
        }
    }

    pub fn matches_caller(&self, caller: &BoardCaller) -> bool {
        self.caller == caller.key() && self.handle == caller.handle()
    }
}

/// Truncate a UTF-8 body to at most `max_bytes` bytes on a valid char boundary.
pub fn truncate_utf8_preview(body: &str, max_bytes: usize) -> (&str, bool) {
    if body.len() <= max_bytes {
        return (body, false);
    }
    let mut end = max_bytes;
    while end > 0 && !body.is_char_boundary(end) {
        end -= 1;
    }
    (&body[..end], true)
}

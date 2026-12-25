use super::coverage::ValidatedCoverage;
use super::{BoardCaller, BoardCursor, InboxPriority};
use crate::board::awaiting::{AwaitOpKind, AwaitOpRecord};
use crate::board::state::{BoardMessage, BoardProjection, BoardThread};
use crate::id::EventId;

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AwaitKindTag {
    AwaitAndEscalate,
    AwaitAdded,
    Escalated,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ThreadUnseen {
    pub messages: usize,
    pub awaits: usize,
}

impl ThreadUnseen {
    pub const fn total(self) -> usize {
        self.messages.saturating_add(self.awaits)
    }

    pub const fn is_empty(self) -> bool {
        self.messages == 0 && self.awaits == 0
    }
}

pub(super) fn unseen_thread_messages<'a>(
    projection: &'a BoardProjection,
    cursor: &'a BoardCursor,
    coverage: &'a ValidatedCoverage<'a>,
    caller: &'a BoardCaller,
    thread: &'a BoardThread,
) -> impl Iterator<Item = &'a BoardMessage> + 'a {
    thread.message_order.iter().filter_map(move |&msg_uid| {
        let msg = projection.message(msg_uid)?;
        if msg.is_retracted() || caller.owns(&msg.actor) {
            return None;
        }
        is_unseen_event(cursor, coverage, thread.uid, msg_uid).then_some(msg)
    })
}

pub(super) fn unseen_thread_awaits<'a>(
    cursor: &'a BoardCursor,
    coverage: &'a ValidatedCoverage<'a>,
    caller: &'a BoardCaller,
    thread: &'a BoardThread,
    ctx: ThreadContext,
) -> impl Iterator<Item = (usize, &'a AwaitOpRecord, AwaitKindTag, InboxPriority)> + 'a {
    thread
        .await_ops
        .iter()
        .enumerate()
        .filter_map(move |(op_idx, op)| {
            if !is_unseen_event(cursor, coverage, thread.uid, op.event_id) {
                return None;
            }
            let (tag, priority) = classify_standalone_await_tag(thread, op, caller, ctx)?;
            Some((op_idx, op, tag, priority))
        })
}

pub fn count_thread_unseen(
    projection: &BoardProjection,
    cursor: &BoardCursor,
    caller: &BoardCaller,
    thread_uid: EventId,
) -> ThreadUnseen {
    if projection.root_retracted(thread_uid) {
        return ThreadUnseen::default();
    }
    let Some(thread) = projection.thread(thread_uid) else {
        return ThreadUnseen::default();
    };
    let coverage = ValidatedCoverage::validate_with_projection(cursor, projection);
    let ctx = ThreadContext::for_thread(projection, thread, caller, None);
    let messages = unseen_thread_messages(projection, cursor, &coverage, caller, thread).count();
    let awaits = unseen_thread_awaits(cursor, &coverage, caller, thread, ctx).count();
    ThreadUnseen { messages, awaits }
}

/// Determine whether a visible thread involves `caller` (actionably awaiting them, authored or
/// await-mutated by them, mentioning them or `@all` in an active message, or replying directly to
/// one of their messages), independent of how far `caller`'s inbox cursor has advanced.
pub fn thread_is_mine(
    projection: &BoardProjection,
    thread: &BoardThread,
    caller: &BoardCaller,
) -> bool {
    if projection.root_retracted(thread.uid) {
        return false;
    }
    if ThreadContext::for_thread(projection, thread, caller, None)
        .thread_priority()
        .is_mine()
    {
        return true;
    }
    let handle = caller.handle();
    thread.message_order.iter().any(|&uid| {
        let Some(msg) = projection.message(uid) else {
            return false;
        };
        if msg.is_retracted() {
            return false;
        }
        if msg
            .visible_mentions()
            .iter()
            .any(|mention| mention == handle || mention == "all")
        {
            return true;
        }
        msg.reply_to.is_some_and(|parent_uid| {
            projection
                .message(parent_uid)
                .is_some_and(|parent| caller.owns(&parent.actor))
        })
    })
}

pub fn is_unseen_event(
    cursor: &BoardCursor,
    coverage: &ValidatedCoverage<'_>,
    thread_uid: EventId,
    event_id: EventId,
) -> bool {
    if cursor.unassigned_unknown.contains(&event_id) {
        return true;
    }
    if cursor.threads.get(&thread_uid).is_some_and(|tc| {
        tc.deferred_retracted.contains(&event_id) || tc.deferred_unknown.contains(&event_id)
    }) {
        return true;
    }
    !coverage.covers(thread_uid, event_id)
}

pub fn message_priority(
    projection: &BoardProjection,
    caller: &BoardCaller,
    msg: &BoardMessage,
    ctx: ThreadContext,
) -> InboxPriority {
    if ctx.awaiting == ThreadAwaitingState::AwaitingCaller {
        return InboxPriority::AwaitingYou;
    }
    if msg
        .visible_mentions()
        .iter()
        .any(|mention| mention == caller.handle() || mention == "all")
    {
        return InboxPriority::Mentioned;
    }
    if let Some(parent_uid) = msg.reply_to
        && projection
            .message(parent_uid)
            .is_some_and(|parent| caller.owns(&parent.actor))
    {
        return InboxPriority::RepliedToYou;
    }
    if ctx.participation == Participation::Participated {
        return InboxPriority::Participated;
    }
    if ctx.channel_scope == ChannelScope::CurrentProject {
        return InboxPriority::ProjectChannel;
    }
    InboxPriority::Elsewhere
}

pub fn classify_standalone_await_tag(
    thread: &BoardThread,
    op: &AwaitOpRecord,
    caller: &BoardCaller,
    ctx: ThreadContext,
) -> Option<(AwaitKindTag, InboxPriority)> {
    if caller.owns(&op.actor) {
        return None;
    }
    let AwaitOpKind::ThreadAwait { kind, .. } = &op.kind else {
        return None;
    };
    let newly_awaiting = op.is_standalone_ask_for(caller.handle())
        && thread
            .awaiting
            .explicit
            .get(caller.handle())
            .is_some_and(|tags| tags.contains_key(&op.event_id));
    let escalating_callers_thread = kind.is_some()
        && thread.kind_heads.contains_key(&op.event_id)
        && (ctx.participation == Participation::Participated
            || ctx.awaiting == ThreadAwaitingState::AwaitingCaller);

    match (newly_awaiting, escalating_callers_thread, kind.is_some()) {
        (true, true, true) => Some((AwaitKindTag::AwaitAndEscalate, InboxPriority::AwaitingYou)),
        (true, _, _) => Some((AwaitKindTag::AwaitAdded, InboxPriority::AwaitingYou)),
        (false, true, true) => {
            let priority = match (ctx.awaiting, ctx.participation, ctx.channel_scope) {
                (ThreadAwaitingState::AwaitingCaller, _, _) => InboxPriority::AwaitingYou,
                (_, Participation::Participated, _) => InboxPriority::Participated,
                (_, _, ChannelScope::CurrentProject) => InboxPriority::ProjectChannel,
                _ => InboxPriority::Elsewhere,
            };
            Some((AwaitKindTag::Escalated, priority))
        }
        _ => None,
    }
}

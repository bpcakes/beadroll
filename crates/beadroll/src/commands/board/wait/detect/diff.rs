use std::collections::BTreeMap;

use beadroll_core::board::{
    AwaitOpKind, BoardAncestry, BoardCaller, BoardMessage, BoardProjection, BoardThread,
    InboxPriority, ValidatedCoverage,
};
use beadroll_core::id::EventId;

use super::super::cursor_codec::{BoardWatchState, WaitFilter, WatchedThreadState};
use super::invalidation::{
    collect_inbox_standalone_awaits, collect_retractions, collect_state_diffs,
};
use super::seed::snapshot_thread_state;
use super::{
    CollectBoardInput, CollectedBoard, WatchAdvance, WatchEvent, WatchEventPayload, is_event_unseen,
};
use crate::commands::board::StreamMode;

#[derive(Clone, Copy, PartialEq, Eq)]
enum MsgEventKind {
    Message,
    Restore,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SeedState {
    NeedsSeed,
    Seeded,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Emitted {
    No,
    Yes,
}

#[derive(Clone, Copy)]
pub(super) struct StandaloneEmitted {
    pub(super) escalate: Emitted,
    pub(super) await_change: Emitted,
}

pub(super) struct ThreadScan<'a> {
    pub(super) input: &'a CollectBoardInput<'a>,
    pub(super) state: &'a BoardWatchState,
    pub(super) coverage: &'a ValidatedCoverage,
    pub(super) ancestry: &'a BoardAncestry,
    pub(super) thread: &'a BoardThread,
    pub(super) curr: WatchedThreadState,
    pub(super) prev: Option<&'a WatchedThreadState>,
    pub(super) seed: SeedState,
}

impl<'a> ThreadScan<'a> {
    pub(super) fn take_initial(&mut self) -> Option<WatchedThreadState> {
        if self.seed == SeedState::NeedsSeed {
            self.seed = SeedState::Seeded;
            Some(self.curr.clone())
        } else {
            None
        }
    }

    fn take_initial_for_first_message(
        &mut self,
        delivered_msg: EventId,
    ) -> Option<WatchedThreadState> {
        if self.seed != SeedState::NeedsSeed {
            return None;
        }
        self.seed = SeedState::Seeded;
        let mut init = self.curr.clone();
        init.known_active_messages.retain(|&id| {
            id == delivered_msg
                || self.input.projection.message(id).is_some_and(|msg| {
                    self.input.caller.owns(&msg.actor)
                        || !is_event_unseen(
                            &self.state.cursor,
                            self.coverage,
                            self.ancestry,
                            self.thread.uid,
                            id,
                        )
                })
        });
        init.known_active_messages.insert(delivered_msg);
        Some(init)
    }

    pub(super) fn push_event(
        &self,
        out: &mut CollectedBoard,
        payload: WatchEventPayload,
        advance: WatchAdvance,
        sort_priority: InboxPriority,
        sort_event_id: EventId,
    ) {
        let thread_id = self
            .input
            .projection
            .thread_short_id(self.input.prefix, self.thread.uid)
            .unwrap_or_else(|| self.thread.uid.to_string());
        out.events.push(WatchEvent {
            board_alias: self.input.alias.to_owned(),
            board_key: self.state.key.clone(),
            thread_uid: self.thread.uid,
            thread_id,
            channel: self.thread.channel.clone(),
            kind: self.curr.kind.clone(),
            status: self.curr.status,
            root_retracted: self.curr.root_retracted,
            awaiting: self.curr.awaiting.actionable_handles.clone(),
            caller_actionable: self.curr.awaiting.caller_actionable,
            caller_handoffs: self.curr.awaiting.caller_handoffs,
            payload,
            advance,
            sort_priority,
            sort_event_id,
        });
    }

    pub(super) fn thread_priority(&self) -> InboxPriority {
        if self.curr.awaiting.caller_actionable {
            return InboxPriority::AwaitingYou;
        }
        if caller_participated(self.input.projection, self.thread, self.input.caller) {
            return InboxPriority::Participated;
        }
        if let Some(project) = self.input.current_project
            && (self.thread.channel == project
                || self
                    .thread
                    .channel
                    .strip_prefix(project)
                    .is_some_and(|rest| rest.starts_with('/')))
        {
            return InboxPriority::ProjectChannel;
        }
        InboxPriority::Elsewhere
    }

    fn message_priority(&self, msg: &BoardMessage) -> InboxPriority {
        if self.curr.awaiting.caller_actionable {
            return InboxPriority::AwaitingYou;
        }
        if msg
            .visible_mentions()
            .iter()
            .any(|m| m == self.input.caller.handle() || m == "all")
        {
            return InboxPriority::Mentioned;
        }
        if let Some(parent_uid) = msg.reply_to
            && self
                .input
                .projection
                .message(parent_uid)
                .is_some_and(|parent| self.input.caller.owns(&parent.actor))
        {
            return InboxPriority::RepliedToYou;
        }
        self.thread_priority()
    }
}

pub(super) fn collect_thread_events(
    input: &CollectBoardInput<'_>,
    state: &BoardWatchState,
    coverage: &ValidatedCoverage,
    ancestry: &BoardAncestry,
    thread: &BoardThread,
    out: &mut CollectedBoard,
) {
    let curr = snapshot_thread_state(input.projection, thread, input.caller);
    let prev = state.watched_threads.get(&thread.uid);
    let seed = if prev.is_none() {
        SeedState::NeedsSeed
    } else {
        SeedState::Seeded
    };
    let mut scan = ThreadScan {
        input,
        state,
        coverage,
        ancestry,
        thread,
        curr,
        prev,
        seed,
    };

    let is_inbox = *input.filter == WaitFilter::Inbox;
    let include_invalidations = input.stream_mode == StreamMode::Stream || !is_inbox;
    let before_len = out.events.len();

    collect_messages(&mut scan, out);
    if include_invalidations {
        collect_retractions(&scan, out);
    }
    let standalone = if is_inbox && !scan.curr.root_retracted {
        collect_inbox_standalone_awaits(&mut scan, out)
    } else {
        StandaloneEmitted {
            escalate: Emitted::No,
            await_change: Emitted::No,
        }
    };
    if include_invalidations {
        collect_state_diffs(&mut scan, standalone, out);
    }

    if scan.prev.is_none() && out.events.len() == before_len {
        out.silent_tracks.push((thread.uid, scan.curr));
    }
}

fn collect_messages(scan: &mut ThreadScan<'_>, out: &mut CollectedBoard) {
    let is_inbox = *scan.input.filter == WaitFilter::Inbox;
    let include_invalidations = scan.input.stream_mode == StreamMode::Stream || !is_inbox;
    let mut pending: Vec<(EventId, MsgEventKind)> = Vec::new();
    let mut owned_active_new: Vec<EventId> = Vec::new();

    for &msg_uid in &scan.thread.message_order {
        let Some(msg) = scan.input.projection.message(msg_uid) else {
            continue;
        };
        if msg.is_retracted() {
            continue;
        }
        if scan
            .prev
            .is_some_and(|p| p.retracted_messages.contains(&msg_uid))
        {
            if include_invalidations
                || is_event_unseen(
                    &scan.state.cursor,
                    scan.coverage,
                    scan.ancestry,
                    scan.thread.uid,
                    msg_uid,
                )
            {
                pending.push((msg_uid, MsgEventKind::Restore));
            }
            continue;
        }
        if scan.curr.root_retracted {
            continue;
        }
        if is_inbox && scan.input.caller.owns(&msg.actor) {
            if scan
                .prev
                .is_some_and(|p| !p.known_active_messages.contains(&msg_uid))
            {
                owned_active_new.push(msg_uid);
            }
            continue;
        }
        if is_event_unseen(
            &scan.state.cursor,
            scan.coverage,
            scan.ancestry,
            scan.thread.uid,
            msg_uid,
        ) {
            pending.push((msg_uid, MsgEventKind::Message));
        }
    }
    if !owned_active_new.is_empty() {
        out.owned_active_sync
            .push((scan.thread.uid, owned_active_new));
    }

    emit_ordered_messages(scan, pending, out);
}

fn emit_ordered_messages(
    scan: &mut ThreadScan<'_>,
    pending: Vec<(EventId, MsgEventKind)>,
    out: &mut CollectedBoard,
) {
    if pending.is_empty() {
        return;
    }
    let is_inbox = *scan.input.filter == WaitFilter::Inbox;
    let ids: Vec<EventId> = pending.iter().map(|(id, _)| *id).collect();
    let ordered_ids = scan.ancestry.poset_order(&ids);
    let kind_map: BTreeMap<EventId, MsgEventKind> = pending.into_iter().collect();

    for msg_uid in ordered_ids {
        let Some(msg) = scan.input.projection.message(msg_uid) else {
            continue;
        };
        let Some(digest) = scan.ancestry.ancestry_digest(msg_uid) else {
            continue;
        };
        let Some(&ev_kind) = kind_map.get(&msg_uid) else {
            continue;
        };
        let priority = scan.message_priority(msg);
        let id = scan
            .input
            .projection
            .message_short_id(scan.input.prefix, msg_uid)
            .unwrap_or_else(|| msg_uid.to_string());
        let reply_to = msg.reply_to.map(|rt| {
            let rt_short = scan
                .input
                .projection
                .message_short_id(scan.input.prefix, rt)
                .unwrap_or_else(|| rt.to_string());
            (rt_short, rt)
        });
        let (payload, advance) = match ev_kind {
            MsgEventKind::Message => (
                WatchEventPayload::Message {
                    msg_uid,
                    id,
                    is_root: msg.is_root(),
                    author: msg.actor.name.clone(),
                    agent: msg.actor.agent.clone(),
                    project: msg.actor.project.clone(),
                    at_ms: msg.at_ms,
                    body: msg.body.clone(),
                    mentions: msg.mentions.clone(),
                    reply_to,
                    priority: is_inbox.then_some(priority),
                },
                WatchAdvance::Message {
                    thread_uid: scan.thread.uid,
                    msg_uid,
                    ancestry_digest: digest,
                    initial_thread_state: scan.take_initial_for_first_message(msg_uid),
                },
            ),
            MsgEventKind::Restore => {
                let winner = msg.retract_winner();
                (
                    WatchEventPayload::Restore {
                        msg_uid,
                        id,
                        is_root: msg.is_root(),
                        author: msg.actor.name.clone(),
                        body: msg.body.clone(),
                        mentions: msg.mentions.clone(),
                        reply_to,
                        op_uid: winner.map(|(uid, _)| uid),
                        by: winner.map(|(_, h)| h.by.clone()),
                        at_ms: winner.map(|(_, h)| h.at_ms),
                        reason: winner.and_then(|(_, h)| h.reason.clone()),
                    },
                    WatchAdvance::Restore {
                        thread_uid: scan.thread.uid,
                        msg_uid,
                        is_root: msg.is_root(),
                        ancestry_digest: digest,
                    },
                )
            }
        };
        scan.push_event(out, payload, advance, priority, msg_uid);
    }
}

pub(super) fn caller_participated(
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

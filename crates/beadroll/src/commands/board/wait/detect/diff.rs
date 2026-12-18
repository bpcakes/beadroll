use std::collections::{BTreeMap, BTreeSet};

use beadroll_core::board::{
    AwaitKindTag, BoardAncestry, BoardMessage, BoardThread, DEFAULT_THREAD_KIND, InboxPriority,
    ThreadContext, ValidatedCoverage, classify_standalone_await_tag, is_unseen_event,
    message_priority,
};
use beadroll_core::id::EventId;

use super::super::cursor_codec::{
    AwaitStateSnapshot, BoardWatchState, WaitFilter, WatchedThreadState,
};
use super::invalidation::{collect_retractions, collect_state_diffs};
use super::seed::snapshot_thread_state;
use super::{CollectBoardInput, CollectedBoard, WatchAdvance, WatchEvent, WatchEventPayload};
use crate::commands::board::StreamMode;

#[derive(Clone, Copy)]
enum ThreadCandidate {
    Message,
    Restore,
    StandaloneAwait {
        op_idx: usize,
        tag: AwaitKindTag,
        priority: InboxPriority,
    },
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
    pub(super) ctx: ThreadContext,
    pub(super) curr: WatchedThreadState,
    pub(super) prev: Option<&'a WatchedThreadState>,
    pub(super) seed: SeedState,
}

impl ThreadScan<'_> {
    pub(super) fn take_initial(&mut self) -> Option<WatchedThreadState> {
        if self.seed == SeedState::NeedsSeed {
            self.seed = SeedState::Seeded;
            Some(self.curr.clone())
        } else {
            None
        }
    }

    fn take_initial_for_compound_escalate(&mut self, op_id: EventId) -> Option<WatchedThreadState> {
        if self.seed != SeedState::NeedsSeed {
            return None;
        }
        self.seed = SeedState::Seeded;
        let mut init = self.curr.clone();
        init.awaiting = AwaitStateSnapshot::default();
        init.delivered_escalate_ops = BTreeSet::from([op_id]);
        Some(init)
    }

    fn take_initial_for_first_message(
        &mut self,
        delivered_msg: EventId,
    ) -> Option<WatchedThreadState> {
        if self.seed != SeedState::NeedsSeed {
            return None;
        }
        self.seed = SeedState::Seeded;
        let is_inbox = *self.input.filter == WaitFilter::Inbox;
        let mut init = self.curr.clone();
        init.known_active_messages.retain(|&id| {
            id == delivered_msg
                || self.input.projection.message(id).is_some_and(|msg| {
                    (is_inbox && self.input.caller.owns(&msg.actor))
                        || !is_unseen_event(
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
        self.ctx.thread_priority()
    }

    fn message_priority(&self, msg: &BoardMessage) -> InboxPriority {
        message_priority(self.input.projection, self.input.caller, msg, self.ctx)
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
    let ctx = ThreadContext::for_thread(
        input.projection,
        thread,
        input.caller,
        input.current_project,
    );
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
        ctx,
        curr,
        prev,
        seed,
    };

    let is_inbox = *input.filter == WaitFilter::Inbox;
    let include_invalidations = input.stream_mode == StreamMode::Stream || !is_inbox;
    let before_len = out.events.len();

    let standalone = collect_causal_candidates(&mut scan, out);
    if include_invalidations {
        collect_retractions(&scan, out);
        collect_state_diffs(&mut scan, standalone, out);
    }

    if scan.prev.is_none() && out.events.len() == before_len {
        out.silent_tracks.push((thread.uid, scan.curr));
    }
}

fn collect_causal_candidates(
    scan: &mut ThreadScan<'_>,
    out: &mut CollectedBoard,
) -> StandaloneEmitted {
    let is_inbox = *scan.input.filter == WaitFilter::Inbox;
    let include_invalidations = scan.input.stream_mode == StreamMode::Stream || !is_inbox;
    let mut candidates: BTreeMap<EventId, ThreadCandidate> = BTreeMap::new();
    let mut owned_active_new: Vec<EventId> = Vec::new();

    if !scan.curr.root_retracted {
        for &msg_uid in &scan.thread.message_order {
            let Some(msg) = scan.input.projection.message(msg_uid) else {
                continue;
            };
            if msg.is_retracted() {
                continue;
            }
            let is_owned = is_inbox && scan.input.caller.owns(&msg.actor);
            if scan
                .prev
                .is_some_and(|p| p.retracted_messages.contains(&msg_uid))
            {
                if is_owned && !include_invalidations {
                    owned_active_new.push(msg_uid);
                    continue;
                }
                if include_invalidations
                    || is_unseen_event(
                        &scan.state.cursor,
                        scan.coverage,
                        scan.ancestry,
                        scan.thread.uid,
                        msg_uid,
                    )
                {
                    candidates.insert(msg_uid, ThreadCandidate::Restore);
                }
                continue;
            }
            if is_owned {
                if scan
                    .prev
                    .is_some_and(|p| !p.known_active_messages.contains(&msg_uid))
                {
                    owned_active_new.push(msg_uid);
                }
                continue;
            }
            if is_unseen_event(
                &scan.state.cursor,
                scan.coverage,
                scan.ancestry,
                scan.thread.uid,
                msg_uid,
            ) {
                candidates.insert(msg_uid, ThreadCandidate::Message);
            }
        }

        if is_inbox {
            for (op_idx, op) in scan.thread.await_ops.iter().enumerate() {
                if !is_unseen_event(
                    &scan.state.cursor,
                    scan.coverage,
                    scan.ancestry,
                    scan.thread.uid,
                    op.event_id,
                ) {
                    continue;
                }
                if let Some((tag, priority)) =
                    classify_standalone_await_tag(scan.thread, op, scan.input.caller, scan.ctx)
                {
                    candidates.insert(
                        op.event_id,
                        ThreadCandidate::StandaloneAwait {
                            op_idx,
                            tag,
                            priority,
                        },
                    );
                }
            }
        }
    }

    if !owned_active_new.is_empty() {
        out.owned_active_sync
            .push((scan.thread.uid, owned_active_new));
    }

    emit_ordered_candidates(scan, candidates, out)
}

fn emit_ordered_candidates(
    scan: &mut ThreadScan<'_>,
    mut candidates: BTreeMap<EventId, ThreadCandidate>,
    out: &mut CollectedBoard,
) -> StandaloneEmitted {
    let mut emitted = StandaloneEmitted {
        escalate: Emitted::No,
        await_change: Emitted::No,
    };
    if candidates.is_empty() {
        return emitted;
    }
    let ids: Vec<EventId> = candidates.keys().copied().collect();
    for event_id in scan.ancestry.poset_order(&ids) {
        let Some(candidate) = candidates.remove(&event_id) else {
            continue;
        };
        match candidate {
            ThreadCandidate::Message => emit_message(scan, event_id, out),
            ThreadCandidate::Restore => emit_restore(scan, event_id, out),
            ThreadCandidate::StandaloneAwait {
                op_idx,
                tag,
                priority,
            } => emit_standalone_await(scan, op_idx, tag, priority, &mut emitted, out),
        }
    }
    emitted
}

fn emit_message(scan: &mut ThreadScan<'_>, msg_uid: EventId, out: &mut CollectedBoard) {
    let Some(msg) = scan.input.projection.message(msg_uid) else {
        return;
    };
    let Some(digest) = scan.ancestry.ancestry_digest(msg_uid) else {
        return;
    };
    let is_inbox = *scan.input.filter == WaitFilter::Inbox;
    let priority = scan.message_priority(msg);
    let id = scan
        .input
        .projection
        .message_short_id(scan.input.prefix, msg_uid)
        .unwrap_or_else(|| msg_uid.to_string());
    let reply_to = resolve_reply_to(scan, msg);
    let payload = WatchEventPayload::Message {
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
    };
    let advance = WatchAdvance::Message {
        thread_uid: scan.thread.uid,
        msg_uid,
        ancestry_digest: digest,
        initial_thread_state: scan.take_initial_for_first_message(msg_uid),
    };
    scan.push_event(out, payload, advance, priority, msg_uid);
}

fn emit_restore(scan: &mut ThreadScan<'_>, msg_uid: EventId, out: &mut CollectedBoard) {
    let Some(msg) = scan.input.projection.message(msg_uid) else {
        return;
    };
    let Some(digest) = scan.ancestry.ancestry_digest(msg_uid) else {
        return;
    };
    let priority = scan.message_priority(msg);
    let id = scan
        .input
        .projection
        .message_short_id(scan.input.prefix, msg_uid)
        .unwrap_or_else(|| msg_uid.to_string());
    let reply_to = resolve_reply_to(scan, msg);
    let winner = msg.retract_winner();
    let payload = WatchEventPayload::Restore {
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
    };
    let advance = WatchAdvance::Restore {
        thread_uid: scan.thread.uid,
        msg_uid,
        is_root: msg.is_root(),
        ancestry_digest: digest,
        op_uid: winner.map(|(uid, _)| uid),
    };
    scan.push_event(out, payload, advance, priority, msg_uid);
}

fn emit_standalone_await(
    scan: &mut ThreadScan<'_>,
    op_idx: usize,
    tag: AwaitKindTag,
    priority: InboxPriority,
    emitted: &mut StandaloneEmitted,
    out: &mut CollectedBoard,
) {
    let Some(op) = scan.thread.await_ops.get(op_idx) else {
        return;
    };
    let Some(digest) = scan.ancestry.ancestry_digest(op.event_id) else {
        return;
    };
    let previous_kind = scan
        .prev
        .map_or_else(|| DEFAULT_THREAD_KIND.to_owned(), |p| p.kind.clone());
    let (previous_awaiting, previous_caller_actionable) = match scan.prev {
        Some(p) => (
            p.awaiting.actionable_handles.clone(),
            p.awaiting.caller_actionable,
        ),
        None => (Vec::new(), false),
    };

    let op_id = op.event_id;
    let by = op.actor.name.clone();
    let at_ms = op.at_ms;
    let push_escalate = |scan: &mut ThreadScan<'_>,
                         op_delivery: Option<(EventId, beadroll_core::board::Digest128)>,
                         compound_escalate_op: Option<EventId>,
                         initial_thread_state: Option<WatchedThreadState>,
                         out: &mut CollectedBoard| {
        let payload = WatchEventPayload::Escalate {
            previous_kind: previous_kind.clone(),
            op_uid: Some(op_id),
            by: Some(by.clone()),
            at_ms: Some(at_ms),
        };
        let advance = WatchAdvance::Escalate {
            thread_uid: scan.thread.uid,
            op_delivery,
            compound_escalate_op,
            kind: scan.curr.kind.clone(),
            kind_winner_id: scan.curr.kind_winner_id,
            initial_thread_state,
        };
        scan.push_event(out, payload, advance, priority, op_id);
    };
    let push_await = |scan: &mut ThreadScan<'_>, out: &mut CollectedBoard| {
        let initial_thread_state = scan.take_initial();
        let payload = WatchEventPayload::Await {
            previous_awaiting: previous_awaiting.clone(),
            previous_caller_actionable,
            requesters: scan.curr.awaiting.caller_requesters.clone(),
            op_uid: Some(op_id),
            by: Some(by.clone()),
            at_ms: Some(at_ms),
        };
        let advance = WatchAdvance::Await {
            thread_uid: scan.thread.uid,
            op_delivery: Some((op_id, digest)),
            awaiting: scan.curr.awaiting.clone(),
            initial_thread_state,
        };
        scan.push_event(out, payload, advance, InboxPriority::AwaitingYou, op_id);
    };

    match tag {
        AwaitKindTag::Escalated => {
            emitted.escalate = Emitted::Yes;
            let init = scan.take_initial();
            push_escalate(scan, Some((op_id, digest)), None, init, out);
        }
        AwaitKindTag::AwaitAdded => {
            emitted.await_change = Emitted::Yes;
            push_await(scan, out);
        }
        AwaitKindTag::AwaitAndEscalate => {
            emitted.escalate = Emitted::Yes;
            emitted.await_change = Emitted::Yes;
            if !scan
                .prev
                .is_some_and(|p| p.delivered_escalate_ops.contains(&op_id))
            {
                // Defer op_delivery until the second (Await) line flushes so an interruption
                // between the two lines never acknowledges the unflushed Await event.
                let init = scan.take_initial_for_compound_escalate(op_id);
                push_escalate(scan, None, Some(op_id), init, out);
            }
            push_await(scan, out);
        }
    }
}

fn resolve_reply_to(scan: &ThreadScan<'_>, msg: &BoardMessage) -> Option<(String, EventId)> {
    msg.reply_to.map(|rt| {
        let rt_short = scan
            .input
            .projection
            .message_short_id(scan.input.prefix, rt)
            .unwrap_or_else(|| rt.to_string());
        (rt_short, rt)
    })
}

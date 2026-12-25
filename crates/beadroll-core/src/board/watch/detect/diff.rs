use std::collections::{BTreeMap, BTreeSet};

use crate::board::{
    AwaitKindTag, BoardAncestry, BoardMessage, BoardThread, InboxPriority, ThreadContext,
    ValidatedCoverage, classify_standalone_await_tag, is_unseen_event, message_priority,
    thread_is_mine,
};
use crate::id::EventId;

use super::super::cursor_codec::{BoardWatchState, WaitFilter, WatchedThreadState};
use super::invalidation::{collect_retractions, collect_state_diffs, emit_standalone_await};
use super::seed::{
    SeedVisibility, cursor_delivered_or_owned, seen_kind_frontier, snapshot_thread_state,
};
use super::{
    CollectBoardInput, CollectedBoard, MessageAdvance, RetractionFrontier, WatchAdvance,
    WatchEvent, WatchEventPayload,
};
use crate::board::watch::StreamMode;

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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ThreadInvolvement {
    Involved,
    Ended,
}

#[derive(Clone, Copy)]
pub(super) struct StandaloneEmitted {
    pub(super) escalate: Emitted,
    pub(super) await_change: Emitted,
}

pub(super) struct ThreadScan<'a> {
    pub(super) input: &'a CollectBoardInput<'a>,
    pub(super) state: &'a BoardWatchState,
    pub(super) coverage: &'a ValidatedCoverage<'a>,
    pub(super) ancestry: &'a BoardAncestry,
    pub(super) thread: &'a BoardThread,
    pub(super) ctx: ThreadContext,
    pub(super) curr: WatchedThreadState,
    pub(super) prev: Option<&'a WatchedThreadState>,
    pub(super) seed: SeedState,
}

impl ThreadScan<'_> {
    pub(super) fn take_initial(&mut self) -> Option<WatchedThreadState> {
        if self.seed != SeedState::NeedsSeed {
            return None;
        }
        self.seed = SeedState::Seeded;
        let visibility = match self.input.filter {
            WaitFilter::Inbox => SeedVisibility::Inbox(self.input.caller),
            WaitFilter::InboxMine => SeedVisibility::PersonalInbox(self.input.caller),
            WaitFilter::All | WaitFilter::Channel(_) | WaitFilter::Thread { .. } => {
                SeedVisibility::Full
            }
        };
        let mut init = self.curr.clone();
        if init.kind_frontier.is_empty() {
            init.kind_frontier.extend(init.kind_winner_id);
        }
        init.retain_visible_messages(
            self.input.projection,
            self.thread.uid,
            &self.state.cursor,
            self.coverage,
            visibility,
        );
        Some(init)
    }

    pub(super) fn step_escalation(&mut self, id: EventId) -> Option<String> {
        let index = self.curr.kind_frontier.binary_search(&id).err()?;
        self.curr.kind_frontier.insert(index, id);
        // Keep the final register winner even if concurrent heads were delivered out of ID order.
        let winner = if self.curr.kind_frontier.len() == self.thread.kind_heads.len() {
            self.thread.kind_winner()?.0
        } else {
            id
        };
        let kind = self.thread.kind_change(winner)?;
        self.curr.kind_winner_id = Some(winner);
        Some(std::mem::replace(&mut self.curr.kind, kind.to_owned()))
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
        let kind = match &payload {
            WatchEventPayload::Escalate {
                op_uid: Some(id), ..
            } => self.thread.kind_change(*id),
            _ => None,
        }
        .unwrap_or_else(|| self.thread.kind());
        out.events.push(WatchEvent {
            board_alias: self.input.alias.to_owned(),
            board_key: self.state.key.clone(),
            thread_uid: self.thread.uid,
            thread_id,
            channel: self.thread.channel.clone(),
            kind: kind.to_owned(),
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

    pub(super) fn message_id(&self, uid: EventId) -> String {
        self.input
            .projection
            .message_short_id(self.input.prefix, uid)
            .unwrap_or_else(|| uid.to_string())
    }

    fn reply_to(&self, msg: &BoardMessage) -> Option<(String, EventId)> {
        msg.reply_to.map(|uid| (self.message_id(uid), uid))
    }
}

pub(super) fn collect_thread_events(
    input: &CollectBoardInput<'_>,
    state: &BoardWatchState,
    coverage: &ValidatedCoverage<'_>,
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

    let before_len = out.events.len();
    let track_silent = collect_changes(&mut scan, out);
    if track_silent && scan.prev.is_none() && out.events.len() == before_len {
        let seeded = match input.filter {
            WaitFilter::InboxMine => scan.take_initial().unwrap_or(scan.curr),
            _ => scan.curr,
        };
        out.silent_tracks.push((thread.uid, seeded));
    }
}

fn collect_changes(scan: &mut ThreadScan<'_>, out: &mut CollectedBoard) -> bool {
    let is_inbox = scan.input.filter.is_inbox();
    let mine_only = *scan.input.filter == WaitFilter::InboxMine;
    let include_invalidations = scan.input.stream_mode == StreamMode::Stream || !is_inbox;
    let mut candidates: BTreeMap<EventId, ThreadCandidate> = BTreeMap::new();
    let mut owned_active_new: Vec<RetractionFrontier> = Vec::new();
    let mut any_candidate_mine = false;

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
                    owned_active_new.push(RetractionFrontier::from(msg));
                    continue;
                }
                if include_invalidations
                    || is_unseen_event(&scan.state.cursor, scan.coverage, scan.thread.uid, msg_uid)
                {
                    any_candidate_mine |= scan.message_priority(msg).is_mine();
                    candidates.insert(msg_uid, ThreadCandidate::Restore);
                }
                continue;
            }
            if is_owned {
                if scan
                    .prev
                    .is_some_and(|p| !p.known_active_messages.contains(&msg_uid))
                {
                    owned_active_new.push(RetractionFrontier::from(msg));
                }
                continue;
            }
            if is_unseen_event(&scan.state.cursor, scan.coverage, scan.thread.uid, msg_uid) {
                any_candidate_mine |= scan.message_priority(msg).is_mine();
                candidates.insert(msg_uid, ThreadCandidate::Message);
            }
        }

        if is_inbox {
            any_candidate_mine |= collect_standalone_await_candidates(scan, &mut candidates);
        }
    }

    let involves_caller = !mine_only
        || thread_is_mine(scan.input.projection, scan.thread, scan.input.caller)
        || any_candidate_mine;

    if !involves_caller && scan.prev.is_none() {
        return false;
    }

    if !owned_active_new.is_empty() {
        out.owned_active_sync
            .push((scan.thread.uid, owned_active_new));
    }

    if !involves_caller {
        candidates.retain(|&msg_uid, candidate| {
            if !matches!(candidate, ThreadCandidate::Restore) {
                return false;
            }
            let Some(msg) = scan.input.projection.message(msg_uid) else {
                return false;
            };
            if cursor_delivered_or_owned(
                scan.thread.uid,
                msg,
                &scan.state.cursor,
                scan.coverage,
                scan.input.caller,
            ) {
                return true;
            }
            if include_invalidations {
                out.silent_advances.push(WatchAdvance::SuppressedRestore {
                    thread_uid: scan.thread.uid,
                    message: RetractionFrontier::from(msg),
                });
            }
            false
        });
    }

    let standalone = emit_ordered_candidates(scan, candidates, out);
    if include_invalidations {
        let involvement = if involves_caller {
            ThreadInvolvement::Involved
        } else {
            ThreadInvolvement::Ended
        };
        collect_retractions(scan, out);
        collect_state_diffs(scan, standalone, involvement, out);
    }
    true
}

fn collect_standalone_await_candidates(
    scan: &mut ThreadScan<'_>,
    candidates: &mut BTreeMap<EventId, ThreadCandidate>,
) -> bool {
    let mut pending = BTreeSet::new();
    let mut any_mine = false;
    for (op_idx, op) in scan.thread.await_ops.iter().enumerate() {
        if !is_unseen_event(
            &scan.state.cursor,
            scan.coverage,
            scan.thread.uid,
            op.event_id,
        ) {
            continue;
        }
        if let Some((tag, priority)) =
            classify_standalone_await_tag(scan.thread, op, scan.input.caller, scan.ctx)
        {
            let already_delivered_escalate = tag != AwaitKindTag::AwaitAdded
                && scan
                    .ancestry
                    .ancestry_digest(op.event_id)
                    .is_some_and(|digest| {
                        scan.prev
                            .is_some_and(|prev| prev.delivered_escalation(op.event_id, digest))
                    });
            if tag == AwaitKindTag::Escalated && already_delivered_escalate {
                continue;
            }
            any_mine |= priority.is_mine();
            if tag != AwaitKindTag::AwaitAdded && !already_delivered_escalate {
                pending.insert(op.event_id);
            }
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
    if !pending.is_empty()
        && (*scan.input.filter != WaitFilter::InboxMine
            || any_mine
            || thread_is_mine(scan.input.projection, scan.thread, scan.input.caller))
    {
        scan.curr.kind_frontier.retain(|id| !pending.contains(id));
        restore_seen_kind(scan);
    }
    any_mine
}

fn restore_seen_kind(scan: &mut ThreadScan<'_>) {
    let thread = scan.thread;
    let seen = seen_kind_frontier(
        scan.input.projection,
        thread,
        scan.input.caller,
        |id| match scan.prev {
            Some(prev) => prev.kind_frontier.binary_search(&id).is_ok(),
            None => !is_unseen_event(&scan.state.cursor, scan.coverage, thread.uid, id),
        },
    );
    let winner = seen.last().copied().unwrap_or(thread.uid);
    // Only a causally later change can supersede the last flushed kind. A concurrent
    // change by the caller may have already been known before a partial delivery.
    if let Some(prev) = scan.prev
        && !scan
            .ancestry
            .reaches(winner, prev.kind_winner_id.unwrap_or(thread.uid))
    {
        scan.curr.kind.clone_from(&prev.kind);
        scan.curr.kind_winner_id = prev.kind_winner_id;
    } else if let Some(kind) = thread.kind_change(winner) {
        scan.curr.kind = kind.to_owned();
        scan.curr.kind_winner_id = Some(winner);
    }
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
    let is_inbox = scan.input.filter.is_inbox();
    let priority = scan.message_priority(msg);
    let payload = WatchEventPayload::Message {
        msg_uid,
        id: scan.message_id(msg_uid),
        is_root: msg.is_root(),
        author: msg.actor.name.clone(),
        agent: msg.actor.agent.clone(),
        project: msg.actor.project.clone(),
        at_ms: msg.at_ms,
        body: msg.body.clone(),
        mentions: msg.mentions.clone(),
        reply_to: scan.reply_to(msg),
        priority: is_inbox.then_some(priority),
    };
    let advance = WatchAdvance::Message(MessageAdvance {
        thread_uid: scan.thread.uid,
        message: RetractionFrontier::from(msg),
        ancestry_digest: digest,
        initial_thread_state: scan.take_initial(),
    });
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
    let winner = msg.retract_winner();
    let payload = WatchEventPayload::Restore {
        msg_uid,
        id: scan.message_id(msg_uid),
        is_root: msg.is_root(),
        author: msg.actor.name.clone(),
        body: msg.body.clone(),
        mentions: msg.mentions.clone(),
        reply_to: scan.reply_to(msg),
        op_uid: winner.map(|(uid, _)| uid),
        by: winner.map(|(_, h)| h.by.clone()),
        at_ms: winner.map(|(_, h)| h.at_ms),
        reason: winner.and_then(|(_, h)| h.reason.clone()),
    };
    let advance = WatchAdvance::Restore {
        thread_uid: scan.thread.uid,
        message: RetractionFrontier::from(msg),
        ancestry_digest: digest,
    };
    scan.push_event(out, payload, advance, priority, msg_uid);
}

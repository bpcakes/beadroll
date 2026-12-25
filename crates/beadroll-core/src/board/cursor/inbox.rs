use std::collections::BTreeMap;

use super::commit::{BoardInboxDelta, ThreadDeliveryDelta};
use super::coverage::ValidatedCoverage;
use super::{
    BoardCaller, BoardCursor, BoardInboxInput, ChannelScope, InboxItem, InboxItemKind,
    InboxOptions, InboxPlan, InboxPriority, InboxScope, Participation, ThreadAwaitingState,
    ThreadContext, truncate_utf8_preview,
};
use crate::board::ancestry::BoardAncestry;
use crate::board::awaiting::{AwaitOpKind, AwaitOpRecord};
use crate::board::digest::Digest128;
use crate::board::state::{BoardMessage, BoardProjection, BoardThread};
use crate::id::EventId;

struct RankedThread<'a> {
    board_alias: &'a str,
    projection: &'a BoardProjection,
    thread: &'a BoardThread,
    highest_priority: InboxPriority,
    earliest_unseen: EventId,
    ordered_events: Vec<CandidateEvent>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AwaitKindTag {
    AwaitAndEscalate,
    AwaitAdded,
    Escalated,
}

enum CandidateSource {
    Message,
    Await { op_idx: usize, tag: AwaitKindTag },
}

struct CandidateEvent {
    event_id: EventId,
    priority: InboxPriority,
    body_bytes: usize,
    source: CandidateSource,
}

struct ThreadScan<'a> {
    projection: &'a BoardProjection,
    cursor: &'a BoardCursor,
    coverage: &'a ValidatedCoverage<'a>,
    caller: &'a BoardCaller,
    thread: &'a BoardThread,
    ctx: ThreadContext,
}

pub fn plan_board_inbox(
    board_alias: &str,
    projection: &BoardProjection,
    cursor: &BoardCursor,
    caller: &BoardCaller,
    current_project: Option<&str>,
    options: InboxOptions,
) -> InboxPlan {
    plan_board_inbox_scoped(
        board_alias,
        projection,
        cursor,
        caller,
        current_project,
        InboxScope::All,
        options,
    )
}

pub fn plan_board_inbox_scoped(
    board_alias: &str,
    projection: &BoardProjection,
    cursor: &BoardCursor,
    caller: &BoardCaller,
    current_project: Option<&str>,
    scope: InboxScope,
    options: InboxOptions,
) -> InboxPlan {
    plan_multi_board_inbox_scoped(
        &[BoardInboxInput {
            board_alias,
            projection,
            cursor,
            caller,
        }],
        current_project,
        scope,
        options,
    )
}

/// Plan inbox delivery across one or more boards.
///
/// Every planned board receives an entry in `InboxPlan::deltas` (even when 0 items were delivered
/// for that board) so callers committing all planned boards persist newly seeded initial baselines.
pub fn plan_multi_board_inbox(
    inputs: &[BoardInboxInput<'_>],
    current_project: Option<&str>,
    options: InboxOptions,
) -> InboxPlan {
    plan_multi_board_inbox_scoped(inputs, current_project, InboxScope::All, options)
}

/// Plan inbox delivery across one or more boards filtered to `scope`.
pub fn plan_multi_board_inbox_scoped(
    inputs: &[BoardInboxInput<'_>],
    current_project: Option<&str>,
    scope: InboxScope,
    options: InboxOptions,
) -> InboxPlan {
    let mut ranked: Vec<RankedThread<'_>> = Vec::new();
    let mut deltas: BTreeMap<String, BoardInboxDelta> = BTreeMap::new();
    let mut total_unseen = 0usize;

    for input in inputs {
        deltas.entry(input.board_alias.to_owned()).or_default();
        let coverage = ValidatedCoverage::validate_with_projection(input.cursor, input.projection);
        for (&thread_uid, thread) in input.projection.threads() {
            if input.projection.root_retracted(thread_uid) {
                continue;
            }
            if scope == InboxScope::Mine && !thread_is_mine(input.projection, thread, input.caller)
            {
                continue;
            }
            let Some(group) = collect_thread_unseen(input, &coverage, current_project, thread)
            else {
                continue;
            };
            total_unseen = total_unseen.saturating_add(group.ordered_events.len());
            ranked.push(group);
        }
    }

    ranked.sort_unstable_by(|a, b| {
        a.highest_priority
            .cmp(&b.highest_priority)
            .then_with(|| a.earliest_unseen.cmp(&b.earliest_unseen))
            .then_with(|| a.board_alias.cmp(b.board_alias))
            .then_with(|| a.thread.uid.cmp(&b.thread.uid))
    });

    deliver_ranked(ranked, deltas, total_unseen, options)
}

fn deliver_ranked(
    ranked: Vec<RankedThread<'_>>,
    mut deltas: BTreeMap<String, BoardInboxDelta>,
    total_unseen: usize,
    options: InboxOptions,
) -> InboxPlan {
    let mut items = Vec::new();
    let mut used_bytes = 0usize;
    let mut stopped_early = false;
    let mut limited_by_count = false;

    for group in ranked {
        let RankedThread {
            board_alias,
            projection,
            thread,
            ordered_events,
            ..
        } = group;
        let mut delivered_in_thread: Vec<EventId> = Vec::new();
        for candidate in ordered_events {
            if !items.is_empty()
                && used_bytes.saturating_add(candidate.body_bytes) > options.body_budget_bytes
            {
                stopped_early = true;
                break;
            }
            if options.limit.reached(items.len()) {
                limited_by_count = true;
                stopped_early = true;
                break;
            }
            if items.is_empty() {
                let max_body = (candidate.body_bytes > options.body_budget_bytes)
                    .then_some(options.body_budget_bytes);
                let Some(item) =
                    materialize_item(board_alias, projection, thread, candidate, max_body)
                else {
                    continue;
                };
                used_bytes = if item.truncated {
                    options.body_budget_bytes
                } else {
                    used_bytes.saturating_add(item.body_preview.as_deref().map_or(0, str::len))
                };
                let truncated_first = item.truncated;
                delivered_in_thread.push(item.event_id);
                items.push(item);
                if truncated_first {
                    stopped_early = total_unseen > items.len();
                    break;
                }
            } else {
                let body_bytes = candidate.body_bytes;
                let Some(item) = materialize_item(board_alias, projection, thread, candidate, None)
                else {
                    continue;
                };
                used_bytes = used_bytes.saturating_add(body_bytes);
                delivered_in_thread.push(item.event_id);
                items.push(item);
            }
        }
        if !delivered_in_thread.is_empty() {
            record_thread_delta(
                &mut deltas,
                board_alias,
                thread.uid,
                projection.ancestry(),
                &delivered_in_thread,
            );
        }
        if stopped_early {
            break;
        }
    }

    InboxPlan {
        has_more: stopped_early || items.len() < total_unseen,
        limited_by_count,
        items,
        total_unseen,
        deltas,
    }
}

fn materialize_item(
    board_alias: &str,
    projection: &BoardProjection,
    thread: &BoardThread,
    candidate: CandidateEvent,
    truncate_to: Option<usize>,
) -> Option<InboxItem> {
    match candidate.source {
        CandidateSource::Message => {
            let msg = projection.message(candidate.event_id)?;
            let kind = if msg.is_root() {
                InboxItemKind::ThreadOpen {
                    channel: thread.channel.clone(),
                    kind: thread.kind().to_owned(),
                }
            } else {
                InboxItemKind::Reply {
                    reply_to: msg.reply_to,
                }
            };
            let (body_preview, truncated) = match truncate_to {
                Some(limit) => {
                    let (preview, truncated) = truncate_utf8_preview(&msg.body, limit);
                    (Some(preview.to_owned()), truncated)
                }
                None => (Some(msg.body.clone()), false),
            };
            Some(InboxItem {
                board_alias: board_alias.to_owned(),
                thread_uid: thread.uid,
                event_id: candidate.event_id,
                channel: thread.channel.clone(),
                actor: msg.actor.clone(),
                at_ms: msg.at_ms,
                priority: candidate.priority,
                kind,
                body_preview,
                truncated,
            })
        }
        CandidateSource::Await { op_idx, tag } => {
            let op = thread.await_ops.get(op_idx)?;
            let AwaitOpKind::ThreadAwait {
                await_add, kind, ..
            } = &op.kind
            else {
                return None;
            };
            let item_kind = match tag {
                AwaitKindTag::AwaitAndEscalate => InboxItemKind::AwaitAndEscalate {
                    added_handles: await_add.clone(),
                    kind: kind.clone()?,
                },
                AwaitKindTag::AwaitAdded => InboxItemKind::AwaitAdded {
                    added_handles: await_add.clone(),
                },
                AwaitKindTag::Escalated => InboxItemKind::Escalated {
                    kind: kind.clone()?,
                },
            };
            Some(InboxItem {
                board_alias: board_alias.to_owned(),
                thread_uid: thread.uid,
                event_id: op.event_id,
                channel: thread.channel.clone(),
                actor: op.actor.clone(),
                at_ms: op.at_ms,
                priority: candidate.priority,
                kind: item_kind,
                body_preview: None,
                truncated: false,
            })
        }
    }
}

fn record_thread_delta(
    deltas: &mut BTreeMap<String, BoardInboxDelta>,
    board_alias: &str,
    thread_uid: EventId,
    ancestry: &BoardAncestry,
    delivered_ids: &[EventId],
) {
    let delivered_events: Vec<(EventId, Digest128)> = delivered_ids
        .iter()
        .filter_map(|&id| Some((id, ancestry.ancestry_digest(id)?)))
        .collect();
    deltas
        .entry(board_alias.to_owned())
        .or_default()
        .threads
        .insert(thread_uid, ThreadDeliveryDelta { delivered_events });
}

fn collect_thread_unseen<'a>(
    input: &BoardInboxInput<'a>,
    coverage: &ValidatedCoverage<'_>,
    current_project: Option<&str>,
    thread: &'a BoardThread,
) -> Option<RankedThread<'a>> {
    let ancestry = input.projection.ancestry();
    let ctx = ThreadContext::for_thread(input.projection, thread, input.caller, current_project);
    let scan = ThreadScan {
        projection: input.projection,
        cursor: input.cursor,
        coverage,
        caller: input.caller,
        thread,
        ctx,
    };

    let mut by_id: BTreeMap<EventId, CandidateEvent> = BTreeMap::new();
    collect_unseen_messages(&scan, &mut by_id);
    collect_unseen_awaits(&scan, &mut by_id);

    let earliest_unseen = *by_id.keys().next()?;
    let highest_priority = by_id
        .values()
        .map(|ev| ev.priority)
        .min()
        .unwrap_or(InboxPriority::Elsewhere);
    let ids: Vec<EventId> = by_id.keys().copied().collect();
    let ordered_events: Vec<CandidateEvent> = ancestry
        .poset_order(&ids)
        .into_iter()
        .filter_map(|id| by_id.remove(&id))
        .collect();

    Some(RankedThread {
        board_alias: input.board_alias,
        projection: input.projection,
        thread,
        highest_priority,
        earliest_unseen,
        ordered_events,
    })
}

fn collect_unseen_messages(scan: &ThreadScan<'_>, by_id: &mut BTreeMap<EventId, CandidateEvent>) {
    for &msg_uid in &scan.thread.message_order {
        let Some(msg) = scan.projection.message(msg_uid) else {
            continue;
        };
        if msg.is_retracted() || scan.caller.owns(&msg.actor) {
            continue;
        }
        if !is_unseen_event(scan.cursor, scan.coverage, scan.thread.uid, msg_uid) {
            continue;
        }
        let priority = message_priority(scan.projection, scan.caller, msg, scan.ctx);
        by_id.insert(
            msg_uid,
            CandidateEvent {
                event_id: msg_uid,
                priority,
                body_bytes: msg.body.len(),
                source: CandidateSource::Message,
            },
        );
    }
}

fn collect_unseen_awaits(scan: &ThreadScan<'_>, by_id: &mut BTreeMap<EventId, CandidateEvent>) {
    for (op_idx, op) in scan.thread.await_ops.iter().enumerate() {
        if !is_unseen_event(scan.cursor, scan.coverage, scan.thread.uid, op.event_id) {
            continue;
        }
        let Some((tag, priority)) =
            classify_standalone_await_tag(scan.thread, op, scan.caller, scan.ctx)
        else {
            continue;
        };
        by_id.insert(
            op.event_id,
            CandidateEvent {
                event_id: op.event_id,
                priority,
                body_bytes: 0,
                source: CandidateSource::Await { op_idx, tag },
            },
        );
    }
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
    let messages = thread
        .message_order
        .iter()
        .filter(|&&msg_uid| {
            projection.message(msg_uid).is_some_and(|msg| {
                !msg.is_retracted()
                    && !caller.owns(&msg.actor)
                    && is_unseen_event(cursor, &coverage, thread_uid, msg_uid)
            })
        })
        .count();
    let awaits = thread
        .await_ops
        .iter()
        .filter(|op| {
            is_unseen_event(cursor, &coverage, thread_uid, op.event_id)
                && classify_standalone_await_tag(thread, op, caller, ctx).is_some()
        })
        .count();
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

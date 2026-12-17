use std::collections::BTreeMap;

use super::baseline::{ValidatedCoverage, head_refs_from_ids, maximal_ids};
use super::commit::{BoardInboxDelta, ThreadDeliveryDelta};
use super::{
    BoardCaller, BoardCursor, BoardInboxInput, InboxItem, InboxItemKind, InboxOptions, InboxPlan,
    InboxPriority, truncate_utf8_preview,
};
use crate::board::ancestry::BoardAncestry;
use crate::board::awaiting::{AwaitOpKind, AwaitOpRecord};
use crate::board::digest::Digest128;
use crate::board::state::{BoardMessage, BoardProjection, BoardThread};
use crate::id::EventId;

struct RankedThread<'a> {
    board_alias: &'a str,
    projection: &'a BoardProjection,
    thread_uid: EventId,
    highest_priority: InboxPriority,
    earliest_unseen: EventId,
    ordered_events: Vec<PlannedEvent>,
}

struct PlannedEvent {
    item: InboxItem,
    body_bytes: usize,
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
pub(super) struct ThreadContext {
    pub(super) awaiting: ThreadAwaitingState,
    pub(super) participation: Participation,
    pub(super) channel_scope: ChannelScope,
}

pub fn plan_board_inbox(
    board_alias: &str,
    projection: &BoardProjection,
    cursor: &BoardCursor,
    caller: &BoardCaller,
    current_project: Option<&str>,
    options: InboxOptions,
) -> InboxPlan {
    plan_multi_board_inbox(
        &[BoardInboxInput {
            board_alias,
            projection,
            cursor,
        }],
        caller,
        current_project,
        options,
    )
}

pub fn plan_multi_board_inbox(
    inputs: &[BoardInboxInput<'_>],
    caller: &BoardCaller,
    current_project: Option<&str>,
    options: InboxOptions,
) -> InboxPlan {
    let mut ranked: Vec<RankedThread<'_>> = Vec::new();
    let mut total_unseen = 0usize;

    for input in inputs {
        let ancestry = input.projection.ancestry();
        let coverage = ValidatedCoverage::validate(input.cursor, ancestry);
        for (&thread_uid, thread) in input.projection.threads() {
            if input.projection.root_retracted(thread_uid) {
                continue;
            }
            let Some(group) = collect_thread_unseen(
                input.board_alias,
                input.projection,
                input.cursor,
                &coverage,
                caller,
                current_project,
                thread,
            ) else {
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
            .then_with(|| a.thread_uid.cmp(&b.thread_uid))
    });

    let mut items = Vec::new();
    let mut deltas: BTreeMap<String, BoardInboxDelta> = BTreeMap::new();
    let mut used_bytes = 0usize;
    let mut stopped_early = false;

    'outer: for group in ranked {
        let mut delivered_in_thread: Vec<EventId> = Vec::new();
        for mut planned in group.ordered_events {
            if items.len() >= options.limit {
                stopped_early = true;
                break;
            }
            if items.is_empty() {
                if planned.body_bytes > options.body_budget_bytes
                    && let Some(body) = planned.item.body_preview.as_deref()
                {
                    let (preview, truncated) =
                        truncate_utf8_preview(body, options.body_budget_bytes);
                    planned.item.body_preview = Some(preview.to_owned());
                    planned.item.truncated = truncated;
                    used_bytes = options.body_budget_bytes;
                } else {
                    used_bytes = used_bytes.saturating_add(planned.body_bytes);
                }
                delivered_in_thread.push(planned.item.event_id);
                items.push(planned.item);
                if used_bytes >= options.body_budget_bytes
                    && items.last().is_some_and(|it| it.truncated)
                {
                    stopped_early = total_unseen > items.len();
                    record_thread_delta(
                        &mut deltas,
                        group.board_alias,
                        group.thread_uid,
                        group.projection.ancestry(),
                        &delivered_in_thread,
                    );
                    break 'outer;
                }
            } else if used_bytes.saturating_add(planned.body_bytes) > options.body_budget_bytes {
                stopped_early = true;
                break;
            } else {
                used_bytes = used_bytes.saturating_add(planned.body_bytes);
                delivered_in_thread.push(planned.item.event_id);
                items.push(planned.item);
            }
        }
        if !delivered_in_thread.is_empty() {
            record_thread_delta(
                &mut deltas,
                group.board_alias,
                group.thread_uid,
                group.projection.ancestry(),
                &delivered_in_thread,
            );
        }
        if stopped_early {
            break;
        }
    }

    InboxPlan {
        has_more: stopped_early || items.len() < total_unseen,
        items,
        total_unseen,
        deltas,
    }
}

fn record_thread_delta(
    deltas: &mut BTreeMap<String, BoardInboxDelta>,
    board_alias: &str,
    thread_uid: EventId,
    ancestry: &BoardAncestry,
    delivered_ids: &[EventId],
) {
    let maximal = maximal_ids(ancestry, delivered_ids.iter().copied());
    let delivered_heads = head_refs_from_ids(ancestry, &maximal);
    let delivered_events: Vec<(EventId, Digest128)> = delivered_ids
        .iter()
        .filter_map(|&id| Some((id, ancestry.ancestry_digest(id)?)))
        .collect();
    deltas
        .entry(board_alias.to_owned())
        .or_default()
        .threads
        .insert(
            thread_uid,
            ThreadDeliveryDelta {
                delivered_heads,
                delivered_events,
            },
        );
}

struct ThreadScan<'a> {
    board_alias: &'a str,
    projection: &'a BoardProjection,
    cursor: &'a BoardCursor,
    coverage: &'a ValidatedCoverage,
    caller: &'a BoardCaller,
    thread: &'a BoardThread,
    ctx: ThreadContext,
}

fn collect_thread_unseen<'a>(
    board_alias: &'a str,
    projection: &'a BoardProjection,
    cursor: &BoardCursor,
    coverage: &ValidatedCoverage,
    caller: &BoardCaller,
    current_project: Option<&str>,
    thread: &BoardThread,
) -> Option<RankedThread<'a>> {
    let ancestry = projection.ancestry();
    let ctx = ThreadContext {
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
    };
    let scan = ThreadScan {
        board_alias,
        projection,
        cursor,
        coverage,
        caller,
        thread,
        ctx,
    };

    let mut by_id: BTreeMap<EventId, PlannedEvent> = BTreeMap::new();
    collect_unseen_messages(&scan, &mut by_id);
    collect_unseen_awaits(&scan, &mut by_id);

    if by_id.is_empty() {
        return None;
    }

    let earliest_unseen = *by_id.keys().next()?;
    let highest_priority = by_id
        .values()
        .map(|ev| ev.item.priority)
        .min()
        .unwrap_or(InboxPriority::Elsewhere);
    let ids: Vec<EventId> = by_id.keys().copied().collect();
    let ordered_ids = ancestry.poset_order(&ids);
    let ordered_events: Vec<PlannedEvent> = ordered_ids
        .into_iter()
        .filter_map(|id| by_id.remove(&id))
        .collect();

    Some(RankedThread {
        board_alias,
        projection,
        thread_uid: thread.uid,
        highest_priority,
        earliest_unseen,
        ordered_events,
    })
}

fn collect_unseen_messages(scan: &ThreadScan<'_>, by_id: &mut BTreeMap<EventId, PlannedEvent>) {
    let ancestry = scan.projection.ancestry();
    for &msg_uid in &scan.thread.message_order {
        let Some(msg) = scan.projection.message(msg_uid) else {
            continue;
        };
        if msg.is_retracted() || scan.caller.owns(&msg.actor) {
            continue;
        }
        if !is_unseen_event(
            scan.cursor,
            scan.coverage,
            ancestry,
            scan.thread.uid,
            msg_uid,
        ) {
            continue;
        }
        let priority = message_priority(scan.projection, scan.caller, msg, scan.ctx);
        let kind = if msg.is_root() {
            InboxItemKind::ThreadOpen {
                channel: scan.thread.channel.clone(),
                kind: scan.thread.kind().to_owned(),
            }
        } else {
            InboxItemKind::Reply {
                reply_to: msg.reply_to,
            }
        };
        let body_bytes = msg.body.len();
        by_id.insert(
            msg_uid,
            PlannedEvent {
                item: InboxItem {
                    board_alias: scan.board_alias.to_owned(),
                    thread_uid: scan.thread.uid,
                    event_id: msg_uid,
                    channel: scan.thread.channel.clone(),
                    actor: msg.actor.clone(),
                    at_ms: msg.at_ms,
                    priority,
                    kind,
                    body_preview: Some(msg.body.clone()),
                    truncated: false,
                },
                body_bytes,
            },
        );
    }
}

fn collect_unseen_awaits(scan: &ThreadScan<'_>, by_id: &mut BTreeMap<EventId, PlannedEvent>) {
    let ancestry = scan.projection.ancestry();
    for op in &scan.thread.await_ops {
        let Some((kind, priority)) =
            classify_standalone_await_op(scan.thread, op, scan.caller, scan.ctx)
        else {
            continue;
        };
        if !is_unseen_event(
            scan.cursor,
            scan.coverage,
            ancestry,
            scan.thread.uid,
            op.event_id,
        ) {
            continue;
        }
        by_id.insert(
            op.event_id,
            PlannedEvent {
                item: InboxItem {
                    board_alias: scan.board_alias.to_owned(),
                    thread_uid: scan.thread.uid,
                    event_id: op.event_id,
                    channel: scan.thread.channel.clone(),
                    actor: op.actor.clone(),
                    at_ms: op.at_ms,
                    priority,
                    kind,
                    body_preview: None,
                    truncated: false,
                },
                body_bytes: 0,
            },
        );
    }
}

fn is_unseen_event(
    cursor: &BoardCursor,
    coverage: &ValidatedCoverage,
    ancestry: &BoardAncestry,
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
    !coverage.covers(ancestry, thread_uid, event_id)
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

fn channel_matches_project(channel: &str, current_project: Option<&str>) -> bool {
    let Some(project) = current_project else {
        return false;
    };
    channel == project
        || channel
            .strip_prefix(project)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn message_priority(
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

pub(super) fn classify_standalone_await_op(
    thread: &BoardThread,
    op: &AwaitOpRecord,
    caller: &BoardCaller,
    ctx: ThreadContext,
) -> Option<(InboxItemKind, InboxPriority)> {
    if caller.owns(&op.actor) {
        return None;
    }
    let AwaitOpKind::ThreadAwait {
        await_add, kind, ..
    } = &op.kind
    else {
        return None;
    };
    let newly_awaiting = await_add.iter().any(|h| h == caller.handle())
        && thread
            .awaiting
            .explicit
            .get(caller.handle())
            .is_some_and(|tags| tags.contains_key(&op.event_id));
    let escalating_callers_thread = kind.is_some()
        && thread.kind_heads.contains_key(&op.event_id)
        && (ctx.participation == Participation::Participated
            || ctx.awaiting == ThreadAwaitingState::AwaitingCaller);

    match (newly_awaiting, escalating_callers_thread, kind.as_ref()) {
        (true, true, Some(kind)) => Some((
            InboxItemKind::AwaitAndEscalate {
                added_handles: await_add.clone(),
                kind: kind.clone(),
            },
            InboxPriority::AwaitingYou,
        )),
        (true, _, _) => Some((
            InboxItemKind::AwaitAdded {
                added_handles: await_add.clone(),
            },
            InboxPriority::AwaitingYou,
        )),
        (false, true, Some(kind)) => {
            let priority = if ctx.awaiting == ThreadAwaitingState::AwaitingCaller {
                InboxPriority::AwaitingYou
            } else if ctx.participation == Participation::Participated {
                InboxPriority::Participated
            } else if ctx.channel_scope == ChannelScope::CurrentProject {
                InboxPriority::ProjectChannel
            } else {
                InboxPriority::Elsewhere
            };
            Some((InboxItemKind::Escalated { kind: kind.clone() }, priority))
        }
        _ => None,
    }
}

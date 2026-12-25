use std::collections::BTreeMap;

use super::commit::{BoardInboxDelta, ThreadDeliveryDelta};
use super::coverage::ValidatedCoverage;
pub use super::unseen::{
    AwaitKindTag, ThreadUnseen, classify_standalone_await_tag, count_thread_unseen,
    is_unseen_event, message_priority, thread_is_mine,
};
use super::unseen::{unseen_thread_awaits, unseen_thread_messages};
use super::{
    BoardCaller, BoardCursor, BoardInboxInput, InboxItem, InboxItemKind, InboxOptions, InboxPlan,
    InboxPriority, InboxScope, ThreadContext, truncate_utf8_preview,
};
use crate::board::ancestry::BoardAncestry;
use crate::board::awaiting::AwaitOpKind;
use crate::board::digest::Digest128;
use crate::board::state::{BoardProjection, BoardThread};
use crate::id::EventId;

struct RankedThread<'a> {
    board_alias: &'a str,
    projection: &'a BoardProjection,
    thread: &'a BoardThread,
    highest_priority: InboxPriority,
    earliest_unseen: EventId,
    ordered_events: Vec<CandidateEvent>,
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
    let mut by_id: BTreeMap<EventId, CandidateEvent> = BTreeMap::new();

    for msg in unseen_thread_messages(
        input.projection,
        input.cursor,
        coverage,
        input.caller,
        thread,
    ) {
        let priority = message_priority(input.projection, input.caller, msg, ctx);
        by_id.insert(
            msg.uid,
            CandidateEvent {
                event_id: msg.uid,
                priority,
                body_bytes: msg.body.len(),
                source: CandidateSource::Message,
            },
        );
    }

    for (op_idx, op, tag, priority) in
        unseen_thread_awaits(input.cursor, coverage, input.caller, thread, ctx)
    {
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

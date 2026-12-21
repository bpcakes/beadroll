use beadroll_core::board::watch::{WaitFilter, WatchEvent, WatchEventPayload};
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Value};
use beadroll_core::time::event_time;

use crate::cli::visible;
use crate::commands::board::details::MessageView;
use crate::commands::board::{BoardScope, Freshness, SkippedBoard, u64_value};
use crate::commands::{Line, Reply, Tone};

fn event_label(payload: &WatchEventPayload) -> (&'static str, Tone) {
    match payload {
        WatchEventPayload::Message { .. } => ("message", Tone::Plain),
        WatchEventPayload::Await { .. } => ("await", Tone::Warning),
        WatchEventPayload::Escalate { .. } => ("escalate", Tone::Urgent),
        WatchEventPayload::Status { .. } => ("status", Tone::Strong),
        WatchEventPayload::Retract { .. } => ("retract", Tone::Warning),
        WatchEventPayload::Restore { .. } => ("restore", Tone::Strong),
    }
}

pub(super) fn event_to_value(event: &WatchEvent) -> Value {
    let handoffs: Vec<Value> = event
        .caller_handoffs
        .map(|kind| kind.as_wire_slice())
        .unwrap_or_default()
        .iter()
        .copied()
        .map(Value::from)
        .collect();
    let fields = Fields::new()
        .with("type", event_label(&event.payload).0)
        .with("board", event.board_alias.as_str())
        .with("thread_id", event.thread_id.as_str())
        .with("thread_uid", event.thread_uid.to_string())
        .with("channel", event.channel.as_str())
        .with("kind", event.kind.as_str())
        .with("status", event.status.as_str())
        .with("root_retracted", event.root_retracted)
        .with("awaiting", event.awaiting.clone())
        .with("caller_actionable", event.caller_actionable)
        .with("caller_handoffs", Value::Array(handoffs));

    payload_fields(fields, &event.payload).into_value()
}

fn payload_fields(mut fields: Fields, payload: &WatchEventPayload) -> Fields {
    use WatchEventPayload::*;
    match payload {
        Message {
            msg_uid,
            id,
            is_root,
            author,
            agent,
            project,
            at_ms,
            body,
            mentions,
            reply_to,
            priority,
        } => {
            fields = fields
                .with("id", id.as_str())
                .with("uid", msg_uid.to_string())
                .with("is_root", *is_root)
                .with("author", author.as_str())
                .with("at_ms", u64_value(*at_ms))
                .with("at", event_time(*at_ms))
                .with("body", body.as_str())
                .with("mentions", mentions.clone())
                .with_some("agent", agent.as_deref())
                .with_some("project", project.as_deref());
            fields = MessageView::full(body).with_fields(fields);
            return with_opt_reply_to(fields, reply_to.as_ref())
                .with_some("priority", priority.map(|p| p.as_str()));
        }
        Await {
            previous_awaiting,
            previous_caller_actionable,
            requesters,
            ..
        } => {
            fields = fields
                .with("previous_awaiting", previous_awaiting.clone())
                .with("previous_caller_actionable", *previous_caller_actionable)
                .with("requesters", requesters.clone());
        }
        Escalate { previous_kind, .. } => {
            fields = fields.with("previous_kind", previous_kind.as_str());
        }
        Status {
            previous_status, ..
        } => {
            fields = fields.with("previous_status", previous_status.as_str());
        }
        Retract {
            msg_uid,
            id,
            is_root,
            author,
            ..
        }
        | Restore {
            msg_uid,
            id,
            is_root,
            author,
            ..
        } => {
            fields = fields
                .with("id", id.as_str())
                .with("uid", msg_uid.to_string())
                .with("is_root", *is_root)
                .with("author", author.as_str());
            fields = if let Restore {
                body,
                mentions,
                reply_to,
                ..
            } = payload
            {
                fields = MessageView::full(body).with_fields(fields);
                with_opt_reply_to(
                    fields
                        .with("body", body.as_str())
                        .with("mentions", mentions.clone()),
                    reply_to.as_ref(),
                )
            } else {
                fields.with("body", Value::Null)
            };
        }
    }
    append_op_meta(fields, payload)
}

fn append_op_meta(fields: Fields, payload: &WatchEventPayload) -> Fields {
    use WatchEventPayload::*;
    let (uid_key, op_uid, by, at_ms, reason) = match payload {
        Message { .. } => return fields,
        Await {
            op_uid, by, at_ms, ..
        }
        | Escalate {
            op_uid, by, at_ms, ..
        } => ("uid", op_uid, by, at_ms, None),
        Status {
            op_uid,
            by,
            at_ms,
            reason,
            ..
        } => ("uid", op_uid, by, at_ms, reason.as_deref()),
        Retract {
            op_uid,
            by,
            at_ms,
            reason,
            ..
        }
        | Restore {
            op_uid,
            by,
            at_ms,
            reason,
            ..
        } => ("event_uid", op_uid, by, at_ms, reason.as_deref()),
    };
    fields
        .with_some(uid_key, op_uid.map(|id| id.to_string()))
        .with_some("by", by.as_deref())
        .with_some("at_ms", at_ms.map(u64_value))
        .with_some("at", at_ms.map(event_time))
        .with_some("reason", reason)
}

fn with_opt_reply_to(fields: Fields, reply_to: Option<&(String, EventId)>) -> Fields {
    match reply_to {
        Some((rt_id, rt_uid)) => fields
            .with("reply_to", rt_id.as_str())
            .with("reply_to_uid", rt_uid.to_string()),
        None => fields,
    }
}

pub(super) struct BatchReplyContext<'a> {
    pub(super) events: &'a [WatchEvent],
    pub(super) filter: &'a WaitFilter,
    pub(super) scope: BoardScope,
    pub(super) board_names: Vec<String>,
    pub(super) single_handle: Option<&'a str>,
    pub(super) freshness: Freshness,
    pub(super) skipped: &'a [SkippedBoard],
}

pub(super) fn render_batch_reply(ctx: BatchReplyContext<'_>) -> Reply {
    let values: Vec<Value> = ctx.events.iter().map(event_to_value).collect();
    let mut lines = Vec::new();
    for event in ctx.events {
        push_event_lines(event, ctx.scope, &mut lines);
    }

    let fields = Fields::new()
        .with("events", values)
        .with("count", ctx.events.len() as i64)
        .with("mode", ctx.filter.mode_name())
        .with("stale", ctx.freshness.is_stale());
    ctx.scope.reply(
        fields,
        lines,
        ctx.board_names,
        ctx.single_handle,
        ctx.skipped,
    )
}

fn push_event_lines(event: &WatchEvent, scope: BoardScope, lines: &mut Vec<Line>) {
    let (label, tone) = event_label(&event.payload);
    let mut header = Line::toned(tone, format!("[{label}]"))
        .with(Tone::Plain, " ")
        .with(Tone::Id, &event.thread_id);
    if scope == BoardScope::Multi {
        header = header.with(Tone::Plain, format!(" [{}]", event.board_alias));
    }
    header = header.with(Tone::Strong, format!("  {}", visible(&event.channel)));

    match &event.payload {
        WatchEventPayload::Message {
            id,
            author,
            at_ms,
            body,
            ..
        } => {
            header = with_msg_id(header, id, &event.thread_id)
                .with(Tone::Who, format!("  {}", visible(author)))
                .with(Tone::Dim, format!("  {}", event_time(*at_ms)));
            lines.push(header);
            MessageView::full(body).push_lines("  ", lines);
        }
        WatchEventPayload::Restore {
            id,
            author,
            body,
            by,
            at_ms,
            ..
        } => {
            header = with_msg_id(header, id, &event.thread_id)
                .with(Tone::Who, format!("  {}", visible(author)));
            header = with_opt_header(header, Tone::Dim, by.as_deref(), "restored by");
            header = with_opt_time(header, *at_ms);
            lines.push(header);
            MessageView::full(body).push_lines("  ", lines);
        }
        WatchEventPayload::Retract { .. }
        | WatchEventPayload::Status { .. }
        | WatchEventPayload::Escalate { .. }
        | WatchEventPayload::Await { .. } => {
            push_invalidation_lines(header, event, lines);
        }
    }
}

fn push_invalidation_lines(mut header: Line, event: &WatchEvent, lines: &mut Vec<Line>) {
    match &event.payload {
        WatchEventPayload::Retract {
            id,
            is_root,
            by,
            at_ms,
            reason,
            ..
        } => {
            header = with_msg_id(header, id, &event.thread_id);
            if *is_root {
                header = header.with(Tone::Warning, "  [root]");
            }
            header = with_opt_header(header, Tone::Who, by.as_deref(), "by");
            header = with_opt_time(header, *at_ms);
            lines.push(header);
            push_opt_reason(reason.as_deref(), lines);
        }
        WatchEventPayload::Status {
            previous_status,
            by,
            at_ms,
            reason,
            ..
        } => {
            header = header.with(
                Tone::Plain,
                format!(
                    "  {} -> {}",
                    previous_status.as_str(),
                    event.status.as_str()
                ),
            );
            header = with_opt_header(header, Tone::Who, by.as_deref(), "by");
            header = with_opt_time(header, *at_ms);
            lines.push(header);
            push_opt_reason(reason.as_deref(), lines);
        }
        WatchEventPayload::Escalate {
            previous_kind,
            by,
            at_ms,
            ..
        } => {
            header = header.with(
                Tone::Plain,
                format!("  {} -> {}", visible(previous_kind), visible(&event.kind)),
            );
            header = with_opt_header(header, Tone::Who, by.as_deref(), "by");
            header = with_opt_time(header, *at_ms);
            lines.push(header);
        }
        WatchEventPayload::Await { by, at_ms, .. } => {
            let summary = if event.awaiting.is_empty() {
                "cleared".to_owned()
            } else {
                format!("awaiting: {}", event.awaiting.join(", "))
            };
            header = header.with(Tone::Who, format!("  {summary}"));
            header = with_opt_header(header, Tone::Dim, by.as_deref(), "by");
            header = with_opt_time(header, *at_ms);
            lines.push(header);
        }
        WatchEventPayload::Message { .. } | WatchEventPayload::Restore { .. } => {}
    }
}

fn with_msg_id(header: Line, id: &str, thread_id: &str) -> Line {
    if id != thread_id {
        header.with(Tone::Id, format!("  ({id})"))
    } else {
        header
    }
}

fn with_opt_header(header: Line, tone: Tone, actor: Option<&str>, label: &str) -> Line {
    match actor {
        Some(by) => header.with(tone, format!("  {label} {}", visible(by))),
        None => header,
    }
}

fn with_opt_time(header: Line, at_ms: Option<u64>) -> Line {
    match at_ms {
        Some(ts) => header.with(Tone::Dim, format!("  {}", event_time(ts))),
        None => header,
    }
}

fn push_opt_reason(reason: Option<&str>, lines: &mut Vec<Line>) {
    if let Some(reason) = reason {
        lines.push(Line::toned(
            Tone::Plain,
            format!("  reason: {}", visible(reason)),
        ));
    }
}

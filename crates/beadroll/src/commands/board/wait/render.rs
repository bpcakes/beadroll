use beadroll_core::id::EventId;
use beadroll_core::json::{self, Fields, Format, Value};
use beadroll_core::time::event_time;

use super::cursor_codec::WaitFilter;
use super::detect::{WatchEvent, WatchEventPayload};
use crate::cli::{visible, visible_multiline};
use crate::commands::board::{BoardScope, Freshness, SkippedBoard, skipped_to_values, u64_value};
use crate::commands::{Failure, Line, Reply, Tone};

pub(super) fn event_type_name(payload: &WatchEventPayload) -> &'static str {
    match payload {
        WatchEventPayload::Message { .. } => "message",
        WatchEventPayload::Await { .. } => "await",
        WatchEventPayload::Escalate { .. } => "escalate",
        WatchEventPayload::Status { .. } => "status",
        WatchEventPayload::Retract { .. } => "retract",
        WatchEventPayload::Restore { .. } => "restore",
    }
}

pub(super) fn event_to_value(event: &WatchEvent) -> Value {
    let handoffs: Vec<Value> = match event.caller_handoffs {
        Some(kind) => kind
            .as_wire_slice()
            .iter()
            .copied()
            .map(Value::from)
            .collect(),
        None => Vec::new(),
    };
    let fields = Fields::new()
        .with("type", event_type_name(&event.payload))
        .with("board", event.board_alias.as_str())
        .with("thread_id", event.thread_id.as_str())
        .with("thread_uid", event.thread_uid.to_string())
        .with("channel", event.channel.as_str())
        .with("kind", event.kind.as_str())
        .with("status", event.status.as_str())
        .with("root_retracted", event.root_retracted)
        .with("awaiting", event.awaiting.clone())
        .with("caller_actionable", event.caller_actionable)
        .with("caller_handoffs", handoffs);

    let fields = match &event.payload {
        WatchEventPayload::Message { .. } => append_message_fields(fields, &event.payload),
        WatchEventPayload::Await { .. } => append_await_fields(fields, &event.payload),
        WatchEventPayload::Escalate { .. } => append_escalate_fields(fields, &event.payload),
        WatchEventPayload::Status { .. } => append_status_fields(fields, &event.payload),
        WatchEventPayload::Retract { .. } => append_retract_fields(fields, &event.payload),
        WatchEventPayload::Restore { .. } => append_restore_fields(fields, &event.payload),
    };
    fields.into_value()
}

fn append_message_fields(mut fields: Fields, payload: &WatchEventPayload) -> Fields {
    let WatchEventPayload::Message {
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
    } = payload
    else {
        return fields;
    };
    fields = fields
        .with("id", id.as_str())
        .with("uid", msg_uid.to_string())
        .with("is_root", *is_root)
        .with("author", author.as_str())
        .with("at_ms", u64_value(*at_ms))
        .with("at", event_time(*at_ms))
        .with("body", body.as_str())
        .with("mentions", mentions.clone());
    fields = with_opt_str(fields, "agent", agent.as_deref());
    fields = with_opt_str(fields, "project", project.as_deref());
    fields = with_opt_reply_to(fields, reply_to.as_ref());
    with_opt_str(fields, "priority", priority.map(|p| p.as_str()))
}

fn append_await_fields(mut fields: Fields, payload: &WatchEventPayload) -> Fields {
    let WatchEventPayload::Await {
        previous_awaiting,
        previous_caller_actionable,
        requesters,
        op_uid,
        by,
        at_ms,
    } = payload
    else {
        return fields;
    };
    fields = fields
        .with("previous_awaiting", previous_awaiting.clone())
        .with("previous_caller_actionable", *previous_caller_actionable)
        .with("requesters", requesters.clone());
    append_op_meta(fields, "uid", *op_uid, by.as_deref(), *at_ms, None)
}

fn append_escalate_fields(mut fields: Fields, payload: &WatchEventPayload) -> Fields {
    let WatchEventPayload::Escalate {
        previous_kind,
        op_uid,
        by,
        at_ms,
    } = payload
    else {
        return fields;
    };
    fields = fields.with("previous_kind", previous_kind.as_str());
    append_op_meta(fields, "uid", *op_uid, by.as_deref(), *at_ms, None)
}

fn append_status_fields(mut fields: Fields, payload: &WatchEventPayload) -> Fields {
    let WatchEventPayload::Status {
        previous_status,
        op_uid,
        by,
        at_ms,
        reason,
    } = payload
    else {
        return fields;
    };
    fields = fields.with("previous_status", previous_status.as_str());
    append_op_meta(
        fields,
        "uid",
        *op_uid,
        by.as_deref(),
        *at_ms,
        reason.as_deref(),
    )
}

fn append_retract_fields(mut fields: Fields, payload: &WatchEventPayload) -> Fields {
    let WatchEventPayload::Retract {
        msg_uid,
        id,
        is_root,
        author,
        op_uid,
        by,
        at_ms,
        reason,
    } = payload
    else {
        return fields;
    };
    fields = fields
        .with("id", id.as_str())
        .with("uid", msg_uid.to_string())
        .with("is_root", *is_root)
        .with("author", author.as_str())
        .with("body", Value::Null);
    append_op_meta(
        fields,
        "event_uid",
        *op_uid,
        by.as_deref(),
        *at_ms,
        reason.as_deref(),
    )
}

fn append_restore_fields(mut fields: Fields, payload: &WatchEventPayload) -> Fields {
    let WatchEventPayload::Restore {
        msg_uid,
        id,
        is_root,
        author,
        body,
        mentions,
        reply_to,
        op_uid,
        by,
        at_ms,
        reason,
    } = payload
    else {
        return fields;
    };
    fields = fields
        .with("id", id.as_str())
        .with("uid", msg_uid.to_string())
        .with("is_root", *is_root)
        .with("author", author.as_str())
        .with("body", body.as_str())
        .with("mentions", mentions.clone());
    fields = with_opt_reply_to(fields, reply_to.as_ref());
    append_op_meta(
        fields,
        "event_uid",
        *op_uid,
        by.as_deref(),
        *at_ms,
        reason.as_deref(),
    )
}

fn append_op_meta(
    mut fields: Fields,
    uid_key: &'static str,
    op_uid: Option<EventId>,
    by: Option<&str>,
    at_ms: Option<u64>,
    reason: Option<&str>,
) -> Fields {
    if let Some(uid) = op_uid {
        fields = fields.with(uid_key, uid.to_string());
    }
    fields = with_opt_str(fields, "by", by);
    if let Some(at_ms) = at_ms {
        fields = fields
            .with("at_ms", u64_value(at_ms))
            .with("at", event_time(at_ms));
    }
    with_opt_str(fields, "reason", reason)
}

fn with_opt_str(fields: Fields, key: &'static str, value: Option<&str>) -> Fields {
    match value {
        Some(v) => fields.with(key, v),
        None => fields,
    }
}

fn with_opt_reply_to(fields: Fields, reply_to: Option<&(String, EventId)>) -> Fields {
    match reply_to {
        Some((rt_id, rt_uid)) => fields
            .with("reply_to", rt_id.as_str())
            .with("reply_to_uid", rt_uid.to_string()),
        None => fields,
    }
}

pub(super) fn encode_ndjson_line(event: &WatchEvent) -> Result<String, Failure> {
    let val = event_to_value(event);
    Ok(json::write(&val, Format::COMPACT)?)
}

pub(super) struct BatchReplyContext<'a> {
    pub(super) events: &'a [WatchEvent],
    pub(super) filter: &'a WaitFilter,
    pub(super) scope: BoardScope,
    pub(super) board_names: &'a [String],
    pub(super) single_handle: Option<&'a str>,
    pub(super) freshness: Freshness,
    pub(super) skipped: &'a [SkippedBoard],
}

pub(super) fn render_batch_reply(ctx: &BatchReplyContext<'_>) -> Reply {
    let values: Vec<Value> = ctx.events.iter().map(event_to_value).collect();
    let mut lines = Vec::new();
    for event in ctx.events {
        push_event_lines(event, ctx.scope, &mut lines);
    }

    let mut fields = Fields::new()
        .with("events", values)
        .with("count", ctx.events.len() as i64)
        .with("mode", ctx.filter.mode_name())
        .with("stale", ctx.freshness.is_stale());
    if ctx.scope == BoardScope::Multi {
        fields = fields.with("boards", ctx.board_names.to_vec());
    } else if let Some(board) = ctx.board_names.first() {
        fields = fields.with("board", board.as_str());
        if let Some(handle) = ctx.single_handle {
            fields = fields.with("handle", handle);
        }
    }
    if !ctx.skipped.is_empty() {
        fields = fields.with("skipped", skipped_to_values(ctx.skipped));
    }
    Reply::new(fields.into_value(), lines)
}

fn push_event_lines(event: &WatchEvent, scope: BoardScope, lines: &mut Vec<Line>) {
    let mut header = Line::toned(
        Tone::Warning,
        format!("[{}]", event_type_name(&event.payload)),
    )
    .with(Tone::Plain, " ")
    .with(Tone::Id, &event.thread_id);
    if scope == BoardScope::Multi {
        header = header.with(Tone::Dim, format!(" [{}]", event.board_alias));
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
            push_body_lines(body, lines);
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
            push_body_lines(body, lines);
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
        header.with(Tone::Dim, format!("  ({id})"))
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

fn push_body_lines(body: &str, lines: &mut Vec<Line>) {
    for line in visible_multiline(body).split('\n') {
        lines.push(Line::toned(Tone::Plain, "  ").with(Tone::Verbatim, line));
    }
}

fn push_opt_reason(reason: Option<&str>, lines: &mut Vec<Line>) {
    if let Some(reason) = reason {
        lines.push(Line::toned(
            Tone::Dim,
            format!("  reason: {}", visible(reason)),
        ));
    }
}

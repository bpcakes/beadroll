mod choices;
mod list;
use beadroll_core::board::choice::ChoiceReport;

use std::ffi::{OsStr, OsString};

use beadroll_core::board::{
    BoardMessage, BoardProjection, BoardThread, IdLookupError, TargetError, TargetMatch,
    is_valid_board_channel,
};
use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Value};
use beadroll_core::time::event_time;
use beadroll_store::{BoardIdentity, BoardIdentityMode};

use super::details::MessageView;
use super::links::LinkResolver;
use super::preview::kind_tone;
use super::requests::{RequestViewer, read_for_viewer};
use super::{
    BoardCommandOutput, BoardContext, PullFallbackNotice, PullMode, ReadArgs, ReadSnapshot,
    ReadTarget, SelectedBoard, derive_identity, display_message_id, display_thread_id, fields,
    pull_for_read, select_board,
};
use crate::commands::{Failure, Line, Reply, Tone, counted};
use list::{ThreadListQuery, render_thread_list};

pub(super) fn read_for_caller(
    ctx: &BoardContext,
    board: &SelectedBoard,
    pull: PullMode,
    as_handle: Option<&OsStr>,
    notice: PullFallbackNotice,
) -> Result<(ReadSnapshot, BoardIdentity), Failure> {
    let snap = pull_for_read(board, pull, notice)?;
    let identity = derive_identity(
        ctx,
        board,
        snap.binding.replica,
        as_handle,
        BoardIdentityMode::Read,
    )?;
    Ok((snap, identity))
}

pub(crate) fn read(
    ctx: &BoardContext,
    args: ReadArgs,
    raw_fields: &[OsString],
    output: crate::commands::OutputMode,
) -> Result<BoardCommandOutput, Failure> {
    let columns = fields::read_fields(&args.target, raw_fields)?;
    let selected = select_board(ctx, args.board.as_deref())?;
    let show_viewer = args.as_handle.is_some()
        || (output == crate::commands::OutputMode::Json
            && columns.as_ref().is_some_and(|names| {
                names
                    .iter()
                    .any(|name| matches!(name.as_str(), "awaiting_you" | "requests"))
            }));
    let (snap, viewer) = if show_viewer {
        let (snap, viewer) = read_for_viewer(
            ctx,
            &selected,
            args.pull,
            args.as_handle.as_deref(),
            output,
            columns.as_deref(),
        )?;
        (snap, Some(viewer))
    } else {
        (
            pull_for_read(&selected, args.pull, PullFallbackNotice::Detailed)?,
            None,
        )
    };
    let prefix = snap.binding.prefix.as_str();
    let explain = |error| {
        let error = lookup_failure(error, &selected.alias, args.pull, snap.freshness, None);
        if error.code == Code::ThreadNotFound && snap.freshness.is_stale() {
            let warnings: Vec<_> = snap.warnings.iter().map(|w| w.message.as_str()).collect();
            let details = Fields::new()
                .with("stale", true)
                .with_non_empty("warnings", warnings);
            return error.with_details(details.into_value());
        }
        error
    };

    let target = match args.target {
        ReadTarget::Thread(raw) => Some(TargetMatch::Thread(
            resolve_thread_id_or_fail(&snap.projection, prefix, &raw).map_err(explain)?,
        )),
        ReadTarget::Channel(ch) => {
            if !is_valid_board_channel(&ch) {
                return Err(Failure::new(
                    Code::InvalidChannel,
                    format!("invalid channel name {ch:?}"),
                ));
            }
            Some(TargetMatch::Channel(ch))
        }
        ReadTarget::Auto(raw) => {
            let target = resolve_auto_target(&snap.projection, prefix, &raw).map_err(explain)?;
            if let Some(names) = &columns {
                fields::check_resolved_fields(&target, names)?;
            }
            Some(target)
        }
        ReadTarget::All => None,
    };
    let resolver = args.resolve_links.then(|| LinkResolver::new(ctx));
    let list = |channel: Option<&str>| {
        render_thread_list(
            &selected.alias,
            &snap,
            ThreadListQuery {
                resolver: resolver.as_ref(),
                channel,
                viewer: viewer.as_ref(),
                kinds: &args.kinds,
                scope: args.scope,
                limit: args.limit,
            },
        )
    };
    let reply = match target {
        Some(TargetMatch::Thread(uid)) => render_single_thread(
            &selected.alias,
            &snap,
            uid,
            args.limit,
            viewer.as_ref(),
            resolver.as_ref(),
        )?
        .projected(columns, fields::THREAD.target),
        Some(TargetMatch::Channel(channel)) => {
            list(Some(&channel)).projected(columns, fields::READ.target)
        }
        None => list(None).projected(columns, fields::READ.target),
    };
    Ok(BoardCommandOutput::with_warnings(reply, snap.warnings))
}

pub(super) fn lookup_failure(
    mut error: Failure,
    alias: &str,
    pull: PullMode,
    freshness: super::Freshness,
    thread_id: Option<&str>,
) -> Failure {
    if !matches!(error.code, Code::ThreadNotFound | Code::MessageNotFound) {
        return error;
    }
    if freshness.is_stale() {
        error
            .message
            .push_str(" (local cache is stale; remote refresh failed)");
        return error.with_hint(format!(
            "Run `bead board sync --board {alias}` when the remote is reachable."
        ));
    }
    let local = if pull == PullMode::Local {
        " --local"
    } else {
        ""
    };
    match thread_id {
        Some(thread) => error.with_hint(format!(
            "Verify the message ID with `bead board read --board {alias}{local} --thread {thread}`."
        )),
        None => error.with_hint(format!(
            "List channels with `bead board channels --board {alias}{local}` or threads with `bead board read --board {alias}{local}`."
        )),
    }
}

pub(super) fn resolve_auto_target(
    projection: &BoardProjection,
    prefix: &str,
    raw: &str,
) -> Result<TargetMatch, Failure> {
    match projection.resolve_target(prefix, raw) {
        Ok(found) => Ok(found),
        Err(TargetError::InvalidChannel) => Err(Failure::new(
            Code::InvalidChannel,
            format!("invalid board target or channel name {raw:?}"),
        )),
        Err(TargetError::ThreadNotFound) => Err(thread_not_found(raw)),
        Err(TargetError::AmbiguousId(uids)) => {
            Err(ambiguous_thread_failure(projection, prefix, raw, &uids))
        }
        Err(TargetError::AmbiguousTarget { threads, channel }) => {
            let count = crate::commands::counted(threads.len(), "thread ID", "thread IDs");
            let thread_ids: Vec<String> = threads
                .iter()
                .map(|&uid| display_thread_id(projection, prefix, uid))
                .collect();
            let details = Fields::new()
                .with("target", raw)
                .with("channel", channel.as_str())
                .with("threads", thread_ids)
                .into_value();
            Err(Failure::new(
                Code::AmbiguousTarget,
                format!(
                    "target {raw:?} matches both channel {channel:?} and {count}. Pass `--channel {channel}` or `--thread ID`"
                ),
            )
            .with_details(details))
        }
    }
}

pub(super) fn resolve_thread_id_or_fail(
    projection: &BoardProjection,
    prefix: &str,
    raw: &str,
) -> Result<EventId, Failure> {
    projection
        .resolve_thread_id(prefix, raw)
        .map_err(|error| match error {
            IdLookupError::NotFound => thread_not_found(raw),
            IdLookupError::Ambiguous(uids) => {
                ambiguous_thread_failure(projection, prefix, raw, &uids)
            }
        })
}

pub(super) fn resolve_message_id_or_fail(
    projection: &BoardProjection,
    prefix: &str,
    raw: &str,
) -> Result<EventId, Failure> {
    projection
        .resolve_message_id(prefix, raw)
        .map_err(|error| match error {
            IdLookupError::NotFound => {
                Failure::new(Code::MessageNotFound, format!("message not found: {raw}"))
            }
            IdLookupError::Ambiguous(uids) => ambiguous_id_failure("message", raw, &uids, |uid| {
                display_message_id(projection, prefix, uid)
            }),
        })
}

fn thread_not_found(raw: &str) -> Failure {
    Failure::new(Code::ThreadNotFound, format!("thread not found: {raw}"))
}

fn ambiguous_thread_failure(
    projection: &BoardProjection,
    prefix: &str,
    raw: &str,
    uids: &[EventId],
) -> Failure {
    ambiguous_id_failure("thread", raw, uids, |uid| {
        display_thread_id(projection, prefix, uid)
    })
}

fn ambiguous_id_failure(
    kind: &str,
    raw: &str,
    uids: &[EventId],
    display_id: impl Fn(EventId) -> String,
) -> Failure {
    let candidates: Vec<Value> = uids
        .iter()
        .map(|&uid| {
            Fields::new()
                .with("id", display_id(uid))
                .with("uid", uid.to_string())
                .into_value()
        })
        .collect();
    Failure::new(
        Code::AmbiguousId,
        format!("ambiguous {kind} id {raw:?}; pass a longer prefix or full UUID"),
    )
    .with_details(
        Fields::new()
            .with("input", raw)
            .with("candidates", candidates)
            .into_value(),
    )
}

fn mark_viewer(
    line: &mut Line,
    handles: &[String],
    viewer: Option<&RequestViewer>,
) -> Option<bool> {
    let viewer = viewer?.handle();
    let requested = handles.iter().any(|handle| handle == viewer);
    if requested {
        line.push(Tone::Warning, "  [awaiting you]");
    }
    Some(requested)
}

pub(super) fn thread_latest_at_ms(projection: &BoardProjection, thread: &BoardThread) -> u64 {
    let mut latest = thread.uid.millis();
    for &msg_uid in &thread.message_order {
        if let Some(msg) = projection.message(msg_uid) {
            latest = latest.max(msg.at_ms);
        }
    }
    latest
}

fn limit_notice(remaining: usize, one: &str, many: &str) -> Line {
    let remaining = counted(remaining, one, many);
    Line::from(format!("{remaining} not shown (--limit 0 shows all)"))
}

pub(super) fn thread_header(
    snap: &ReadSnapshot,
    thread: &BoardThread,
    viewer: Option<&RequestViewer>,
    lines: &mut Vec<Line>,
) -> Fields {
    let projection = &snap.projection;
    let prefix = &snap.binding.prefix;
    let uid = thread.uid;
    let short_id = display_thread_id(projection, prefix, uid);
    let root_retracted = projection.root_retracted(uid);
    let awaiting = if root_retracted {
        Vec::new()
    } else {
        thread.awaiting.actionable_handles()
    };
    let mut header = Line::toned(Tone::Id, &short_id)
        .with(
            kind_tone(thread.kind()),
            format!("  [{} · {}]", thread.kind(), thread.status().as_str()),
        )
        .with(Tone::Strong, format!("  {}", thread.channel));
    if !awaiting.is_empty() {
        header = header.with(Tone::Who, format!("  awaiting: {}", awaiting.join(", ")));
    }
    let awaiting_you = mark_viewer(&mut header, &awaiting, viewer);
    if root_retracted {
        header = header.with(Tone::Warning, "  [root retracted]");
    }
    lines.push(header);
    if let Some(reason) = status_reason(thread) {
        lines.push(Line::from(format!("  Reason: {reason}")));
    }

    let requests = viewer.map(|viewer| viewer.read_requests(snap, thread, Some(lines)));
    Fields::new()
        .with("id", short_id)
        .with("uid", uid.to_string())
        .with("channel", thread.channel.as_str())
        .with("status", thread.status().as_str())
        .with("kind", thread.kind())
        .with("root_retracted", root_retracted)
        .with("awaiting", awaiting)
        .with_some("awaiting_you", awaiting_you)
        .with_some("requests", requests)
}

fn status_reason(thread: &BoardThread) -> Option<&str> {
    thread
        .status_winner()
        .and_then(|(_, head)| head.reason.as_deref())
}

pub(super) fn render_single_thread(
    alias: &str,
    snap: &ReadSnapshot,
    uid: EventId,
    limit: Option<usize>,
    viewer: Option<&RequestViewer>,
    resolver: Option<&LinkResolver<'_>>,
) -> Result<Reply, Failure> {
    let prefix = snap.binding.prefix.as_str();
    let projection = &snap.projection;
    let Some(thread) = projection.thread(uid) else {
        return Err(Failure::new(
            Code::ThreadNotFound,
            format!("thread not found: {uid}"),
        ));
    };
    let total_messages = thread.message_order.len();
    let shown_uids: &[EventId] = match limit {
        Some(n) if n > 0 && n < total_messages => &thread.message_order[..n],
        _ => &thread.message_order,
    };
    let has_more = shown_uids.len() < total_messages;
    let mut message_values = Vec::with_capacity(shown_uids.len());
    let mut lines = Vec::new();
    let thread_fields = thread_header(snap, thread, viewer, &mut lines);
    let choices = projection.choices(thread);
    for &msg_uid in shown_uids {
        let Some(msg) = projection.message(msg_uid) else {
            continue;
        };
        message_values.push(render_message(
            projection,
            prefix,
            msg,
            resolver,
            choices.get(&msg_uid),
            &mut lines,
        ));
    }
    if has_more {
        lines.push(limit_notice(
            total_messages - shown_uids.len(),
            "more message",
            "more messages",
        ));
    }

    let thread_fields = thread_fields
        .with("messages", message_values)
        .with("total_messages", total_messages as i64)
        .with("has_more", has_more)
        .with_some("status_reason", status_reason(thread));
    let result = Fields::new()
        .with("board", alias)
        .with("mode", "thread")
        .with("thread", thread_fields.into_value())
        .with("stale", snap.freshness.is_stale())
        .into_value();
    Ok(Reply::new(result, lines))
}

pub(super) fn render_message(
    projection: &BoardProjection,
    prefix: &str,
    msg: &BoardMessage,
    resolver: Option<&LinkResolver<'_>>,
    choice: Option<&ChoiceReport>,
    lines: &mut Vec<Line>,
) -> Value {
    let id = display_message_id(projection, prefix, msg.uid);
    let at = event_time(msg.at_ms);
    let retraction = msg.retract_winner().filter(|(_, head)| head.is_retracted());
    let mut head_line = Line::toned(Tone::Plain, "  ")
        .with(Tone::Id, &id)
        .with(Tone::Plain, "  ")
        .with(Tone::Who, &msg.actor.name)
        .with(Tone::Dim, format!("  {at}"));
    let mut fields = Fields::new()
        .with("id", id)
        .with("uid", msg.uid.to_string())
        .with("is_root", msg.is_root())
        .with("author", msg.actor.name.as_str())
        .with("at_ms", msg.at_ms as i64)
        .with("at", at)
        .with("retracted", retraction.is_some())
        .with_some("agent", msg.actor.agent.as_deref())
        .with_some("project", msg.actor.project.as_deref());
    if let Some(reply_to) = msg.reply_to {
        let reply_id = display_message_id(projection, prefix, reply_to);
        head_line = head_line.with(Tone::Dim, format!("  (reply to {reply_id})"));
        fields = fields
            .with("reply_to", reply_id)
            .with("reply_to_uid", reply_to.to_string());
    }
    lines.push(head_line);

    if let Some((_, head)) = retraction {
        let retracted_at = event_time(head.at_ms);
        let reason = head
            .reason
            .as_deref()
            .map_or(String::new(), |r| format!(": {r}"));
        lines.push(Line::from(format!(
            "    [retracted by {} at {retracted_at}{reason}]",
            head.by
        )));
        fields = fields
            .with("body", Value::Null)
            .with("retracted_by", head.by.as_str())
            .with("retracted_at_ms", head.at_ms as i64)
            .with("retracted_at", retracted_at)
            .with_some("retract_reason", head.reason.as_deref());
    } else {
        let view = MessageView::full(&msg.body).checking(resolver);
        if let Some(report) = choice {
            choices::present(report, &msg.body, &mut fields, lines);
        } else {
            view.push_lines("    ", lines);
        }
        fields = fields
            .with("body", msg.body.as_str())
            .with("mentions", msg.mentions.clone());
        fields = view.with_fields(fields);
    }
    fields.into_value()
}

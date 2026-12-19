mod list;

use std::ffi::OsStr;

use beadroll_core::board::{
    BoardMessage, BoardProjection, BoardThread, IdLookupError, TargetError, TargetMatch,
    is_valid_board_channel,
};
use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Value};
use beadroll_core::time::event_time;
use beadroll_store::{BoardIdentity, BoardIdentityMode};

use super::{
    BoardCommandOutput, BoardContext, PullFallbackNotice, PullMode, ReadArgs, ReadSnapshot,
    ReadTarget, SelectedBoard, derive_identity, pull_for_read, select_board,
};
use crate::cli::visible_multiline;
use crate::commands::{Failure, Line, Reply, Tone};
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

pub(crate) fn read(ctx: &BoardContext, args: ReadArgs) -> Result<BoardCommandOutput, Failure> {
    let selected = select_board(ctx, args.board.as_deref())?;
    let snap = pull_for_read(&selected, args.pull, PullFallbackNotice::Detailed)?;
    if args.as_handle.is_some() {
        let _ = derive_identity(
            ctx,
            &selected,
            snap.binding.replica,
            args.as_handle.as_deref(),
            BoardIdentityMode::Read,
        )?;
    }
    let prefix = snap.binding.prefix.as_str();

    let reply = match args.target {
        ReadTarget::Thread(raw) => {
            let uid = annotate_stale_not_found(
                resolve_thread_id_or_fail(&snap.projection, prefix, &raw),
                &snap,
            )?;
            render_single_thread(&selected.alias, &snap, uid, args.limit)?
        }
        ReadTarget::Channel(ch) => {
            if !is_valid_board_channel(&ch) {
                return Err(Failure::new(
                    Code::InvalidChannel,
                    format!("invalid channel name {ch:?}"),
                ));
            }
            render_thread_list(
                &selected.alias,
                &snap,
                ThreadListQuery {
                    channel: Some(&ch),
                    kinds: &args.kinds,
                    scope: args.scope,
                    limit: args.limit,
                },
            )
        }
        ReadTarget::Auto(raw) => match annotate_stale_not_found(
            resolve_auto_target(&snap.projection, prefix, &raw),
            &snap,
        )? {
            TargetMatch::Thread(uid) => {
                render_single_thread(&selected.alias, &snap, uid, args.limit)?
            }
            TargetMatch::Channel(ch) => render_thread_list(
                &selected.alias,
                &snap,
                ThreadListQuery {
                    channel: Some(&ch),
                    kinds: &args.kinds,
                    scope: args.scope,
                    limit: args.limit,
                },
            ),
        },
        ReadTarget::All => render_thread_list(
            &selected.alias,
            &snap,
            ThreadListQuery {
                channel: None,
                kinds: &args.kinds,
                scope: args.scope,
                limit: args.limit,
            },
        ),
    };
    Ok(BoardCommandOutput::with_warnings(reply, snap.warnings))
}

fn annotate_stale_not_found<T>(
    result: Result<T, Failure>,
    snap: &ReadSnapshot,
) -> Result<T, Failure> {
    if !snap.freshness.is_stale() {
        return result;
    }
    result.map_err(|mut err| {
        if err.code == Code::ThreadNotFound {
            err.message
                .push_str(" (local cache is stale; remote refresh failed)");
            let warnings: Vec<String> = snap.warnings.iter().map(|w| w.message.clone()).collect();
            let mut details = Fields::new().with("stale", true);
            if !warnings.is_empty() {
                details = details.with("warnings", warnings);
            }
            err = err.with_details(details.into_value()).with_hint(
                "local cache could not be refreshed; run `bead board sync` when the remote is reachable",
            );
        }
        err
    })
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
            let thread_ids: Vec<String> = threads
                .iter()
                .map(|&uid| {
                    projection
                        .thread_short_id(prefix, uid)
                        .unwrap_or_else(|| uid.to_string())
                })
                .collect();
            let details = Fields::new()
                .with("target", raw)
                .with("channel", channel.as_str())
                .with("threads", thread_ids)
                .into_value();
            Err(Failure::new(
                Code::AmbiguousTarget,
                format!(
                    "target {raw:?} matches both channel {channel:?} and thread ID(s); pass `--channel {channel}` or `--thread ID`"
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
                projection.message_short_id(prefix, uid)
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
        projection.thread_short_id(prefix, uid)
    })
}

fn ambiguous_id_failure(
    kind: &str,
    raw: &str,
    uids: &[EventId],
    short_id: impl Fn(EventId) -> Option<String>,
) -> Failure {
    let candidates: Vec<Value> = uids
        .iter()
        .map(|&uid| {
            let id = short_id(uid).unwrap_or_else(|| uid.to_string());
            Fields::new()
                .with("id", id)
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

pub(super) fn thread_latest_at_ms(projection: &BoardProjection, thread: &BoardThread) -> u64 {
    let mut latest = thread.uid.millis();
    for &msg_uid in &thread.message_order {
        if let Some(msg) = projection.message(msg_uid) {
            latest = latest.max(msg.at_ms);
        }
    }
    latest
}

fn render_single_thread(
    alias: &str,
    snap: &ReadSnapshot,
    uid: EventId,
    limit: Option<usize>,
) -> Result<Reply, Failure> {
    let prefix = snap.binding.prefix.as_str();
    let projection = &snap.projection;
    let Some(thread) = projection.thread(uid) else {
        return Err(Failure::new(
            Code::ThreadNotFound,
            format!("thread not found: {uid}"),
        ));
    };
    let short_id = projection
        .thread_short_id(prefix, uid)
        .unwrap_or_else(|| uid.to_string());
    let root_retracted = projection.root_retracted(uid);
    let awaiting = if root_retracted {
        Vec::new()
    } else {
        thread.awaiting.actionable_handles()
    };
    let total_messages = thread.message_order.len();
    let shown_uids: &[EventId] = match limit {
        Some(n) if n > 0 && n < total_messages => &thread.message_order[..n],
        _ => &thread.message_order,
    };
    let has_more = shown_uids.len() < total_messages;

    let mut message_values = Vec::with_capacity(shown_uids.len());
    let mut lines = Vec::new();
    let mut header = Line::toned(Tone::Id, &short_id)
        .with(
            Tone::Plain,
            format!("  [{} · {}]", thread.kind(), thread.status().as_str()),
        )
        .with(Tone::Strong, format!("  {}", thread.channel));
    if !awaiting.is_empty() {
        header = header.with(Tone::Who, format!("  awaiting: {}", awaiting.join(", ")));
    }
    if root_retracted {
        header = header.with(Tone::Warning, "  [root retracted]");
    }
    lines.push(header);

    for &msg_uid in shown_uids {
        let Some(msg) = projection.message(msg_uid) else {
            continue;
        };
        message_values.push(message_to_json(projection, prefix, msg));
        push_message_lines(&mut lines, projection, prefix, msg);
    }
    if has_more {
        lines.push(Line::toned(
            Tone::Dim,
            format!(
                "{} more message(s) not shown (--limit 0 shows all)",
                total_messages - shown_uids.len()
            ),
        ));
    }

    let mut thread_fields = Fields::new()
        .with("id", short_id)
        .with("uid", uid.to_string())
        .with("channel", thread.channel.as_str())
        .with("status", thread.status().as_str())
        .with("kind", thread.kind())
        .with("root_retracted", root_retracted)
        .with("awaiting", awaiting)
        .with("messages", message_values)
        .with("total_messages", total_messages as i64)
        .with("has_more", has_more);
    if let Some((_, head)) = thread.status_winner()
        && let Some(reason) = &head.reason
    {
        thread_fields = thread_fields.with("status_reason", reason.as_str());
    }
    let result = Fields::new()
        .with("board", alias)
        .with("mode", "thread")
        .with("thread", thread_fields.into_value())
        .with("stale", snap.freshness.is_stale())
        .into_value();
    Ok(Reply::new(result, lines))
}

fn message_to_json(projection: &BoardProjection, prefix: &str, msg: &BoardMessage) -> Value {
    let id = projection
        .message_short_id(prefix, msg.uid)
        .unwrap_or_else(|| msg.uid.to_string());
    let mut fields = Fields::new()
        .with("id", id)
        .with("uid", msg.uid.to_string())
        .with("is_root", msg.is_root())
        .with("author", msg.actor.name.as_str())
        .with("at_ms", msg.at_ms as i64)
        .with("at", event_time(msg.at_ms))
        .with("retracted", msg.is_retracted());
    if let Some(agent) = &msg.actor.agent {
        fields = fields.with("agent", agent.as_str());
    }
    if let Some(project) = &msg.actor.project {
        fields = fields.with("project", project.as_str());
    }
    if let Some(reply_to) = msg.reply_to {
        let reply_id = projection
            .message_short_id(prefix, reply_to)
            .unwrap_or_else(|| reply_to.to_string());
        fields = fields
            .with("reply_to", reply_id)
            .with("reply_to_uid", reply_to.to_string());
    }
    if let Some((_, head)) = msg.retract_winner()
        && head.is_retracted()
    {
        fields = fields
            .with("body", Value::Null)
            .with("retracted_by", head.by.as_str())
            .with("retracted_at_ms", head.at_ms as i64)
            .with("retracted_at", event_time(head.at_ms));
        if let Some(reason) = &head.reason {
            fields = fields.with("retract_reason", reason.as_str());
        }
    } else {
        fields = fields
            .with("body", msg.body.as_str())
            .with("mentions", msg.mentions.clone());
    }
    fields.into_value()
}

fn push_message_lines(
    lines: &mut Vec<Line>,
    projection: &BoardProjection,
    prefix: &str,
    msg: &BoardMessage,
) {
    let id = projection
        .message_short_id(prefix, msg.uid)
        .unwrap_or_else(|| msg.uid.to_string());
    let mut head_line = Line::toned(Tone::Plain, "  ")
        .with(Tone::Id, id)
        .with(Tone::Plain, "  ")
        .with(Tone::Who, &msg.actor.name)
        .with(Tone::Dim, format!("  {}", event_time(msg.at_ms)));
    if let Some(reply_to) = msg.reply_to {
        let reply_id = projection
            .message_short_id(prefix, reply_to)
            .unwrap_or_else(|| reply_to.to_string());
        head_line = head_line.with(Tone::Dim, format!("  (reply to {reply_id})"));
    }
    lines.push(head_line);

    if let Some((_, head)) = msg.retract_winner()
        && head.is_retracted()
    {
        let reason = head
            .reason
            .as_deref()
            .map_or(String::new(), |r| format!(": {r}"));
        lines.push(Line::toned(
            Tone::Dim,
            format!(
                "    [retracted by {} at {}{reason}]",
                head.by,
                event_time(head.at_ms)
            ),
        ));
    } else {
        let sanitized = visible_multiline(&msg.body);
        for body_line in sanitized.split('\n') {
            lines.push(Line::toned(Tone::Plain, "    ").with(Tone::Verbatim, body_line));
        }
    }
}

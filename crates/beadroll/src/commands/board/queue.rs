use std::collections::BTreeSet;

use beadroll_core::board::AwaitAnswerKind;
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Value};
use beadroll_core::time::event_time;
use beadroll_store::BoardIdentityMode;

use super::{
    BoardCommandOutput, BoardContext, BoardScope, Freshness, PendingArgs, PullFallbackNotice,
    ReadSnapshot, derive_identity, pull_for_read, record_skipped_board, select_boards,
    skipped_to_values, u64_value,
};
use crate::cli::visible_multiline;
use crate::commands::{Failure, Line, Reply, Tone};

struct PendingRow {
    board: String,
    short_id: String,
    uid: EventId,
    channel: String,
    kind: String,
    kind_rank: u8,
    status: &'static str,
    earliest_at_ms: u64,
    requesters: Vec<String>,
    handoffs: &'static [&'static str],
    author: Option<String>,
    body: Option<String>,
    replies: usize,
}

fn handoffs_for(answer_kind: Option<AwaitAnswerKind>) -> &'static [&'static str] {
    match answer_kind {
        Some(kind) => kind.as_wire_slice(),
        None => &[],
    }
}

fn first_line_preview(body: &str) -> String {
    let first = body.lines().next().unwrap_or("");
    let sanitized = visible_multiline(first);
    let mut chars = sanitized.chars();
    let head: String = chars.by_ref().take(120).collect();
    if chars.next().is_some() {
        format!("{head}...")
    } else {
        head
    }
}

fn collect_board_pending(
    alias: &str,
    snap: &ReadSnapshot,
    handle: &str,
    kinds: &[String],
    rows: &mut Vec<PendingRow>,
) {
    let prefix = snap.binding.prefix.as_str();
    for item in snap.projection.pending_for(handle) {
        if !kinds.is_empty() && !kinds.contains(&item.kind.to_ascii_lowercase()) {
            continue;
        }
        let Some(thread) = snap.projection.thread(item.thread_uid) else {
            continue;
        };
        let short_id = snap
            .projection
            .thread_short_id(prefix, item.thread_uid)
            .unwrap_or_else(|| item.thread_uid.to_string());
        let requesters: Vec<String> = item
            .actionable
            .tags
            .iter()
            .map(|tag| tag.by.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let root = snap.projection.message(item.thread_uid);
        rows.push(PendingRow {
            board: alias.to_owned(),
            short_id,
            uid: item.thread_uid,
            channel: thread.channel.clone(),
            kind: item.kind,
            kind_rank: item.kind_rank,
            status: thread.status().as_str(),
            earliest_at_ms: item.earliest_at_ms,
            requesters,
            handoffs: handoffs_for(item.actionable.answer_kind),
            author: root.map(|m| m.actor.name.clone()),
            body: root.and_then(|m| m.visible_body()).map(str::to_owned),
            replies: thread.message_order.len().saturating_sub(1),
        });
    }
}

pub(crate) fn pending(
    ctx: &BoardContext,
    args: PendingArgs,
) -> Result<BoardCommandOutput, Failure> {
    let selected = select_boards(ctx, &args.select)?;
    let scope = selected.scope;
    let mut skipped = selected.skipped;
    let mut warnings = selected.warnings;
    let mut rows: Vec<PendingRow> = Vec::new();
    let mut board_names: Vec<String> = Vec::new();
    let mut freshness = Freshness::Fresh;
    let mut single_handle: Option<String> = None;
    let mut first_err: Option<Failure> = None;

    for board in &selected.boards {
        let snap = match pull_for_read(board, args.pull, PullFallbackNotice::Detailed) {
            Ok(snap) => snap,
            Err(err) => {
                record_skipped_board(
                    &board.alias,
                    err,
                    scope,
                    &mut skipped,
                    &mut warnings,
                    &mut first_err,
                )?;
                continue;
            }
        };
        let identity = match derive_identity(
            ctx,
            board,
            snap.binding.replica,
            args.as_handle.as_deref(),
            BoardIdentityMode::Read,
        ) {
            Ok(id) => id,
            Err(err) => {
                record_skipped_board(
                    &board.alias,
                    err,
                    scope,
                    &mut skipped,
                    &mut warnings,
                    &mut first_err,
                )?;
                continue;
            }
        };
        if snap.freshness.is_stale() {
            freshness = Freshness::Stale;
        }
        warnings.extend(snap.warnings.iter().cloned());
        board_names.push(board.alias.clone());
        if scope == BoardScope::Single {
            single_handle = Some(identity.actor.name.clone());
        }
        collect_board_pending(
            &board.alias,
            &snap,
            &identity.actor.name,
            &args.kinds,
            &mut rows,
        );
    }

    if board_names.is_empty()
        && let Some(err) = first_err
    {
        return Err(err);
    }

    rows.sort_unstable_by(|a, b| {
        a.kind_rank
            .cmp(&b.kind_rank)
            .then_with(|| a.earliest_at_ms.cmp(&b.earliest_at_ms))
            .then_with(|| a.uid.cmp(&b.uid))
            .then_with(|| a.board.cmp(&b.board))
    });

    let reply = render_pending_reply(
        &rows,
        scope,
        &board_names,
        single_handle.as_deref(),
        freshness,
        &skipped,
    );
    Ok(BoardCommandOutput::with_warnings(reply, warnings))
}

fn render_pending_reply(
    rows: &[PendingRow],
    scope: BoardScope,
    board_names: &[String],
    single_handle: Option<&str>,
    freshness: Freshness,
    skipped: &[super::SkippedBoard],
) -> Reply {
    let item_values: Vec<Value> = rows.iter().map(row_to_value).collect();
    let mut lines = Vec::new();
    for row in rows {
        push_row_lines(row, scope, &mut lines);
    }
    if lines.is_empty() {
        let msg = match single_handle {
            Some(handle) => format!("No pending items awaiting {handle}."),
            None => "No pending items across joined boards.".to_owned(),
        };
        lines.push(Line::toned(Tone::Dim, msg));
    }

    let mut fields = Fields::new()
        .with("items", item_values)
        .with("count", rows.len() as i64)
        .with("stale", freshness.is_stale());
    if scope == BoardScope::Multi {
        fields = fields.with("boards", board_names.to_vec());
    } else if let Some(board) = board_names.first() {
        fields = fields.with("board", board.as_str());
        if let Some(handle) = single_handle {
            fields = fields.with("handle", handle);
        }
    }
    if !skipped.is_empty() {
        fields = fields.with("skipped", skipped_to_values(skipped));
    }
    Reply::new(fields.into_value(), lines)
}

fn row_to_value(row: &PendingRow) -> Value {
    let handoffs: Vec<Value> = row.handoffs.iter().copied().map(Value::from).collect();
    let mut fields = Fields::new()
        .with("board", row.board.as_str())
        .with("id", row.short_id.as_str())
        .with("uid", row.uid.to_string())
        .with("channel", row.channel.as_str())
        .with("kind", row.kind.as_str())
        .with("status", row.status)
        .with("earliest_at_ms", u64_value(row.earliest_at_ms))
        .with("earliest_at", event_time(row.earliest_at_ms))
        .with("requesters", row.requesters.clone())
        .with("handoffs", handoffs)
        .with("replies", row.replies as i64)
        .with("body", row.body.as_deref().map_or(Value::Null, Value::from));
    if let Some(author) = &row.author {
        fields = fields.with("author", author.as_str());
    }
    fields.into_value()
}

fn push_row_lines(row: &PendingRow, scope: BoardScope, lines: &mut Vec<Line>) {
    let mut header = Line::toned(Tone::Warning, format!("[{}]", row.kind))
        .with(Tone::Plain, " ")
        .with(Tone::Id, &row.short_id);
    if scope == BoardScope::Multi {
        header = header.with(Tone::Dim, format!(" ({})", row.board));
    }
    header = header
        .with(Tone::Strong, format!("  {}", row.channel))
        .with(Tone::Dim, format!("  {}", event_time(row.earliest_at_ms)));
    if !row.requesters.is_empty() {
        header = header.with(Tone::Who, format!("  from {}", row.requesters.join(", ")));
    }
    if row.replies > 0 {
        header = header.with(Tone::Dim, format!("  ({} repl.)", row.replies));
    }
    lines.push(header);
    if let Some(body) = &row.body {
        let preview = first_line_preview(body);
        lines.push(Line::toned(Tone::Plain, "  ").with(Tone::Verbatim, preview));
    }
}

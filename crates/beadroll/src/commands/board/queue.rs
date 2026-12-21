use std::collections::BTreeSet;

use beadroll_core::board::AwaitAnswerKind;
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Value};
use beadroll_core::time::event_time;
use beadroll_store::BoardSnoozes;

use super::details::MessageView;
use super::preview::kind_tone;
use super::requests::{RequestViewer, read_for_viewer};
use super::{
    BoardCommandOutput, BoardContext, BoardScope, Freshness, PendingArgs, PendingView,
    ReadSnapshot, SelectedBoard, SkippedBoard, display_thread_id, record_skipped_board,
    select_boards, u64_value,
};
use crate::commands::{Failure, Line, OutputMode, Reply, Tone, counted};

struct PendingResults {
    view: PendingView,
    rows: Vec<PendingRow>,
    snoozed: usize,
    unavailable: bool,
}

struct PendingRow {
    until: Option<u64>,
    board: String,
    short_id: String,
    uid: EventId,
    channel: String,
    kind: String,
    kind_rank: u8,
    status: &'static str,
    earliest_at_ms: u64,
    requesters: Vec<String>,
    requests: Vec<Value>,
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

fn collect_board_pending(
    alias: &str,
    snap: &ReadSnapshot,
    viewer: &RequestViewer,
    args: &PendingArgs,
    reminders: Option<&BoardSnoozes>,
    results: &mut PendingResults,
) {
    let prefix = snap.binding.prefix.as_str();
    for item in snap.projection.pending_for(viewer.handle()) {
        if !args.kinds.is_empty() && !args.kinds.contains(&item.kind.to_ascii_lowercase()) {
            continue;
        }
        let Some(thread) = snap.projection.thread(item.thread_uid) else {
            continue;
        };
        if args
            .channel
            .as_ref()
            .is_some_and(|ch| ch != &thread.channel)
        {
            continue;
        }
        let until = reminders.and_then(|state| state.until(&snap.projection, &item));
        if until.is_some() {
            results.snoozed += 1;
            if results.view == PendingView::Active {
                continue;
            }
        } else if results.view == PendingView::Snoozed && reminders.is_some() {
            continue;
        }
        let short_id = display_thread_id(&snap.projection, prefix, item.thread_uid);
        let requesters: Vec<String> = item
            .actionable
            .tags
            .iter()
            .map(|tag| tag.by.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let root = snap.projection.message(item.thread_uid);
        results.rows.push(PendingRow {
            until,
            board: alias.to_owned(),
            short_id,
            uid: item.thread_uid,
            channel: thread.channel.clone(),
            kind: item.kind,
            kind_rank: item.kind_rank,
            status: thread.status().as_str(),
            earliest_at_ms: item.earliest_at_ms,
            requesters,
            requests: viewer.values(&snap.projection, thread, &item.actionable.tags),
            handoffs: handoffs_for(item.actionable.answer_kind),
            author: root.map(|m| m.actor.name.clone()),
            body: root.and_then(|m| m.visible_body()).map(str::to_owned),
            replies: thread.message_order.len().saturating_sub(1),
        });
    }
}

pub(super) struct PendingQueue {
    results: PendingResults,
    warnings: Vec<Failure>,
    scope: BoardScope,
    board_names: Vec<String>,
    single_handle: Option<String>,
    freshness: Freshness,
    skipped: Vec<SkippedBoard>,
}

impl PendingQueue {
    pub(super) fn into_requests(self) -> (impl Iterator<Item = (String, EventId)>, Vec<Failure>) {
        let requests = self
            .results
            .rows
            .into_iter()
            .map(|row| (row.board, row.uid));
        (requests, self.warnings)
    }
}

pub(super) fn load(
    ctx: &BoardContext,
    args: &PendingArgs,
    output: OutputMode,
    columns: Option<&[String]>,
    mut retain: impl FnMut(SelectedBoard, ReadSnapshot, RequestViewer),
) -> Result<PendingQueue, Failure> {
    let selected = select_boards(ctx, &args.select)?;
    let scope = selected.scope;
    let mut skipped = selected.skipped;
    let mut warnings = selected.warnings;
    let mut results = PendingResults {
        view: args.view,
        rows: Vec::new(),
        snoozed: 0,
        unavailable: false,
    };
    let mut board_names: Vec<String> = Vec::new();
    let mut freshness = Freshness::Fresh;
    let mut single_handle: Option<String> = None;
    let mut first_err: Option<Failure> = None;

    for board in selected.boards {
        let loaded = read_for_viewer(
            ctx,
            &board,
            args.pull,
            args.as_handle.as_deref(),
            output,
            columns,
        );
        let (snap, viewer) = match loaded {
            Ok(inputs) => inputs,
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
            single_handle = Some(viewer.handle().to_owned());
        }
        let reminders = super::snooze::reminders(
            &board,
            &viewer.identity.caller,
            ctx.detached.clock.real_ms(),
            &mut warnings,
        );
        results.unavailable |= reminders.is_none();
        let previous = results.rows.len();
        collect_board_pending(
            &board.alias,
            &snap,
            &viewer,
            args,
            reminders.as_ref(),
            &mut results,
        );
        if results.rows.len() > previous {
            retain(board, snap, viewer);
        }
    }

    if board_names.is_empty()
        && let Some(err) = first_err
    {
        return Err(err);
    }

    results.rows.sort_unstable_by(|a, b| {
        a.kind_rank
            .cmp(&b.kind_rank)
            .then_with(|| a.earliest_at_ms.cmp(&b.earliest_at_ms))
            .then_with(|| a.uid.cmp(&b.uid))
            .then_with(|| a.board.cmp(&b.board))
    });

    Ok(PendingQueue {
        results,
        warnings,
        scope,
        board_names,
        single_handle,
        freshness,
        skipped,
    })
}

pub(crate) fn pending(
    ctx: &BoardContext,
    args: PendingArgs,
    output: OutputMode,
    columns: Option<&[String]>,
) -> Result<BoardCommandOutput, Failure> {
    let queue = load(ctx, &args, output, columns, |_, _, _| {})?;
    let warnings = queue.warnings;
    let reply = render_pending_reply(
        queue.results,
        queue.scope,
        queue.board_names,
        queue.single_handle.as_deref(),
        queue.freshness,
        &queue.skipped,
    );
    Ok(BoardCommandOutput::with_warnings(reply, warnings))
}

fn render_pending_reply(
    results: PendingResults,
    scope: BoardScope,
    board_names: Vec<String>,
    single_handle: Option<&str>,
    freshness: Freshness,
    skipped: &[super::SkippedBoard],
) -> Reply {
    let PendingResults {
        view,
        rows,
        snoozed,
        unavailable,
    } = results;
    let mut lines = Vec::new();
    let count = rows.len();
    let item_values: Vec<Value> = rows
        .into_iter()
        .map(|row| render_row(row, scope, &mut lines))
        .collect();
    if lines.is_empty() {
        let msg = match (view, single_handle) {
            (PendingView::Snoozed, _) => "No snoozed requests.".to_owned(),
            (PendingView::Active, _) if snoozed > 0 => "No active requests.".to_owned(),
            (PendingView::Active, Some(handle)) => format!("No pending items awaiting {handle}."),
            (PendingView::Active, None) => "No pending items across joined boards.".to_owned(),
        };
        lines.push(Line::from(msg));
    }

    if view == PendingView::Active && snoozed > 0 {
        lines.push(Line::from(format!(
            "{snoozed} snoozed. Add --snoozed to review."
        )));
    }
    let fields = Fields::new()
        .with("items", item_values)
        .with("count", count as i64)
        .with("snoozed", snoozed as i64)
        .with_some("snoozes_unavailable", unavailable.then_some(true))
        .with("stale", freshness.is_stale());
    scope.reply(fields, lines, board_names, single_handle, skipped)
}

fn render_row(row: PendingRow, scope: BoardScope, lines: &mut Vec<Line>) -> Value {
    lines.push(row_header(&row, scope));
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
        .with_some("snoozed_until_ms", row.until.map(u64_value))
        .with_some("snoozed_until", row.until.map(event_time))
        .with("requesters", row.requesters)
        .with("requests", row.requests)
        .with("handoffs", handoffs)
        .with("replies", row.replies as i64)
        .with("body", row.body.as_deref().map_or(Value::Null, Value::from))
        .with_some("author", row.author.as_deref());
    if let Some(body) = &row.body {
        let view = MessageView::full(body);
        lines.push(view.preview("  "));
        fields = view.with_fields(fields);
    }
    fields.into_value()
}

fn row_header(row: &PendingRow, scope: BoardScope) -> Line {
    let mut header = Line::toned(kind_tone(&row.kind), format!("[{}]", row.kind))
        .with(Tone::Plain, " ")
        .with(Tone::Id, &row.short_id);
    if scope == BoardScope::Multi {
        header = header.with(Tone::Plain, format!(" [{}]", row.board));
    }
    header = header
        .with(Tone::Strong, format!("  {}", row.channel))
        .with(Tone::Dim, format!("  {}", event_time(row.earliest_at_ms)));
    if !row.requesters.is_empty() {
        header = header.with(Tone::Who, format!("  from {}", row.requesters.join(", ")));
    }
    if row.replies > 0 {
        let replies = counted(row.replies, "reply", "replies");
        header = header.with(Tone::Dim, format!("  ({replies})"));
    }
    if let Some(until) = row.until {
        header = header.with(
            Tone::Plain,
            format!("  snoozed until {}", event_time(until)),
        );
    }
    header
}

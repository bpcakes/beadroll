use std::collections::BTreeMap;
use std::time::Duration;

use beadroll_core::board::{
    BoardCaller, BoardCursor, BoardInboxDelta, BoardInboxInput, INBOX_BODY_BUDGET_BYTES, InboxItem,
    InboxItemKind, InboxOptions, InboxPlan, plan_multi_board_inbox,
};
use beadroll_core::json::{Fields, Value};
use beadroll_core::time::event_time;
use beadroll_git::Deadline;
use beadroll_store::{BoardIdentityMode, BoardStore, load_board_cursor_readonly};
use beadroll_sync::commit_board_inbox;

use super::{
    BoardCommandOutput, BoardContext, BoardScope, InboxAdvance, InboxArgs, PullFallbackNotice,
    ReadSnapshot, SelectedBoard, SkippedBoard, derive_identity, now_ms, pull_for_read,
    record_skipped_board, select_boards, skipped_to_values, u64_value,
};
use crate::cli::visible_multiline;
use crate::commands::{Delivered, Failure, Line, Reply, Tone};

const INBOX_COMMIT_LOCK_TIMEOUT: Duration = Duration::from_secs(5);

struct PlannedBoard {
    selected: SelectedBoard,
    snap: ReadSnapshot,
    caller: BoardCaller,
    handle: String,
    project: Option<String>,
    cursor: BoardCursor,
}

struct PendingCommit {
    alias: String,
    store: BoardStore,
    caller: BoardCaller,
    seed_cursor: BoardCursor,
    delta: BoardInboxDelta,
}

struct PlannedBoards {
    boards: Vec<PlannedBoard>,
    skipped: Vec<SkippedBoard>,
    warnings: Vec<Failure>,
    any_stale: bool,
}

pub(crate) fn inbox(ctx: &BoardContext, args: InboxArgs) -> Result<BoardCommandOutput, Failure> {
    let selected = select_boards(ctx, &args.select)?;
    let scope = selected.scope;
    let now = now_ms(&ctx.detached.clock);
    let planned = load_planned_boards(
        ctx,
        selected.boards,
        &args,
        scope,
        now,
        selected.skipped,
        selected.warnings,
    )?;

    let current_project = planned
        .boards
        .first()
        .and_then(|board| board.project.as_deref());
    let inputs: Vec<BoardInboxInput<'_>> = planned
        .boards
        .iter()
        .map(|board| BoardInboxInput {
            board_alias: board.selected.alias.as_str(),
            projection: &board.snap.projection,
            cursor: &board.cursor,
            caller: &board.caller,
        })
        .collect();

    let mut plan = plan_multi_board_inbox(
        &inputs,
        current_project,
        InboxOptions {
            limit: args.limit,
            body_budget_bytes: INBOX_BODY_BUDGET_BYTES,
        },
    );

    let (item_values, lines) = render_inbox_plan(&plan, &planned.boards, scope, args.advance);
    let board_names: Vec<String> = planned
        .boards
        .iter()
        .map(|b| b.selected.alias.clone())
        .collect();
    let single_handle = (scope == BoardScope::Single)
        .then(|| planned.boards.first().map(|b| b.handle.clone()))
        .flatten();

    let mut fields = Fields::new()
        .with("items", item_values)
        .with("delivered", plan.items.len() as i64)
        .with("total_unseen", plan.total_unseen as i64)
        .with("has_more", plan.has_more)
        .with("peek", args.advance == InboxAdvance::Peek)
        .with("stale", planned.any_stale);
    if scope == BoardScope::Multi {
        fields = fields.with("boards", board_names);
    } else if let Some(board) = board_names.first() {
        fields = fields.with("board", board.as_str());
        if let Some(handle) = &single_handle {
            fields = fields.with("handle", handle.as_str());
        }
    }
    if !planned.skipped.is_empty() {
        fields = fields.with("skipped", skipped_to_values(&planned.skipped));
    }

    let mut reply = Reply::new(fields.into_value(), lines);
    if args.advance == InboxAdvance::Commit {
        let commits: Vec<PendingCommit> = planned
            .boards
            .into_iter()
            .filter_map(|board| {
                let delta = plan.deltas.remove(&board.selected.alias)?;
                Some(PendingCommit {
                    alias: board.selected.alias,
                    store: board.selected.store,
                    caller: board.caller,
                    seed_cursor: board.cursor,
                    delta,
                })
            })
            .collect();
        reply = reply.once_delivered(Some(Delivered::new(move || {
            commit_inbox_deltas(commits, now)
        })));
    }

    Ok(BoardCommandOutput::with_warnings(reply, planned.warnings))
}

fn load_planned_boards(
    ctx: &BoardContext,
    selected_boards: Vec<SelectedBoard>,
    args: &InboxArgs,
    scope: BoardScope,
    now: u64,
    mut skipped: Vec<SkippedBoard>,
    mut warnings: Vec<Failure>,
) -> Result<PlannedBoards, Failure> {
    let mut boards = Vec::new();
    let mut any_stale = false;
    let mut first_err: Option<Failure> = None;
    for selected in selected_boards {
        let snap = match pull_for_read(&selected, args.pull, PullFallbackNotice::Detailed) {
            Ok(snap) => snap,
            Err(err) => {
                record_skipped_board(
                    &selected.alias,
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
            &selected,
            snap.binding.replica,
            args.as_handle.as_deref(),
            BoardIdentityMode::Read,
        ) {
            Ok(id) => id,
            Err(err) => {
                record_skipped_board(
                    &selected.alias,
                    err,
                    scope,
                    &mut skipped,
                    &mut warnings,
                    &mut first_err,
                )?;
                continue;
            }
        };
        let cursor = match load_board_cursor_readonly(
            &selected.store,
            &snap.projection,
            &identity.caller,
            now,
        ) {
            Ok(cursor) => cursor,
            Err(err) => {
                record_skipped_board(
                    &selected.alias,
                    err.into(),
                    scope,
                    &mut skipped,
                    &mut warnings,
                    &mut first_err,
                )?;
                continue;
            }
        };
        if snap.freshness.is_stale() {
            any_stale = true;
        }
        warnings.extend(snap.warnings.iter().cloned());
        boards.push(PlannedBoard {
            selected,
            snap,
            caller: identity.caller,
            handle: identity.actor.name,
            project: identity.project,
            cursor,
        });
    }
    if boards.is_empty()
        && let Some(err) = first_err
    {
        return Err(err);
    }
    Ok(PlannedBoards {
        boards,
        skipped,
        warnings,
        any_stale,
    })
}

fn render_inbox_plan(
    plan: &InboxPlan,
    planned: &[PlannedBoard],
    scope: BoardScope,
    advance: InboxAdvance,
) -> (Vec<Value>, Vec<Line>) {
    let by_alias: BTreeMap<&str, &PlannedBoard> = planned
        .iter()
        .map(|board| (board.selected.alias.as_str(), board))
        .collect();
    let mut item_values = Vec::with_capacity(plan.items.len());
    let mut lines = Vec::new();
    for item in &plan.items {
        let Some(board) = by_alias.get(item.board_alias.as_str()) else {
            continue;
        };
        item_values.push(render_inbox_item(item, board, scope, &mut lines));
    }
    if lines.is_empty() {
        lines.push(Line::toned(Tone::Dim, "Inbox is clear."));
    } else if plan.has_more {
        let remaining = plan.total_unseen.saturating_sub(plan.items.len());
        let rerun = match scope {
            BoardScope::Multi => "bead board inbox --all-boards".to_owned(),
            BoardScope::Single => match planned.first() {
                Some(board) => format!("bead board inbox --board {}", board.selected.alias),
                None => "bead board inbox".to_owned(),
            },
        };
        let hint = match advance {
            InboxAdvance::Commit => format!(
                "{remaining} more unread item(s) (--limit or 32 KiB body budget reached; re-run `{rerun}`)"
            ),
            InboxAdvance::Peek => format!(
                "{remaining} more unread item(s) (--peek did not advance your cursor; run `{rerun}` or raise --limit)"
            ),
        };
        lines.push(Line::toned(Tone::Dim, hint));
    }
    (item_values, lines)
}

fn commit_inbox_deltas(commits: Vec<PendingCommit>, now_ms: u64) -> Result<(), Failure> {
    let mut errors: Vec<(String, Failure)> = Vec::new();
    for commit in commits {
        if let Err(err) = commit_board_inbox(
            &commit.store,
            &commit.caller,
            &commit.seed_cursor,
            &commit.delta,
            now_ms,
            Deadline::after(INBOX_COMMIT_LOCK_TIMEOUT),
            None,
        ) {
            errors.push((commit.alias, err.into()));
        }
    }
    let Some((first_alias, first_err)) = errors.first() else {
        return Ok(());
    };
    if errors.len() == 1 {
        return Err(Failure::new(
            first_err.code,
            format!(
                "failed to commit inbox cursor for board {first_alias}: {}",
                first_err.message
            ),
        ));
    }
    let details: Vec<String> = errors
        .iter()
        .map(|(alias, err)| format!("{alias}: {}", err.message))
        .collect();
    Err(Failure::new(
        first_err.code,
        format!(
            "failed to commit inbox cursors for {} boards ({})",
            errors.len(),
            details.join("; ")
        ),
    ))
}

fn render_inbox_item(
    item: &InboxItem,
    board: &PlannedBoard,
    scope: BoardScope,
    lines: &mut Vec<Line>,
) -> Value {
    let prefix = board.snap.binding.prefix.as_str();
    let proj = &board.snap.projection;
    let thread_id = proj
        .thread_short_id(prefix, item.thread_uid)
        .unwrap_or_else(|| item.thread_uid.to_string());
    let event_short_id = proj
        .message_short_id(prefix, item.event_id)
        .unwrap_or_else(|| item.event_id.to_string());

    let (type_name, kind_opt, reply_to_opt, added_opt) = match &item.kind {
        InboxItemKind::ThreadOpen { kind, .. } => ("thread_open", Some(kind.as_str()), None, None),
        InboxItemKind::Reply { reply_to } => ("reply", None, *reply_to, None),
        InboxItemKind::AwaitAdded { added_handles } => {
            ("await_added", None, None, Some(added_handles.as_slice()))
        }
        InboxItemKind::Escalated { kind } => ("escalated", Some(kind.as_str()), None, None),
        InboxItemKind::AwaitAndEscalate {
            added_handles,
            kind,
        } => (
            "await_and_escalate",
            Some(kind.as_str()),
            None,
            Some(added_handles.as_slice()),
        ),
    };

    let mut row = Fields::new()
        .with("board", item.board_alias.as_str())
        .with("id", event_short_id.as_str())
        .with("uid", item.event_id.to_string())
        .with("thread_id", thread_id.as_str())
        .with("thread_uid", item.thread_uid.to_string())
        .with("channel", item.channel.as_str())
        .with("priority", item.priority.as_str())
        .with("type", type_name)
        .with("author", item.actor.name.as_str())
        .with("at_ms", u64_value(item.at_ms))
        .with("at", event_time(item.at_ms))
        .with("truncated", item.truncated);
    if let Some(kind) = kind_opt {
        row = row.with("kind", kind);
    }
    if let Some(rt_uid) = reply_to_opt {
        let rt_id = proj
            .message_short_id(prefix, rt_uid)
            .unwrap_or_else(|| rt_uid.to_string());
        row = row
            .with("reply_to", rt_id)
            .with("reply_to_uid", rt_uid.to_string());
    }
    if let Some(added) = added_opt {
        row = row.with("added_handles", added.to_vec());
    }
    if let Some(body) = &item.body_preview {
        row = row.with("body", body.as_str());
    }

    push_inbox_item_lines(item, &thread_id, &event_short_id, scope, lines);
    row.into_value()
}

fn push_inbox_item_lines(
    item: &InboxItem,
    thread_id: &str,
    event_short_id: &str,
    scope: BoardScope,
    lines: &mut Vec<Line>,
) {
    let mut header = Line::toned(Tone::Warning, format!("[{}]", item.priority.as_str()))
        .with(Tone::Plain, " ")
        .with(Tone::Id, thread_id);
    if event_short_id != thread_id {
        header = header.with(Tone::Dim, format!(" ({event_short_id})"));
    }
    if scope == BoardScope::Multi {
        header = header.with(Tone::Dim, format!(" [{}]", item.board_alias));
    }
    header = header
        .with(Tone::Strong, format!("  {}", item.channel))
        .with(Tone::Who, format!("  {}", item.actor.name))
        .with(Tone::Dim, format!("  {}", event_time(item.at_ms)));
    lines.push(header);

    match &item.kind {
        InboxItemKind::ThreadOpen { .. } | InboxItemKind::Reply { .. } => {
            if let Some(body) = &item.body_preview {
                for body_line in visible_multiline(body).split('\n') {
                    lines.push(Line::toned(Tone::Plain, "  ").with(Tone::Verbatim, body_line));
                }
            }
            if item.truncated {
                lines.push(Line::toned(
                    Tone::Dim,
                    format!(
                        "  ... [truncated; run `bead board read --thread {thread_id} --board {}` for full message]",
                        item.board_alias
                    ),
                ));
            }
        }
        InboxItemKind::AwaitAdded { added_handles } => {
            lines.push(Line::toned(
                Tone::Who,
                format!("  now awaiting: {}", added_handles.join(", ")),
            ));
        }
        InboxItemKind::Escalated { kind } => {
            lines.push(Line::toned(Tone::Warning, format!("  escalated to {kind}")));
        }
        InboxItemKind::AwaitAndEscalate {
            added_handles,
            kind,
        } => {
            lines.push(Line::toned(
                Tone::Warning,
                format!(
                    "  escalated to {kind}; now awaiting: {}",
                    added_handles.join(", ")
                ),
            ));
        }
    }
}

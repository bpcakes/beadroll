use std::collections::BTreeMap;
use std::time::Duration;

use beadroll_core::board::{
    BoardCaller, BoardCursor, BoardInboxDelta, BoardInboxInput, INBOX_BODY_BUDGET_BYTES, InboxItem,
    InboxItemKind, InboxOptions, InboxPlan, plan_multi_board_inbox,
};
use beadroll_core::json::{Fields, Value};
use beadroll_core::time::event_time;
use beadroll_git::Deadline;
use beadroll_store::{
    BoardIdentityMode, BoardStore, commit_board_inbox_delivery_locked, cursor_file_name,
    cursors_dir, load_board_cursor_readonly, load_board_projection_locked,
};

use super::{
    BoardCommandOutput, BoardContext, BoardSelect, InboxAdvance, InboxArgs, PullFallbackNotice,
    ReadSnapshot, SelectedBoard, derive_identity, now_ms, pull_for_read, select_boards, u64_value,
};
use crate::cli::visible_multiline;
use crate::commands::{Delivered, ExitKind, Failure, Line, Reply, Tone};

const INBOX_COMMIT_LOCK_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq, Eq)]
enum BoardScope {
    Single,
    Multi,
}

struct PlannedBoard {
    selected: SelectedBoard,
    snap: ReadSnapshot,
    caller: BoardCaller,
    handle: String,
    project: Option<String>,
    cursor: BoardCursor,
}

struct PendingCommit {
    store: BoardStore,
    caller: BoardCaller,
    seed_cursor: BoardCursor,
    delta: BoardInboxDelta,
}

pub(crate) fn inbox(ctx: &BoardContext, args: InboxArgs) -> Result<BoardCommandOutput, Failure> {
    let (selected_boards, mut warnings) = select_boards(ctx, &args.select)?;
    let scope = match args.select {
        BoardSelect::All => BoardScope::Multi,
        BoardSelect::Single(_) => BoardScope::Single,
    };
    let now = now_ms(&ctx.detached.clock);
    let (planned, any_stale) =
        load_planned_boards(ctx, selected_boards, &args, scope, now, &mut warnings)?;

    let current_project = planned.first().and_then(|board| board.project.as_deref());
    let inputs: Vec<BoardInboxInput<'_>> = planned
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

    let (item_values, lines) = render_inbox_plan(&plan, &planned, scope);
    let board_names: Vec<String> = planned.iter().map(|b| b.selected.alias.clone()).collect();
    let single_handle = (scope == BoardScope::Single)
        .then(|| planned.first().map(|b| b.handle.clone()))
        .flatten();

    let mut fields = Fields::new()
        .with("items", item_values)
        .with("delivered", plan.items.len() as i64)
        .with("total_unseen", plan.total_unseen as i64)
        .with("has_more", plan.has_more)
        .with("peek", args.advance == InboxAdvance::Peek)
        .with("stale", any_stale);
    if scope == BoardScope::Multi {
        fields = fields.with("boards", board_names);
    } else if let Some(board) = board_names.first() {
        fields = fields.with("board", board.as_str());
        if let Some(handle) = &single_handle {
            fields = fields.with("handle", handle.as_str());
        }
    }

    let mut reply = Reply::new(fields.into_value(), lines);
    if args.advance == InboxAdvance::Commit {
        let commits: Vec<PendingCommit> = planned
            .into_iter()
            .filter_map(|board| {
                let delta = plan.deltas.remove(&board.selected.alias)?;
                Some(PendingCommit {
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

    Ok(BoardCommandOutput::with_warnings(reply, warnings))
}

fn load_planned_boards(
    ctx: &BoardContext,
    selected_boards: Vec<SelectedBoard>,
    args: &InboxArgs,
    scope: BoardScope,
    now: u64,
    warnings: &mut Vec<Failure>,
) -> Result<(Vec<PlannedBoard>, bool), Failure> {
    let mut planned = Vec::new();
    let mut any_stale = false;
    let mut first_pull_err: Option<Failure> = None;
    for selected in selected_boards {
        let snap = match pull_for_read(&selected, args.pull, PullFallbackNotice::Detailed) {
            Ok(snap) => snap,
            Err(err) if scope == BoardScope::Multi && err.exit_kind() != ExitKind::Interrupted => {
                warnings.push(Failure::new(
                    err.code,
                    format!("skipping board {}: {}", selected.alias, err.message),
                ));
                if first_pull_err.is_none() {
                    first_pull_err = Some(err);
                }
                continue;
            }
            Err(err) => return Err(err),
        };
        if snap.freshness.is_stale() {
            any_stale = true;
        }
        warnings.extend(snap.warnings.iter().cloned());
        let identity = derive_identity(
            ctx,
            &selected,
            snap.binding.replica,
            args.as_handle.as_deref(),
            BoardIdentityMode::Read,
        )?;
        let cursor =
            load_board_cursor_readonly(&selected.store, &snap.projection, &identity.caller, now)?;
        planned.push(PlannedBoard {
            selected,
            snap,
            caller: identity.caller,
            handle: identity.actor.name,
            project: identity.project,
            cursor,
        });
    }
    if planned.is_empty()
        && let Some(err) = first_pull_err
    {
        return Err(err);
    }
    Ok((planned, any_stale))
}

fn render_inbox_plan(
    plan: &InboxPlan,
    planned: &[PlannedBoard],
    scope: BoardScope,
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
        lines.push(Line::toned(
            Tone::Dim,
            format!(
                "{remaining} more unread item(s) (--limit or 32 KiB body budget reached; re-run `bead board inbox`)"
            ),
        ));
    }
    (item_values, lines)
}

fn commit_inbox_deltas(commits: Vec<PendingCommit>, now_ms: u64) -> Result<(), Failure> {
    for commit in commits {
        let cursor_path = cursors_dir(&commit.store).join(cursor_file_name(&commit.caller));
        if commit.delta.is_empty() && cursor_path.exists() {
            continue;
        }
        // Drop the loaded BoardProjection strictly outside ws.lock.
        let loaded_outside = {
            let ws_lock = commit
                .store
                .lock_ws(Deadline::after(INBOX_COMMIT_LOCK_TIMEOUT), None)?;
            let loaded = load_board_projection_locked(&ws_lock)?;
            let _ = commit_board_inbox_delivery_locked(
                &ws_lock,
                &loaded,
                &commit.caller,
                &commit.seed_cursor,
                &commit.delta,
                now_ms,
            )?;
            loaded
        };
        drop(loaded_outside);
    }
    Ok(())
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
                        "  ... [truncated; run `bead board read {thread_id} --board {}` for full message]",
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

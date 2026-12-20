use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use beadroll_core::board::{
    BoardCaller, BoardCursor, BoardInboxDelta, BoardInboxInput, INBOX_BODY_BUDGET_BYTES, InboxItem,
    InboxItemKind, InboxLimit, InboxOptions, InboxPlan, InboxPriority, plan_multi_board_inbox,
};
use beadroll_core::json::{Fields, Value};
use beadroll_core::time::event_time;
use beadroll_git::Deadline;
use beadroll_store::{BoardStore, load_board_cursor_readonly};
use beadroll_sync::commit_board_inbox;

use super::details::MessageView;
use super::preview::kind_tone;
use super::read::read_for_caller;
use super::{
    BoardCommandOutput, BoardContext, BoardScope, InboxAdvance, InboxArgs, PullFallbackNotice,
    PullMode, ReadSnapshot, SelectedBoard, SkippedBoard, display_message_id, display_thread_id,
    record_skipped_board, select_boards, u64_value,
};
use crate::commands::{Delivered, ExitKind, Failure, Line, Tone, counted};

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
    let now = ctx.detached.clock.real_ms();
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

    let single_handle = planned.boards.first().map(|b| b.handle.as_str());
    let explicit_handle = single_handle.filter(|_| {
        args.as_handle.is_some()
            || ctx.actor_flag.is_some()
            || ctx.original.var("BEAD_ACTOR").is_some()
    });
    let (item_values, lines) =
        render_inbox_plan(&plan, &planned.boards, scope, &args, explicit_handle);
    let board_names: Vec<String> = planned
        .boards
        .iter()
        .map(|b| b.selected.alias.clone())
        .collect();
    let fields = Fields::new()
        .with("items", item_values)
        .with("delivered", plan.items.len() as i64)
        .with("total_unseen", plan.total_unseen as i64)
        .with("has_more", plan.has_more)
        .with("peek", args.advance == InboxAdvance::Peek)
        .with("stale", planned.any_stale);
    let mut reply = scope.reply(fields, lines, board_names, single_handle, &planned.skipped);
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
        let loaded = read_for_caller(
            ctx,
            &selected,
            args.pull,
            args.as_handle.as_deref(),
            PullFallbackNotice::Detailed,
        )
        .and_then(|(snap, identity)| {
            let cursor = load_board_cursor_readonly(
                &selected.store,
                &snap.projection,
                &identity.caller,
                now,
            )?;
            Ok((snap, identity, cursor))
        });
        let (snap, identity, cursor) = match loaded {
            Ok(inputs) => inputs,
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
    args: &InboxArgs,
    explicit_handle: Option<&str>,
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
        lines.push(Line::from("Inbox is clear."));
    } else if plan.has_more
        && let Some(board) = planned.first()
    {
        lines.push(inbox_hint(
            plan,
            scope,
            &board.selected.alias,
            args,
            explicit_handle,
        ));
    }
    (item_values, lines)
}

fn inbox_hint(
    plan: &InboxPlan,
    scope: BoardScope,
    alias: &str,
    args: &InboxArgs,
    explicit_handle: Option<&str>,
) -> Line {
    let remaining = counted(
        plan.total_unseen.saturating_sub(plan.items.len()),
        "more unread item",
        "more unread items",
    );
    let mut rerun = match scope {
        BoardScope::Multi => "bead board inbox --all-boards".to_owned(),
        BoardScope::Single => format!("bead board inbox --board {alias}"),
    };
    if let Some(handle) = explicit_handle {
        rerun.push_str(&format!(" --as {handle}"));
    }
    if args.pull == PullMode::Local {
        rerun.push_str(" --local");
    }
    let hint = match args.advance {
        InboxAdvance::Peek => {
            let next = if plan.limited_by_count {
                format!("Run `{rerun} --peek --limit 0` to remove the item limit.")
            } else {
                format!(
                    "The 32 KiB body budget was reached. Run `{rerun} --limit {}` when ready to mark a batch as read.",
                    plan.items.len()
                )
            };
            format!("{remaining} (--peek did not advance your cursor). {next}")
        }
        InboxAdvance::Commit => {
            if args.limit != InboxLimit::default() {
                let limit = match args.limit {
                    InboxLimit::Max(n) => n.get(),
                    InboxLimit::Unlimited => 0,
                };
                rerun.push_str(&format!(" --limit {limit}"));
            }
            format!("{remaining} (--limit or 32 KiB body budget reached). Run `{rerun}` again.")
        }
    };
    Line::from(hint)
}

fn commit_inbox_deltas(commits: Vec<PendingCommit>, now_ms: u64) -> Result<(), Failure> {
    let mut errors: Vec<(String, Failure)> = Vec::new();
    for commit in commits {
        let git = &commit.store.workspace().settings.git;
        if let Err(err) = commit_board_inbox(
            &commit.store,
            &commit.caller,
            &commit.seed_cursor,
            &commit.delta,
            now_ms,
            Deadline::after(INBOX_COMMIT_LOCK_TIMEOUT),
            git.cancellation().map(Arc::as_ref),
        ) {
            let failure = Failure::from(err);
            if failure.exit_kind() == ExitKind::Interrupted {
                return Err(failure);
            }
            errors.push((commit.alias, failure));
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
    let thread_id = display_thread_id(proj, prefix, item.thread_uid);
    let event_short_id = display_message_id(proj, prefix, item.event_id);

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
        .with("truncated", item.truncated)
        .with_some("kind", kind_opt);
    if let Some(rt_uid) = reply_to_opt {
        let rt_id = display_message_id(proj, prefix, rt_uid);
        row = row
            .with("reply_to", rt_id)
            .with("reply_to_uid", rt_uid.to_string());
    }
    let view = item.body_preview.as_deref().map(|body| {
        if item.truncated {
            MessageView::literal(body)
        } else {
            MessageView::full(body)
        }
    });
    push_inbox_item_lines(
        item,
        &thread_id,
        &event_short_id,
        view.as_ref(),
        scope,
        lines,
    );
    if let Some(view) = view {
        row = view.with_fields(row);
    }
    row.with_some("added_handles", added_opt.map(<[_]>::to_vec))
        .with_some("body", item.body_preview.as_deref())
        .into_value()
}

fn push_inbox_item_lines(
    item: &InboxItem,
    thread_id: &str,
    event_short_id: &str,
    view: Option<&MessageView<'_>>,
    scope: BoardScope,
    lines: &mut Vec<Line>,
) {
    let tone = match item.priority {
        InboxPriority::AwaitingYou => Tone::Warning,
        InboxPriority::Mentioned | InboxPriority::RepliedToYou => Tone::Who,
        InboxPriority::Participated | InboxPriority::ProjectChannel | InboxPriority::Elsewhere => {
            Tone::Plain
        }
    };
    let label = item.priority.as_str().replace('_', " ");
    let mut header = Line::toned(tone, format!("[{label}]"))
        .with(Tone::Plain, " ")
        .with(Tone::Id, thread_id);
    if event_short_id != thread_id {
        header = header.with(Tone::Dim, format!(" ({event_short_id})"));
    }
    if scope == BoardScope::Multi {
        header = header.with(Tone::Plain, format!(" [{}]", item.board_alias));
    }
    header = header
        .with(Tone::Strong, format!("  {}", item.channel))
        .with(Tone::Who, format!("  {}", item.actor.name))
        .with(Tone::Dim, format!("  {}", event_time(item.at_ms)));
    lines.push(header);

    match &item.kind {
        InboxItemKind::ThreadOpen { .. } | InboxItemKind::Reply { .. } => {
            if let Some(view) = view {
                view.push_lines("  ", lines);
            }
            if item.truncated {
                lines.push(Line::from(format!(
                    "  ... [truncated; run `bead board read --thread {thread_id} --board {} --local` for full message]",
                    item.board_alias
                )));
            }
        }
        InboxItemKind::AwaitAdded { added_handles } => {
            lines.push(Line::toned(
                Tone::Who,
                format!("  now awaiting: {}", added_handles.join(", ")),
            ));
        }
        InboxItemKind::Escalated { kind } => {
            lines.push(Line::toned(
                kind_tone(kind),
                format!("  escalated to {kind}"),
            ));
        }
        InboxItemKind::AwaitAndEscalate {
            added_handles,
            kind,
        } => {
            lines.push(Line::toned(
                kind_tone(kind),
                format!(
                    "  escalated to {kind}; now awaiting: {}",
                    added_handles.join(", ")
                ),
            ));
        }
    }
}

use std::collections::BTreeMap;

use beadroll_core::board::{
    CallerOwnership, InboxLimit, InboxOptions, ThreadStatus, plan_board_inbox,
};
use beadroll_core::json::Fields;
use beadroll_core::time::event_time;
use beadroll_store::load_board_cursor_readonly;

use super::read::read_for_caller;
use super::{
    BOARD_SANDBOX_HINT, BoardCommandOutput, BoardContext, ChannelsArgs, ListScope, PendingCounts,
    PrimeArgs, PullFallbackNotice, pull_for_read, select_board,
};
use crate::cli::layout::{self, Block, Row, lay_out_lines, paragraph_lines, row};
use crate::commands::{Failure, Line, Reply, Tone, counted};

const NO_SECRETS_REMINDER: &str = "Every board channel is shared across everyone with Git read \
    access to the board remote. Never post secrets, API tokens, credentials, or personal data. \
    Retraction hides content on clients that apply it, but cannot erase Git history — rotate \
    exposed secrets and retire the board ref or repository if history must be purged.";

const COMMANDS: &[Row<'static>] = &[
    row(
        "",
        "bead board pending",
        "list threads awaiting you (alias: queue)",
    ),
    row(
        "",
        "bead board triage",
        "review full requests and confirm replies",
    ),
    row(
        "",
        "bead board snooze ID --for 1h",
        "defer a local reminder or use --clear to wake it",
    ),
    row(
        "",
        "bead board inbox",
        "deliver unread items, or use --peek to preview",
    ),
    row("", "bead board channels", "list active channels"),
    row("", "bead board read [TARGET]", "read a channel or thread"),
    row(
        "",
        "bead board search [TEXT]",
        "find messages by text, --issue-ref or --pr",
    ),
    row(
        "",
        "bead board wait [TARGET]",
        "wait for activity or use --inbox for unread items",
    ),
    row(
        "",
        "bead board post CHANNEL TEXT",
        "open a thread and request action with --ask HANDLE",
    ),
    row(
        "",
        "bead board reply ID TEXT",
        "answer requests or use --keep-awaiting",
    ),
    row("", "bead board ack ID", "acknowledge one routine request"),
    row(
        "",
        "bead board ask ID HANDLE...",
        "request a response or clear requests with --clear",
    ),
    row(
        "",
        "bead board escalate ID",
        "mark a blocker or set a different --kind",
    ),
    row(
        "",
        "bead board resolve ID",
        "resolve a thread and clear requests",
    ),
    row(
        "",
        "bead board retract MSG_ID",
        "hide a message or restore it with --undo",
    ),
    row("", "bead board whoami", "check your handle and ownership"),
    row(
        "",
        "bead board sync",
        "exchange board events with the remote",
    ),
    row(
        "",
        "bead board doctor",
        "diagnose store health and SSH configuration",
    ),
    row(
        "",
        "bead board onboard",
        "show hook snippets and sandbox settings",
    ),
];

pub(crate) fn prime(ctx: &BoardContext, args: PrimeArgs) -> Result<BoardCommandOutput, Failure> {
    let selected = select_board(ctx, args.board.as_deref())?;
    let (snap, identity) = read_for_caller(
        ctx,
        &selected,
        args.pull,
        args.as_handle.as_deref(),
        PullFallbackNotice::Redacted,
    )?;

    let now_ms = ctx.detached.clock.real_ms();
    let pending = PendingCounts::read(&selected.store, &snap.projection, &identity.caller, now_ms);
    let mut open_threads = 0usize;
    let mut total_threads = 0usize;
    for (&uid, thread) in snap.projection.threads() {
        if snap.projection.root_retracted(uid) {
            continue;
        }
        total_threads += 1;
        if thread.status() == ThreadStatus::Open {
            open_threads += 1;
        }
    }

    let cursor =
        load_board_cursor_readonly(&selected.store, &snap.projection, &identity.caller, now_ms)?;
    let inbox_plan = plan_board_inbox(
        &selected.alias,
        &snap.projection,
        &cursor,
        &identity.caller,
        identity.project.as_deref(),
        InboxOptions {
            limit: InboxLimit::from_cli(1),
            body_budget_bytes: 0,
            ..InboxOptions::default()
        },
    );
    let unread_count = inbox_plan.total_unseen;
    let ownership = match identity.caller.ownership() {
        CallerOwnership::Handle => "handle",
        CallerOwnership::Session { .. } => "session",
    };

    // Strict zero-journal-text invariant: include ONLY validated local alias, caller's own
    // validated handle, integer counts, and static workflow/no-secrets instructions.
    let counts = Fields::new()
        .with("pending", pending.active as i64)
        .with("snoozed", pending.snoozed as i64)
        .with_some("snoozes_unavailable", pending.unavailable.then_some(true))
        .with("unread", unread_count as i64)
        .with("open_threads", open_threads as i64)
        .with("total_threads", total_threads as i64)
        .into_value();
    let result = Fields::new()
        .with("board", selected.alias.as_str())
        .with("handle", identity.actor.name.as_str())
        .with("ownership", ownership)
        .with("counts", counts)
        .with("stale", snap.freshness.is_stale())
        .with("reminder", NO_SECRETS_REMINDER)
        .with("sandbox_hint", BOARD_SANDBOX_HINT)
        .into_value();

    let width = layout::width(ctx.original.var("COLUMNS"));
    let standing = format!(
        "{} pending awaiting you{}, {unread_count} unread, {} ({total_threads} total).",
        pending.active,
        pending.note(),
        counted(open_threads, "open thread", "open threads"),
    );
    let mut lines = vec![Line::toned(Tone::Heading, "bead board workflow")];
    lines.extend(lay_out_lines(
        &[Block::Rows(&[
            row("Board", &selected.alias, ""),
            row(
                "You",
                &identity.actor.name,
                &format!("{ownership} ownership"),
            ),
            row("Standing", "", &standing),
        ])],
        width,
    ));
    lines.push(Line::new());
    lines.push(Line::toned(Tone::Strong, "Commands"));
    lines.extend(lay_out_lines(&[Block::Rows(COMMANDS)], width));
    lines.push(Line::new());
    lines.push(Line::toned(Tone::Warning, "Shared visibility:"));
    lines.extend(paragraph_lines(NO_SECRETS_REMINDER, width));
    lines.push(Line::new());
    lines.push(Line::toned(Tone::Strong, "Sandbox note:"));
    lines.extend(paragraph_lines(BOARD_SANDBOX_HINT, width));
    let mut warnings = snap.warnings;
    if pending.unavailable {
        warnings.push(super::snooze::unavailable_warning(&selected.alias));
    }
    Ok(BoardCommandOutput::with_warnings(
        Reply::new(result, lines),
        warnings,
    ))
}

#[derive(Default)]
struct ChannelSummary {
    open: usize,
    resolved: usize,
    archived: usize,
    retracted: usize,
    messages: usize,
    latest_at_ms: u64,
}

pub(crate) fn channels(
    ctx: &BoardContext,
    args: ChannelsArgs,
) -> Result<BoardCommandOutput, Failure> {
    let selected = select_board(ctx, args.board.as_deref())?;
    let snap = pull_for_read(&selected, args.pull, PullFallbackNotice::Detailed)?;
    let mut by_channel: BTreeMap<&str, ChannelSummary> = BTreeMap::new();

    for (&uid, thread) in snap.projection.threads() {
        let summary = by_channel.entry(thread.channel.as_str()).or_default();
        if snap.projection.root_retracted(uid) {
            summary.retracted += 1;
            continue;
        }
        match thread.status() {
            ThreadStatus::Open => summary.open += 1,
            ThreadStatus::Resolved => summary.resolved += 1,
            ThreadStatus::Archived => summary.archived += 1,
        }
        for &msg_uid in &thread.message_order {
            if let Some(msg) = snap.projection.message(msg_uid)
                && !msg.is_retracted()
            {
                summary.messages += 1;
                summary.latest_at_ms = summary.latest_at_ms.max(msg.at_ms);
            }
        }
    }

    let width = layout::width(ctx.original.var("COLUMNS"));
    let mut channel_values = Vec::new();
    let mut summaries = Vec::new();
    for (channel, summary) in by_channel {
        if args.scope == ListScope::Active && summary.open == 0 {
            continue;
        }
        let mut entry = Fields::new()
            .with("channel", channel)
            .with("open", summary.open as i64)
            .with("resolved", summary.resolved as i64)
            .with("archived", summary.archived as i64)
            .with("retracted", summary.retracted as i64)
            .with("messages", summary.messages as i64);
        let latest = if summary.latest_at_ms > 0 {
            let time = event_time(summary.latest_at_ms);
            entry = entry
                .with("latest_at_ms", summary.latest_at_ms as i64)
                .with("latest_at", time.as_str());
            if width.is_some_and(|columns| columns < time.len() + 2) {
                time.replace('T', " ")
            } else {
                time
            }
        } else {
            String::from("no timestamp")
        };
        channel_values.push(entry.into_value());

        let mut counts = vec![
            counted(summary.messages, "message", "messages"),
            format!("{} open", summary.open),
        ];
        if args.scope == ListScope::All {
            for (count, label) in [
                (summary.resolved, "resolved"),
                (summary.archived, "archived"),
                (summary.retracted, "retracted"),
            ] {
                if count > 0 {
                    counts.push(format!("{count} {label}"));
                }
            }
        }
        summaries.push((channel, latest, counts.join("   ")));
    }

    let rows: Vec<_> = summaries
        .iter()
        .map(|(channel, latest, counts)| row(channel, latest, counts))
        .collect();
    let mut lines = lay_out_lines(&[Block::Rows(&rows)], width);
    if lines.is_empty() {
        let msg = if args.scope == ListScope::Active {
            "No active channels (pass --all to include resolved, archived, or retracted threads)."
        } else {
            "No channels on this board yet."
        };
        lines.extend(paragraph_lines(msg, width));
    }

    let result = Fields::new()
        .with("board", selected.alias.as_str())
        .with("channels", channel_values)
        .with("stale", snap.freshness.is_stale())
        .into_value();
    Ok(BoardCommandOutput::with_warnings(
        Reply::new(result, lines),
        snap.warnings,
    ))
}

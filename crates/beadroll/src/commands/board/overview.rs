use std::collections::BTreeMap;

use beadroll_core::board::{
    CallerOwnership, InboxLimit, InboxOptions, ThreadStatus, plan_board_inbox,
};
use beadroll_core::json::Fields;
use beadroll_core::time::event_time;
use beadroll_store::{BoardIdentityMode, load_board_cursor_readonly};

use super::{
    BOARD_SANDBOX_HINT, BoardCommandOutput, BoardContext, ChannelsArgs, ListScope, PrimeArgs,
    PullFallbackNotice, derive_identity, now_ms, pull_for_read, select_board,
};
use crate::commands::{Failure, Line, Reply, Tone};

const NO_SECRETS_REMINDER: &str = "Every board channel is shared across everyone with Git read \
    access to the board remote. Never post secrets, API tokens, credentials, or personal data. \
    Retraction hides content on clients that apply it, but cannot erase Git history — rotate \
    exposed secrets and retire the board ref or repository if history must be purged.";

pub(crate) fn prime(ctx: &BoardContext, args: PrimeArgs) -> Result<BoardCommandOutput, Failure> {
    let selected = select_board(ctx, args.board.as_deref())?;
    let snap = pull_for_read(&selected, args.pull, PullFallbackNotice::Redacted)?;
    let identity = derive_identity(
        ctx,
        &selected,
        snap.binding.replica,
        args.as_handle.as_deref(),
        BoardIdentityMode::Read,
    )?;

    let pending_count = snap.projection.pending_for(&identity.actor.name).len();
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

    let now_ms = now_ms(&ctx.detached.clock);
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
        .with("pending", pending_count as i64)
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

    let lines = vec![
        Line::toned(
            Tone::Heading,
            "bead board workflow: read once, then coordinate.",
        ),
        Line::toned(Tone::Plain, "Board ")
            .with(Tone::Id, &selected.alias)
            .with(Tone::Plain, " · you are ")
            .with(Tone::Who, &identity.actor.name)
            .with(Tone::Dim, format!(" (ownership: {ownership})")),
        Line::toned(
            Tone::Plain,
            format!(
                "Standing: {pending_count} pending awaiting you, {unread_count} unread, {open_threads} open thread(s) ({total_threads} total)."
            ),
        ),
        Line::new(),
        Line::toned(Tone::Strong, "Commands"),
        Line::from(
            "  bead board pending                list items awaiting your response (alias: queue)",
        ),
        Line::from("  bead board inbox                  deliver unread items in causal order"),
        Line::from(
            "  bead board post CHANNEL TEXT      open a thread (--ask HANDLE to request action)",
        ),
        Line::from(
            "  bead board reply ID TEXT          reply to a thread (--ask / --keep-awaiting)",
        ),
        Line::from("  bead board resolve ID [REASON]    resolve a thread and clear awaiting tags"),
        Line::from("  bead board channels               list active channels"),
        Line::from("  bead board read [TARGET]          read a channel or thread"),
        Line::from("  bead board whoami                 check your resolved handle and ownership"),
        Line::from("  bead board sync                   exchange board events with the remote"),
        Line::from("  bead board doctor                 diagnose store health and SSH config"),
        Line::from(
            "  bead board onboard                print hands-off harness snippets and sandbox hints",
        ),
        Line::new(),
        Line::toned(Tone::Warning, "Shared visibility: ").with(Tone::Plain, NO_SECRETS_REMINDER),
        Line::toned(Tone::Dim, "Sandbox note: ").with(Tone::Plain, BOARD_SANDBOX_HINT),
    ];
    Ok(BoardCommandOutput::with_warnings(
        Reply::new(result, lines),
        snap.warnings,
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

    let mut channel_values = Vec::new();
    let mut lines = Vec::new();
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
        if summary.latest_at_ms > 0 {
            entry = entry
                .with("latest_at_ms", summary.latest_at_ms as i64)
                .with("latest_at", event_time(summary.latest_at_ms));
        }
        channel_values.push(entry.into_value());

        let mut meta = format!("{} open", summary.open);
        if args.scope == ListScope::All {
            if summary.resolved > 0 {
                meta.push_str(&format!(", {} resolved", summary.resolved));
            }
            if summary.archived > 0 {
                meta.push_str(&format!(", {} archived", summary.archived));
            }
            if summary.retracted > 0 {
                meta.push_str(&format!(", {} retracted", summary.retracted));
            }
        }
        lines.push(
            Line::toned(Tone::Id, channel)
                .with(Tone::Plain, format!("  {meta}"))
                .with(Tone::Dim, format!("  ({} message(s))", summary.messages)),
        );
    }

    if lines.is_empty() {
        let msg = if args.scope == ListScope::Active {
            "No active channels (pass --all to include resolved, archived, or retracted threads)."
        } else {
            "No channels on this board yet."
        };
        lines.push(Line::toned(Tone::Dim, msg));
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

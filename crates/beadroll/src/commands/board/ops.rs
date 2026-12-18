use beadroll_core::board::CallerOwnership;
use beadroll_core::json::Fields;
use beadroll_git::Deadline;
use beadroll_store::{BoardIdentityMode, TerminalPresence};
use beadroll_sync::{
    BoardExchangeFailure, BoardPublication, BoardRekeyCompletion, BoardStateValidator,
    exchange_board, rekey_board,
};

use super::{
    BoardCommandOutput, BoardContext, RekeyArgs, SyncArgs, WhoamiArgs, derive_identity,
    select_board, string_warnings, u64_value,
};
use crate::commands::{ExitKind, Failure, Line, Reply, Tone};

fn publication_name(pub_state: BoardPublication) -> &'static str {
    match pub_state {
        BoardPublication::Confirmed => "confirmed",
        BoardPublication::Unconfirmed => "unconfirmed",
        BoardPublication::Unknown => "unknown",
    }
}

fn completion_name(completion: BoardRekeyCompletion) -> &'static str {
    match completion {
        BoardRekeyCompletion::Complete => "complete",
        BoardRekeyCompletion::PendingRecovery => "pending_recovery",
        BoardRekeyCompletion::PendingMerge => "pending_merge",
    }
}

pub(crate) fn sync(ctx: &BoardContext, args: SyncArgs) -> Result<BoardCommandOutput, Failure> {
    let selected = select_board(ctx, args.board.as_deref())?;
    let mut validator = BoardStateValidator::new();
    match exchange_board(&selected.store, &mut validator, None, Deadline::Never) {
        Ok(outcome) => {
            let warnings = string_warnings(&outcome.warnings);
            let mut fields = Fields::new()
                .with("alias", selected.alias.as_str())
                .with("workspace", outcome.binding.workspace.as_str())
                .with("publication", publication_name(outcome.publication))
                .with("pulled", outcome.pulled)
                .with("pushed", outcome.pushed)
                .with("attempts", i64::from(outcome.attempts))
                .with("tip", outcome.tip.as_str())
                .with("repacked", outcome.repacked)
                .with("forks", outcome.forks.clone());
            if let Some(rebuilt) = &outcome.rebuilt {
                fields = fields.with("rebuilt", rebuilt.as_str());
            }
            if !outcome.warnings.is_empty() {
                fields = fields.with("warnings", outcome.warnings.clone());
            }
            let mut lines = vec![
                Line::toned(Tone::Done, "✓")
                    .with(Tone::Plain, " Synced board ")
                    .with(Tone::Id, &selected.alias)
                    .with(
                        Tone::Dim,
                        format!(
                            ": pulled {}, pushed {} event(s)",
                            outcome.pulled, outcome.pushed
                        ),
                    ),
            ];
            if !outcome.forks.is_empty() {
                lines.push(Line::toned(
                    Tone::Warning,
                    format!(
                        "  archived {} forked replica segment(s)",
                        outcome.forks.len()
                    ),
                ));
            }
            if let Some(rebuilt) = &outcome.rebuilt {
                lines.push(Line::toned(
                    Tone::Dim,
                    format!("  rebuilt sync.git: {rebuilt}"),
                ));
            }
            Ok(BoardCommandOutput::with_warnings(
                Reply::new(fields.into_value(), lines),
                warnings,
            ))
        }
        Err(fail) => Err(sync_failure(&selected.alias, *fail)),
    }
}

fn sync_failure(alias: &str, fail: BoardExchangeFailure) -> Failure {
    let mut failure = Failure::from(fail.error);
    let mut details = Fields::new()
        .with("alias", alias)
        .with("publication", publication_name(fail.publication))
        .with("pulled", fail.pulled);
    if !fail.forks.is_empty() {
        details = details.with("forks", fail.forks.clone());
    }
    if let Some(rebuilt) = &fail.rebuilt {
        details = details.with("rebuilt", rebuilt.as_str());
    }
    if !fail.warnings.is_empty() {
        details = details.with("warnings", fail.warnings.clone());
    }
    let suffix = match fail.publication {
        BoardPublication::Confirmed => {
            " (push confirmed on remote; local cleanup or acknowledgment did not complete)"
        }
        BoardPublication::Unknown => " (publication status unknown; uncertain-push.json saved)",
        BoardPublication::Unconfirmed => "",
    };
    if !suffix.is_empty() {
        failure.message.push_str(suffix);
    }
    if !fail.warnings.is_empty() {
        failure.message.push_str("; warnings: ");
        failure.message.push_str(&fail.warnings.join("; "));
    }
    if failure.exit_kind() != ExitKind::Interrupted && failure.hint().is_none() {
        match fail.publication {
            BoardPublication::Unknown => {
                failure = failure.with_hint(format!(
                    "run `bead board sync --board {alias}` to reconcile the uncertain push"
                ));
            }
            BoardPublication::Confirmed => {
                failure = failure.with_hint(format!(
                    "the remote accepted the push; run `bead board sync --board {alias}` to finish local cleanup"
                ));
            }
            BoardPublication::Unconfirmed => {}
        }
    }
    failure.with_details(details.into_value())
}

pub(crate) fn rekey(ctx: &BoardContext, args: RekeyArgs) -> Result<BoardCommandOutput, Failure> {
    let selected = select_board(ctx, args.board.as_deref())?;
    let outcome = rekey_board(&selected.store, args.force, Deadline::Never)?;
    let warnings = string_warnings(&outcome.warnings);
    let mut fields = Fields::new()
        .with("alias", selected.alias.as_str())
        .with("workspace", outcome.binding.workspace.as_str())
        .with("old_replica", outcome.old_replica.as_str())
        .with("new_replica", outcome.new_replica.as_str())
        .with("binding_epoch", u64_value(outcome.binding.binding_epoch))
        .with("completion", completion_name(outcome.completion))
        .with("reemitted", outcome.reemitted.len() as i64)
        .with("checkpoints", outcome.checkpoints.len() as i64)
        .with("quarantined", outcome.quarantined.len() as i64)
        .with("pulled", outcome.pulled)
        .with("repacked", outcome.repacked)
        .with("forks", outcome.forks.clone());
    if let Some(rebuilt) = &outcome.rebuilt {
        fields = fields.with("rebuilt", rebuilt.as_str());
    }
    if !outcome.warnings.is_empty() {
        fields = fields.with("warnings", outcome.warnings.clone());
    }
    let mut lines = vec![
        Line::toned(Tone::Done, "✓")
            .with(Tone::Plain, " Rekeyed board ")
            .with(Tone::Id, &selected.alias)
            .with(
                Tone::Plain,
                format!(": {} -> {}", outcome.old_replica, outcome.new_replica),
            )
            .with(
                Tone::Dim,
                format!(
                    " (re-emitted {}, quarantined {})",
                    outcome.reemitted.len(),
                    outcome.quarantined.len()
                ),
            ),
    ];
    if !outcome.reemitted.is_empty() || outcome.completion != BoardRekeyCompletion::Complete {
        lines.push(Line::toned(
            Tone::Dim,
            format!(
                "  run `bead board sync --board {}` to publish",
                selected.alias
            ),
        ));
    }
    Ok(BoardCommandOutput::with_warnings(
        Reply::new(fields.into_value(), lines),
        warnings,
    ))
}

pub(crate) fn whoami(ctx: &BoardContext, args: WhoamiArgs) -> Result<BoardCommandOutput, Failure> {
    let selected = select_board(ctx, args.board.as_deref())?;
    let replica = selected.store.read_verified_binding()?.replica;
    let identity = derive_identity(
        ctx,
        &selected,
        replica,
        args.as_handle.as_deref(),
        BoardIdentityMode::Read,
    )?;
    let ownership = match identity.caller.ownership() {
        CallerOwnership::Handle => "handle",
        CallerOwnership::Session { .. } => "session",
    };
    let terminal = match ctx.terminal {
        TerminalPresence::Interactive => "interactive",
        TerminalPresence::Headless => "headless",
    };
    let mut fields = Fields::new()
        .with("board", selected.alias.as_str())
        .with("handle", identity.actor.name.as_str())
        .with("caller", identity.caller.key())
        .with("ownership", ownership)
        .with("terminal", terminal)
        .with("replica", replica.as_str());
    if let Some(agent) = &identity.actor.agent {
        fields = fields.with("agent", agent.as_str());
    }
    if let Some(thread) = &identity.actor.thread {
        fields = fields.with("thread", thread.as_str());
    }
    if let Some(project) = &identity.project {
        fields = fields.with("project", project.as_str());
    }
    let result = fields.into_value();

    let mut lines = vec![
        Line::toned(Tone::Plain, "You are ")
            .with(Tone::Who, &identity.actor.name)
            .with(
                Tone::Dim,
                format!(
                    " (board {}, ownership: {ownership}, replica {replica})",
                    selected.alias
                ),
            ),
    ];
    let mut details = Vec::new();
    if let Some(agent) = &identity.actor.agent {
        details.push(format!("agent {agent}"));
    }
    if let Some(thread) = &identity.actor.thread {
        details.push(format!("thread {thread}"));
    }
    if let Some(project) = &identity.project {
        details.push(format!("project {project}"));
    }
    details.push(format!("terminal {terminal}"));
    lines.push(Line::toned(Tone::Dim, format!("  {}", details.join(" · "))));

    Ok(BoardCommandOutput::ok(Reply::new(result, lines)))
}

use beadroll_core::board::CallerOwnership;
use beadroll_core::json::Fields;
use beadroll_git::{Deadline, redact_urls_in_text};
use beadroll_store::{BoardIdentityMode, TerminalPresence};
use beadroll_sync::{
    BoardExchangeFailure, BoardPublication, BoardRekeyCompletion, BoardStateValidator,
    exchange_board, rekey_board,
};

use super::{
    BoardCommandOutput, BoardContext, BoardSelect, RekeyArgs, SelectedBoard, WhoamiArgs,
    derive_identity, for_each_joined_board, publication_name, select_board, u64_value,
};
use crate::commands::{ExitKind, Failure, Line, Reply, Retryability, Tone, counted};

fn completion_name(completion: BoardRekeyCompletion) -> &'static str {
    match completion {
        BoardRekeyCompletion::Complete => "complete",
        BoardRekeyCompletion::PendingRecovery => "pending_recovery",
        BoardRekeyCompletion::PendingMerge => "pending_merge",
    }
}

struct Synced {
    fields: Fields,
    lines: Vec<Line>,
    warnings: Vec<String>,
}

pub(crate) fn sync(ctx: &BoardContext, select: BoardSelect) -> Result<BoardCommandOutput, Failure> {
    if let BoardSelect::Single(flag) = select {
        let board = select_board(ctx, flag.as_deref())?;
        let result = sync_one(&board)?;
        return Ok(BoardCommandOutput::with_config_warnings(
            result.fields,
            result.lines,
            result.warnings,
        ));
    }

    let mut successes = Vec::new();
    let mut failures = Vec::new();
    let mut warnings = Vec::new();
    let mut lines = Vec::new();
    for_each_joined_board(ctx, |alias, board| {
        match board
            .map_err(redact_sync_error)
            .and_then(|selected| sync_one(&selected))
        {
            Ok(result) => {
                warnings.extend(
                    result
                        .warnings
                        .iter()
                        .map(|message| format!("{alias}: {message}")),
                );
                successes.push(
                    result
                        .fields
                        .with_non_empty("warnings", result.warnings)
                        .into_value(),
                );
                lines.extend(result.lines);
            }
            Err(error) if error.exit_kind() == ExitKind::Interrupted => return Err(error),
            Err(error) => failures.push((alias, error)),
        }
        Ok(())
    })?;
    let fields = Fields::new().with("boards", successes);
    if let Some((_, first)) = failures
        .iter()
        .find(|(_, error)| !error.is_retryable())
        .or_else(|| failures.first())
    {
        let code = first.code;
        let retry = if first.is_retryable() {
            Retryability::Retryable
        } else {
            Retryability::NotRetryable
        };
        let mut summary: Vec<String> = lines.iter().map(Line::text).collect();
        summary.extend(warnings);
        let mut failed = Vec::new();
        for (alias, error) in failures {
            let mut reason = format!("{alias} failed: {}", error.message);
            if let Some(hint) = error.hint() {
                reason.push_str(&format!(" ({hint})"));
            }
            summary.push(reason);
            failed.push(
                Fields::new()
                    .with("alias", alias)
                    .with("code", error.code.as_str())
                    .with("message", error.message.as_str())
                    .with("retryable", error.is_retryable())
                    .with_some("hint", error.hint())
                    .with_some("details", error.details().cloned())
                    .into_value(),
            );
        }
        let details = fields.with("failed", failed).into_value();
        return Err(Failure::new(
            code,
            format!("board sync incomplete. {}", summary.join(". ")),
        )
        .with_details(details)
        .with_retryable(retry)
        .with_hint(
            "Inspect each failure and run `bead board sync --board ALIAS` for the affected boards.",
        ));
    }
    Ok(BoardCommandOutput::with_config_warnings(
        fields, lines, warnings,
    ))
}

fn redact_sync_error(mut error: Failure) -> Failure {
    let message = redact_urls_in_text(&error.message);
    if message != error.message {
        error.message = message;
        error.raw = None;
    }
    if let Some(hint) = error.hint().map(redact_urls_in_text) {
        error = error.with_hint(hint);
    }
    error
}

fn sync_warnings(warnings: &[String]) -> Vec<String> {
    warnings
        .iter()
        .map(|warning| redact_urls_in_text(warning))
        .collect()
}

fn sync_one(selected: &SelectedBoard) -> Result<Synced, Failure> {
    let mut validator = BoardStateValidator::new();
    match exchange_board(&selected.store, &mut validator, None, Deadline::Never) {
        Ok(outcome) => {
            let fields = Fields::new()
                .with("alias", selected.alias.as_str())
                .with("workspace", outcome.binding.workspace.as_str())
                .with("publication", publication_name(outcome.publication))
                .with("pulled", outcome.pulled)
                .with("pushed", outcome.pushed)
                .with("attempts", i64::from(outcome.attempts))
                .with("tip", outcome.tip.as_str())
                .with("repacked", outcome.repacked)
                .with("forks", outcome.forks.clone())
                .with_some("rebuilt", outcome.rebuilt.as_deref());
            let mut lines = vec![
                Line::toned(Tone::Done, "✓")
                    .with(Tone::Plain, " Synced board ")
                    .with(Tone::Id, &selected.alias)
                    .with(
                        Tone::Plain,
                        format!(
                            ": pulled {}, pushed {}",
                            counted(outcome.pulled as usize, "event", "events"),
                            counted(outcome.pushed as usize, "event", "events")
                        ),
                    ),
            ];
            if !outcome.forks.is_empty() {
                lines.push(Line::toned(
                    Tone::Warning,
                    format!(
                        "  archived {}",
                        counted(
                            outcome.forks.len(),
                            "forked replica segment",
                            "forked replica segments"
                        )
                    ),
                ));
            }
            if let Some(rebuilt) = &outcome.rebuilt {
                lines.push(Line::toned(
                    Tone::Plain,
                    format!("  rebuilt sync.git: {rebuilt}"),
                ));
            }
            Ok(Synced {
                fields,
                lines,
                warnings: sync_warnings(&outcome.warnings),
            })
        }
        Err(fail) => Err(sync_failure(&selected.alias, *fail)),
    }
}

fn sync_failure(alias: &str, fail: BoardExchangeFailure) -> Failure {
    let mut failure = redact_sync_error(Failure::from(fail.error));
    let warnings = sync_warnings(&fail.warnings);
    let details = Fields::new()
        .with("alias", alias)
        .with("publication", publication_name(fail.publication))
        .with("pulled", fail.pulled)
        .with_non_empty("forks", fail.forks)
        .with_some("rebuilt", fail.rebuilt);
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
    if !warnings.is_empty() {
        failure.message.push_str("; warnings: ");
        failure.message.push_str(&warnings.join("; "));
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
    failure.with_details(details.with_non_empty("warnings", warnings).into_value())
}

pub(crate) fn rekey(ctx: &BoardContext, args: RekeyArgs) -> Result<BoardCommandOutput, Failure> {
    let selected = select_board(ctx, args.board.as_deref())?;
    let outcome = rekey_board(&selected.store, args.force, Deadline::Never)?;
    let fields = Fields::new()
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
        .with("forks", outcome.forks)
        .with_some("rebuilt", outcome.rebuilt);
    let mut lines = vec![
        Line::toned(Tone::Done, "✓")
            .with(Tone::Plain, " Rekeyed board ")
            .with(Tone::Id, &selected.alias)
            .with(
                Tone::Plain,
                format!(": {} -> {}", outcome.old_replica, outcome.new_replica),
            )
            .with(
                Tone::Plain,
                format!(
                    " (re-emitted {}, quarantined {})",
                    outcome.reemitted.len(),
                    outcome.quarantined.len()
                ),
            ),
    ];
    if !outcome.reemitted.is_empty() || outcome.completion != BoardRekeyCompletion::Complete {
        lines.push(Line::toned(
            Tone::Plain,
            format!(
                "  run `bead board sync --board {}` to publish",
                selected.alias
            ),
        ));
    }
    Ok(BoardCommandOutput::with_config_warnings(
        fields,
        lines,
        outcome.warnings,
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
    for (key, value) in [
        ("agent", identity.actor.agent.as_deref()),
        ("thread", identity.actor.thread.as_deref()),
        ("project", identity.project.as_deref()),
    ] {
        if let Some(value) = value {
            fields.set(key, value);
            details.push(format!("{key} {value}"));
        }
    }
    details.push(format!("terminal {terminal}"));
    lines.push(Line::toned(Tone::Dim, format!("  {}", details.join(" · "))));

    Ok(BoardCommandOutput::ok(Reply::new(
        fields.into_value(),
        lines,
    )))
}

#[cfg(test)]
mod tests {
    use beadroll_sync::{Error, MergeProgress};

    use super::*;

    #[test]
    fn sync_failure_redacts_git_urls_in_the_message_hint_and_nested_warnings() {
        let url = "https://user:PRIVATE@example.invalid/repo.git?token=PRIVATE";
        let failed = BoardExchangeFailure {
            error: Error::WithHint {
                source: Box::new(Error::GitError(format!("push failed for {url}"))),
                hint: format!("check {url}"),
            },
            publication: BoardPublication::Unconfirmed,
            pulled: 0,
            progress: MergeProgress::Untouched,
            forks: Vec::new(),
            rebuilt: None,
            binding: None,
            warnings: vec![format!("cleanup failed for {url}")],
        };
        let error = sync_failure("ops", failed);
        assert!(!error.message.contains("PRIVATE"));
        assert_eq!(error.hint(), Some("check https://example.invalid/repo.git"));
        let warnings = error
            .details()
            .unwrap()
            .get("warnings")
            .unwrap()
            .as_array()
            .unwrap();
        let warning = warnings[0].as_str().unwrap();
        assert_eq!(
            warning,
            "cleanup failed for https://example.invalid/repo.git"
        );
        assert!(error.message.contains(warning));
    }
}

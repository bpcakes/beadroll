use std::ffi::OsStr;

use beadroll_core::board::{ActionableTag, BoardProjection, BoardThread, HandoffKind};
use beadroll_core::code::Code;
use beadroll_core::json::{Fields, Value};
use beadroll_core::time::event_time;
use beadroll_git::redact_urls_in_text;
use beadroll_store::{BoardIdentity, BoardIdentityMode, BoardRequestScope};
use beadroll_sync::{BoardStateValidator, pull_board_with_lock_wait};

use super::read::read_for_caller;
use super::{
    BoardContext, Freshness, PullFallbackNotice, PullMode, READ_PULL_LOCK_TIMEOUT, ReadSnapshot,
    SelectedBoard, derive_identity, display_message_id, u64_value,
};
use crate::commands::{ExitKind, Failure, Line, OutputMode, Tone};

pub(super) struct RequestViewer {
    pub(super) identity: BoardIdentity,
    output: OutputMode,
    scope: Option<BoardRequestScope>,
}

pub(super) fn read_for_viewer(
    ctx: &BoardContext,
    board: &SelectedBoard,
    pull: PullMode,
    as_handle: Option<&OsStr>,
    output: OutputMode,
    columns: Option<&[String]>,
) -> Result<(ReadSnapshot, RequestViewer), Failure> {
    let (snap, identity) =
        read_for_caller(ctx, board, pull, as_handle, PullFallbackNotice::Detailed)?;
    let scope = match output {
        OutputMode::Human => None,
        OutputMode::Json
            if columns.is_some_and(|names| !names.iter().any(|name| name == "requests")) =>
        {
            None
        }
        OutputMode::Json => Some(BoardRequestScope::new(
            &board.store,
            board.registry_key,
            &board.alias,
            &snap.binding,
            &identity,
        )?),
    };
    Ok((
        snap,
        RequestViewer {
            identity,
            scope,
            output,
        },
    ))
}

pub(super) fn read_for_review(
    ctx: &BoardContext,
    board: &SelectedBoard,
    as_handle: Option<&OsStr>,
) -> Result<(ReadSnapshot, RequestViewer), Failure> {
    let replica = board.store.read_verified_binding()?.replica;
    let identity = derive_identity(ctx, board, replica, as_handle, BoardIdentityMode::Write)?;
    let pulled = pull_board_with_lock_wait(
        &board.store,
        &mut BoardStateValidator::new(),
        READ_PULL_LOCK_TIMEOUT,
    )
    .map_err(|error| review_failure(&board.alias, error))?;
    if pulled.binding.replica != replica {
        return Err(Failure::new(
            Code::ExpectationMismatch,
            "The board identity changed during refresh. Review the current request again.",
        ));
    }
    let mut warnings = Vec::new();
    if !pulled.forks.is_empty() {
        warnings.push(Failure::new(
            Code::JournalFork,
            format!(
                "Remote board {} forked {} replica segment(s). Local copies were archived.",
                board.alias,
                pulled.forks.len()
            ),
        ));
    }
    Ok((
        ReadSnapshot {
            binding: pulled.binding,
            projection: pulled.state.into_board_projection(),
            freshness: Freshness::Fresh,
            warnings,
        },
        RequestViewer {
            identity,
            output: OutputMode::Human,
            scope: None,
        },
    ))
}

fn review_failure(alias: &str, error: beadroll_sync::Error) -> Failure {
    let mut failure = Failure::from(error);
    if failure.exit_kind() == ExitKind::Interrupted {
        return failure;
    }
    failure.message = format!(
        "Could not refresh board {alias} for review ({}). {}",
        failure.code.as_str(),
        redact_urls_in_text(&failure.message),
    );
    failure.raw = None;
    let hint = failure.hint().map(redact_urls_in_text).unwrap_or_else(|| {
        format!(
            "Run `bead board sync --board {alias}` and review the current request before retrying."
        )
    });
    failure.with_hint(hint)
}

impl RequestViewer {
    pub(super) fn handle(&self) -> &str {
        self.identity.caller.handle()
    }

    pub(super) fn values(
        &self,
        projection: &BoardProjection,
        thread: &BoardThread,
        tags: &[ActionableTag],
    ) -> Vec<Value> {
        let Some(scope) = &self.scope else {
            return Vec::new();
        };
        if tags.is_empty() {
            return Vec::new();
        }
        let tokens = scope.for_thread(projection, thread, tags);
        tags.iter()
            .map(|tag| {
                Fields::new()
                    .with("event_uid", tag.event_id)
                    .with("handoff", tag.handoff.as_str())
                    .with("requester", tag.by.as_str())
                    .with("at_ms", u64_value(tag.at_ms))
                    .with("at", event_time(tag.at_ms))
                    .with("message_uid", tag.origin_msg)
                    .with("token", tokens.token(tag))
                    .into_value()
            })
            .collect()
    }

    pub(super) fn read_requests(
        &self,
        snap: &ReadSnapshot,
        thread: &BoardThread,
        detail: Option<&mut Vec<Line>>,
    ) -> Vec<Value> {
        let detail = detail.filter(|_| self.output == OutputMode::Human);
        if self.scope.is_none() && detail.is_none() {
            return Vec::new();
        }
        let actionable = snap.projection.actionable_for(thread.uid, self.handle());
        if let Some(lines) = detail {
            for tag in &actionable.tags {
                let action = match (tag.handoff, tag.origin_msg) {
                    (_, None) => "Standalone ask by",
                    (HandoffKind::Explicit, _) => "Requested by",
                    (HandoffKind::Auto, _) => "Returned by",
                };
                let mut line = Line::from(format!("  {action} ")).with(Tone::Who, &tag.by);
                if let Some(message) = tag.origin_msg {
                    let id = display_message_id(&snap.projection, &snap.binding.prefix, message);
                    line = line.with(Tone::Plain, " in ").with(Tone::Id, id);
                }
                lines.push(line.with(Tone::Dim, format!("  {}", event_time(tag.at_ms))));
            }
        }
        self.values(&snap.projection, thread, &actionable.tags)
    }
}

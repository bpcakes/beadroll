use std::ffi::OsStr;

use beadroll_core::board::{ActionableTag, BoardProjection, BoardThread, HandoffKind};
use beadroll_core::json::{Fields, Value};
use beadroll_core::time::event_time;
use beadroll_store::{BoardIdentity, BoardRequestScope};

use super::read::read_for_caller;
use super::{
    BoardContext, PullFallbackNotice, PullMode, ReadSnapshot, SelectedBoard, display_message_id,
    u64_value,
};
use crate::commands::{Failure, Line, OutputMode, Tone};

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

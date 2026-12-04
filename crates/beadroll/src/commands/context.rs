//! The workspace, actor and output mode shared by commands.

use beadroll_store::{Actor, Workspace};

/// The representation requested for command output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OutputMode {
    /// Lines for a reader, painted on a terminal.
    Human,
    /// `--json`: one JSON document on standard output, errors as JSON on standard error.
    Json,
}

/// What every command is given: the workspace, whose settings it reads, and the actor.
pub(crate) struct Context<'a> {
    pub(crate) output: OutputMode,
    pub(crate) ws: &'a Workspace,
    pub(crate) actor: &'a Actor,
}

impl<'a> Context<'a> {
    pub(crate) fn new(ws: &'a Workspace, actor: &'a Actor, output: OutputMode) -> Self {
        Self { ws, actor, output }
    }
}

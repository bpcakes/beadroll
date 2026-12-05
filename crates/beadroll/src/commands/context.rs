use beadroll_store::{Actor, Workspace};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OutputMode {
    Human,
    Json,
}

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

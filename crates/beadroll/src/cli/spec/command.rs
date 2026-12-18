#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Required {
    No,
    ByCommand,
    ByParser,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CommandId {
    Workspace(WorkspaceCommand),
    Free(FreeCommand),
    Recap,
    Schema,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkspaceCommand {
    Init,
    Import,
    Export,
    Create,
    Update,
    SetState,
    Claim,
    Release,
    Takeover,
    Reclaim,
    Claims,
    Close,
    Duplicate,
    Supersede,
    Reopen,
    Delete,
    Show,
    Context,
    List,
    Count,
    Stale,
    Landed,
    Ready,
    Blocked,
    Tree,
    Stats,
    Search,
    Dep,
    Comments,
    Conflicts,
    Resolve,
    Lint,
    Sync,
    Diff,
    Log,
    Info,
    Snapshot,
    Machines,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FreeCommand {
    Help,
    Prime,
    Onboard,
}

impl CommandId {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Workspace(WorkspaceCommand::Init) => "init",
            Self::Workspace(WorkspaceCommand::Import) => "import",
            Self::Workspace(WorkspaceCommand::Export) => "export",
            Self::Workspace(WorkspaceCommand::Create) => "create",
            Self::Workspace(WorkspaceCommand::Update) => "update",
            Self::Workspace(WorkspaceCommand::SetState) => "set-state",
            Self::Workspace(WorkspaceCommand::Claim) => "claim",
            Self::Workspace(WorkspaceCommand::Release) => "release",
            Self::Workspace(WorkspaceCommand::Takeover) => "takeover",
            Self::Workspace(WorkspaceCommand::Reclaim) => "reclaim",
            Self::Workspace(WorkspaceCommand::Claims) => "claims",
            Self::Workspace(WorkspaceCommand::Close) => "close",
            Self::Workspace(WorkspaceCommand::Duplicate) => "duplicate",
            Self::Workspace(WorkspaceCommand::Supersede) => "supersede",
            Self::Workspace(WorkspaceCommand::Reopen) => "reopen",
            Self::Workspace(WorkspaceCommand::Delete) => "delete",
            Self::Workspace(WorkspaceCommand::Show) => "show",
            Self::Workspace(WorkspaceCommand::Context) => "context",
            Self::Workspace(WorkspaceCommand::List) => "list",
            Self::Workspace(WorkspaceCommand::Count) => "count",
            Self::Workspace(WorkspaceCommand::Stale) => "stale",
            Self::Workspace(WorkspaceCommand::Landed) => "landed",
            Self::Workspace(WorkspaceCommand::Ready) => "ready",
            Self::Workspace(WorkspaceCommand::Blocked) => "blocked",
            Self::Workspace(WorkspaceCommand::Tree) => "tree",
            Self::Workspace(WorkspaceCommand::Stats) => "stats",
            Self::Workspace(WorkspaceCommand::Search) => "search",
            Self::Workspace(WorkspaceCommand::Dep) => "dep",
            Self::Workspace(WorkspaceCommand::Comments) => "comments",
            Self::Workspace(WorkspaceCommand::Conflicts) => "conflicts",
            Self::Workspace(WorkspaceCommand::Resolve) => "resolve",
            Self::Workspace(WorkspaceCommand::Lint) => "lint",
            Self::Workspace(WorkspaceCommand::Sync) => "sync",
            Self::Workspace(WorkspaceCommand::Diff) => "diff",
            Self::Workspace(WorkspaceCommand::Log) => "log",
            Self::Workspace(WorkspaceCommand::Info) => "info",
            Self::Workspace(WorkspaceCommand::Snapshot) => "snapshot",
            Self::Workspace(WorkspaceCommand::Machines) => "machines",
            Self::Free(FreeCommand::Help) => "help",
            Self::Free(FreeCommand::Prime) => "prime",
            Self::Free(FreeCommand::Onboard) => "onboard",
            Self::Recap => "recap",
            Self::Schema => "schema",
        }
    }
}

use std::ffi::OsString;

use super::CommandSpec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BareAction {
    Run,
    ShowHelp,
}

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
    Board,
    BoardSub(BoardCommand),
    Recap,
    Schema,
    #[cfg(test)]
    Test(&'static str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BoardCommand {
    Init,
    Join,
    Rebind,
    Config,
    List,
    Leave,
    Sync,
    Rekey,
    Whoami,
    Doctor,
    Onboard,
    Pending,
    Triage,
    Snooze,
    Prime,
    Inbox,
    Channels,
    Read,
    Search,
    Wait,
    Post,
    Reply,
    Ack,
    Ask,
    Escalate,
    Resolve,
    Reopen,
    Archive,
    Retract,
    Hook,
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
            Self::Board => "board",
            Self::BoardSub(BoardCommand::Init) => "init",
            Self::BoardSub(BoardCommand::Join) => "join",
            Self::BoardSub(BoardCommand::Rebind) => "rebind",
            Self::BoardSub(BoardCommand::Config) => "config",
            Self::BoardSub(BoardCommand::List) => "list",
            Self::BoardSub(BoardCommand::Leave) => "leave",
            Self::BoardSub(BoardCommand::Sync) => "sync",
            Self::BoardSub(BoardCommand::Rekey) => "rekey",
            Self::BoardSub(BoardCommand::Whoami) => "whoami",
            Self::BoardSub(BoardCommand::Doctor) => "doctor",
            Self::BoardSub(BoardCommand::Onboard) => "onboard",
            Self::BoardSub(BoardCommand::Pending) => "pending",
            Self::BoardSub(BoardCommand::Triage) => "triage",
            Self::BoardSub(BoardCommand::Snooze) => "snooze",
            Self::BoardSub(BoardCommand::Prime) => "prime",
            Self::BoardSub(BoardCommand::Inbox) => "inbox",
            Self::BoardSub(BoardCommand::Channels) => "channels",
            Self::BoardSub(BoardCommand::Read) => "read",
            Self::BoardSub(BoardCommand::Search) => "search",
            Self::BoardSub(BoardCommand::Wait) => "wait",
            Self::BoardSub(BoardCommand::Post) => "post",
            Self::BoardSub(BoardCommand::Reply) => "reply",
            Self::BoardSub(BoardCommand::Ack) => "ack",
            Self::BoardSub(BoardCommand::Ask) => "ask",
            Self::BoardSub(BoardCommand::Escalate) => "escalate",
            Self::BoardSub(BoardCommand::Resolve) => "resolve",
            Self::BoardSub(BoardCommand::Reopen) => "reopen",
            Self::BoardSub(BoardCommand::Archive) => "archive",
            Self::BoardSub(BoardCommand::Retract) => "retract",
            Self::BoardSub(BoardCommand::Hook) => "hook",
            Self::Recap => "recap",
            Self::Schema => "schema",
            #[cfg(test)]
            Self::Test(name) => name,
        }
    }
}

pub(crate) fn find_in(
    commands: &'static [CommandSpec],
    name: &str,
) -> Option<&'static CommandSpec> {
    commands.iter().find(|c| c.matches_name(name))
}

#[cfg(test)]
pub(crate) fn find(name: &str) -> Option<&'static CommandSpec> {
    find_in(&super::COMMANDS, name)
}

pub(crate) fn find_path_in(
    mut commands: &'static [CommandSpec],
    tokens: &[&str],
) -> Option<Vec<&'static CommandSpec>> {
    if tokens.is_empty() {
        return None;
    }
    let mut path = Vec::with_capacity(tokens.len());
    for &token in tokens {
        let found = find_in(commands, token)?;
        path.push(found);
        commands = found.subcommands;
    }
    Some(path)
}

fn find_form_in(
    commands: &'static [CommandSpec],
    tokens: &[&str],
) -> Option<Vec<&'static CommandSpec>> {
    let (form, command) = tokens.split_last()?;
    let path = find_path_in(commands, command)?;
    path.last()?.forms.contains(form).then_some(path)
}

pub(crate) fn join_path(path: &[&CommandSpec]) -> String {
    let mut out = String::new();
    for (index, spec) in path.iter().enumerate() {
        if index > 0 {
            out.push(' ');
        }
        out.push_str(spec.id.as_str());
    }
    out
}

pub(crate) enum TokenLookup {
    Empty,
    Found(Vec<&'static CommandSpec>),
    Unknown(Vec<u8>),
}

/// Resolve CLI command-name tokens for `bead help` and `bead schema`.
/// Accepts empty, single-token (`"list"`), space-separated single-token (`"board pending"`),
/// or multi-token (`["board", "pending"]`) queries, matching both canonical names and aliases.
pub(crate) fn resolve_command_tokens_in(
    commands: &'static [CommandSpec],
    raw: &[OsString],
) -> TokenLookup {
    use std::os::unix::ffi::OsStrExt as _;

    if raw.is_empty() || (raw.len() == 1 && raw[0].is_empty()) {
        return TokenLookup::Empty;
    }
    let mut joined_bytes = Vec::new();
    for (index, item) in raw.iter().enumerate() {
        if index > 0 {
            joined_bytes.push(b' ');
        }
        joined_bytes.extend_from_slice(item.as_bytes());
    }
    let parts: Option<Vec<&str>> = if raw.len() == 1 {
        raw[0].to_str().and_then(|text| {
            if text.contains(|c: char| c.is_whitespace() && c != ' ')
                || text.starts_with(' ')
                || text.ends_with(' ')
            {
                return None;
            }
            Some(text.split(' ').collect())
        })
    } else {
        raw.iter()
            .map(|item| item.to_str())
            .collect::<Option<Vec<&str>>>()
    };
    let Some(parts) = parts.filter(|p| !p.is_empty() && p.iter().all(|s| !s.is_empty())) else {
        return TokenLookup::Unknown(joined_bytes);
    };
    match find_path_in(commands, &parts).or_else(|| find_form_in(commands, &parts)) {
        Some(path) => TokenLookup::Found(path),
        None => TokenLookup::Unknown(joined_bytes),
    }
}

use super::layout::Block;
use super::texts;
use crate::commands::{
    BRIEF_FIELDS, CONTEXT_FIELDS, DETAIL_FIELDS, ProjectionSpec, ProjectionVariant, READY_FIELDS,
    SEARCH_FIELDS, TREE_FIELDS,
};
use args::{
    BLOCKED, BOARD_COMMANDS, CLAIM, CLOSE, COMMENTS, CONTEXT, COUNT, CREATE, DEP, DIFF, DUPLICATE,
    EXPORT, HELP, IMPORT, INIT, LANDED, LIST, LOG, MACHINES, PRIME, READY, RECAP, RECLAIM, RELEASE,
    RESOLVE, SCHEMA, SEARCH, SET_STATE, SHOW, STALE, STATS, SUPERSEDE, SYNC, TAKEOVER, TRANSITION,
    TREE, UPDATE,
};

mod arg;
mod args;
mod command;
pub(crate) use arg::{Action, ArgRole, ArgSpec, ArgValue, Nargs, Signed, flag, opt, positional};
#[cfg(test)]
pub(crate) use command::find;
pub(crate) use command::{
    BareAction, BoardCommand, CommandId, FreeCommand, Required, TokenLookup, WorkspaceCommand,
    find_in, join_path, resolve_command_tokens_in,
};

#[derive(Clone, Copy, Debug)]
pub(crate) struct CommandSpec {
    pub(crate) id: CommandId,
    pub(crate) aliases: &'static [&'static str],
    pub(crate) help: &'static str,
    pub(crate) usage: Option<&'static str>,
    json_help: Option<&'static str>,
    pub(crate) args: &'static [ArgSpec],
    pub(crate) subcommands: &'static [CommandSpec],
    pub(crate) forms: &'static [&'static str],
    pub(crate) required_groups: &'static [&'static str],
    pub(crate) bare_action: BareAction,
    pub(crate) epilog: Option<&'static [Block<'static>]>,
    pub(crate) project_target: Option<ProjectionSpec>,
}

pub(crate) const DESCRIPTION: &str = "bead: a Beads-compatible issue tracker for agent crews \
     working across worktrees and machines. `bead help` gives the overview, `bead help COMMAND` \
     one command's page.";

const fn workspace(
    id: WorkspaceCommand,
    help: &'static str,
    args: &'static [ArgSpec],
) -> CommandSpec {
    command(CommandId::Workspace(id), help, args)
}

pub(crate) const fn command(
    id: CommandId,
    help: &'static str,
    args: &'static [ArgSpec],
) -> CommandSpec {
    CommandSpec {
        id,
        aliases: &[],
        help,
        usage: None,
        json_help: None,
        args,
        subcommands: &[],
        forms: &[],
        required_groups: &[],
        bare_action: BareAction::Run,
        epilog: None,
        project_target: None,
    }
}

impl CommandSpec {
    const fn usage(mut self, text: &'static str) -> CommandSpec {
        self.usage = Some(text);
        self
    }

    pub(crate) fn global_help(&self, name: &str) -> Option<&'static str> {
        match (name, self.id) {
            ("json", _) => self.json_help,
            ("actor", CommandId::Board | CommandId::BoardSub(_)) => Some(
                "--as overrides --actor, which overrides BEAD_ACTOR. Reads normalize actor names to \
                 lowercase handles. Writes and --as require a valid lowercase handle",
            ),
            _ => None,
        }
    }

    pub(crate) const fn aliases(mut self, names: &'static [&'static str]) -> CommandSpec {
        self.aliases = names;
        self
    }

    pub(crate) const fn subcommands(mut self, children: &'static [CommandSpec]) -> CommandSpec {
        self.subcommands = children;
        self
    }

    /// First words the command reads itself, which `bead help` accepts after its name.
    const fn forms(mut self, words: &'static [&'static str]) -> CommandSpec {
        self.forms = words;
        self
    }

    pub(crate) const fn required_groups(mut self, groups: &'static [&'static str]) -> CommandSpec {
        self.required_groups = groups;
        self
    }

    pub(crate) const fn bare_action(mut self, action: BareAction) -> CommandSpec {
        self.bare_action = action;
        self
    }

    const fn json_help(mut self, text: &'static str) -> CommandSpec {
        self.json_help = Some(text);
        self
    }

    const fn epilog(mut self, text: &'static [Block<'static>]) -> CommandSpec {
        self.epilog = Some(text);
        self
    }

    const fn project_target(mut self, target: ProjectionSpec) -> CommandSpec {
        self.project_target = Some(target);
        self
    }

    pub(crate) fn matches_name(&self, name: &str) -> bool {
        self.id.as_str() == name || self.aliases.contains(&name)
    }
}

pub(crate) const COMMANDS: [CommandSpec; 44] = [
    workspace(
        WorkspaceCommand::Init,
        "create the tracker for this repository",
        INIT,
    ),
    workspace(
        WorkspaceCommand::Import,
        "import a Beads JSONL export",
        IMPORT,
    ),
    workspace(
        WorkspaceCommand::Export,
        "write Beads-compatible JSONL",
        EXPORT,
    ),
    workspace(WorkspaceCommand::Create, "create an issue", CREATE).epilog(texts::CREATE_EPILOG),
    workspace(
        WorkspaceCommand::Update,
        "change fields, labels or parent; --claim or --status in_progress claims",
        UPDATE,
    ),
    workspace(
        WorkspaceCommand::SetState,
        "set or clear an exclusive dimension label (dim=value) in one transaction",
        SET_STATE,
    ),
    workspace(
        WorkspaceCommand::Claim,
        "take ownership; it lasts until release, close or takeover",
        CLAIM,
    )
    .project_target(
        ProjectionSpec::root(DETAIL_FIELDS)
            .variants(&[ProjectionVariant::root("context", CONTEXT_FIELDS)]),
    ),
    workspace(WorkspaceCommand::Release, "give up your claim", RELEASE),
    workspace(
        WorkspaceCommand::Takeover,
        "replace the current owner after investigating; needs --reason",
        TAKEOVER,
    ),
    workspace(
        WorkspaceCommand::Reclaim,
        "return abandoned claims held by others to open in one online operation",
        RECLAIM,
    ),
    workspace(
        WorkspaceCommand::Claims,
        "who holds what, and when each owner was last active",
        &[],
    ),
    workspace(WorkspaceCommand::Close, "close issues", CLOSE),
    workspace(
        WorkspaceCommand::Duplicate,
        "link a duplicate to its canonical issue and close it",
        DUPLICATE,
    ),
    workspace(
        WorkspaceCommand::Supersede,
        "link a replacement to the old issue and close the old issue",
        SUPERSEDE,
    ),
    workspace(WorkspaceCommand::Reopen, "reopen issues", TRANSITION),
    workspace(WorkspaceCommand::Delete, "delete issues", TRANSITION),
    workspace(
        WorkspaceCommand::Show,
        "full detail for one or more issues",
        SHOW,
    )
    .project_target(ProjectionSpec::root(DETAIL_FIELDS)),
    workspace(
        WorkspaceCommand::Context,
        "one-shot briefing: issue, ancestors, predecessors, dependents, git",
        CONTEXT,
    )
    .project_target(ProjectionSpec::root(CONTEXT_FIELDS)),
    workspace(
        WorkspaceCommand::List,
        "list issues (open ones by default)",
        LIST,
    )
    .project_target(ProjectionSpec::array_key("issues", BRIEF_FIELDS)),
    workspace(
        WorkspaceCommand::Count,
        "count issues matching list filters, optionally grouped by field",
        COUNT,
    )
    .epilog(texts::COUNT_EPILOG),
    workspace(
        WorkspaceCommand::Stale,
        "list open and in_progress issues by last update, oldest first",
        STALE,
    ),
    workspace(
        WorkspaceCommand::Landed,
        "report open and in_progress issues referenced by merged commits",
        LANDED,
    )
    .epilog(texts::LANDED_EPILOG),
    workspace(
        WorkspaceCommand::Ready,
        "open issues with nothing blocking them",
        READY,
    )
    .project_target(ProjectionSpec::root(READY_FIELDS)),
    workspace(
        WorkspaceCommand::Blocked,
        "issues waiting on something (or --bottlenecks)",
        BLOCKED,
    ),
    workspace(
        WorkspaceCommand::Tree,
        "top-down parent-child hierarchy with progress",
        TREE,
    )
    .project_target(ProjectionSpec::array_key("nodes", TREE_FIELDS)),
    workspace(
        WorkspaceCommand::Stats,
        "tracker or subtree counts, priorities and health",
        STATS,
    ),
    workspace(
        WorkspaceCommand::Search,
        "text search over ids, titles, bodies and comments",
        SEARCH,
    )
    .project_target(ProjectionSpec::root(SEARCH_FIELDS)),
    workspace(
        WorkspaceCommand::Dep,
        "dependencies between issues: add, remove, list, tree, cycles",
        DEP,
    )
    .forms(&["add", "remove", "rm", "list", "tree", "cycles"])
    .epilog(texts::DEP_EPILOG),
    workspace(
        WorkspaceCommand::Comments,
        "read an issue's comments, or `comments add ID TEXT` to record one",
        COMMENTS,
    )
    .forms(&["add", "list"])
    .epilog(texts::COMMENTS_EPILOG),
    workspace(
        WorkspaceCommand::Conflicts,
        "list unresolved concurrent field conflicts",
        &[],
    ),
    workspace(
        WorkspaceCommand::Resolve,
        "settle a concurrent field conflict",
        RESOLVE,
    ),
    workspace(
        WorkspaceCommand::Lint,
        "check acceptance criteria, dimension labels, and duplicate external references",
        &[],
    ),
    workspace(
        WorkspaceCommand::Sync,
        "exchange the journal with other machines through the coordination ref",
        SYNC,
    ),
    workspace(
        WorkspaceCommand::Diff,
        "events and touched issues since a causal cursor",
        DIFF,
    ),
    workspace(
        WorkspaceCommand::Log,
        "who did what: time, machine, actor (its name, else agent and thread), operation",
        LOG,
    ),
    workspace(
        WorkspaceCommand::Info,
        "where the tracker lives and who you are",
        &[],
    ),
    workspace(
        WorkspaceCommand::Snapshot,
        "the whole tracker at once, for programs: info, the journal's frontier, every issue in full",
        &[],
    ),
    workspace(
        WorkspaceCommand::Machines,
        "machines seen in the journal",
        MACHINES,
    ),
    command(
        CommandId::Recap,
        "new activity across every local tracker",
        RECAP,
    )
    .epilog(texts::RECAP_EPILOG),
    command(
        CommandId::Board,
        "cross-repo discussion board for humans and agents",
        &[],
    )
    .bare_action(BareAction::ShowHelp)
    .subcommands(&BOARD_COMMANDS)
    .json_help(
        "write JSON with errors on stderr, except for NDJSON with board wait --stream and \
         agent notices with board hook",
    ),
    command(
        CommandId::Free(FreeCommand::Help),
        "this overview, or `help COMMAND` for one command's usage",
        HELP,
    ),
    command(
        CommandId::Free(FreeCommand::Prime),
        "the workflow and live standing an agent should load at session start",
        PRIME,
    ),
    command(
        CommandId::Free(FreeCommand::Onboard),
        "a snippet for CLAUDE.md / AGENTS.md",
        &[],
    ),
    command(
        CommandId::Schema,
        "machine-readable CLI commands, flags, and error codes",
        SCHEMA,
    ),
];

#[cfg(test)]
mod tests;

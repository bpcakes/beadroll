use super::layout::Block;
use super::texts;
use args::{
    BLOCKED, CLAIM, CLOSE, COMMENTS, CONTEXT, CREATE, DEP, DIFF, EXPORT, HELP, IMPORT, INIT, LIST,
    LOG, MACHINES, PRIME, READY, RECAP, RELEASE, RESOLVE, SCHEMA, SEARCH, SHOW, STATS, SYNC,
    TAKEOVER, TRANSITION, TREE, UPDATE,
};

mod args;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Nargs {
    Zero,
    One,
    Optional,
    ZeroOrMore,
    OneOrMore,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Store,
    StoreTrue,
    Append,
    Once,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Text,
    Int,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Signed {
    Always,
    Given,
    Never,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ArgSpec {
    pub(crate) flags: &'static [&'static str],
    pub(crate) aliases: &'static [&'static str],
    pub(crate) dest: &'static str,
    pub(crate) metavar: Option<&'static str>,
    pub(crate) nargs: Nargs,
    pub(crate) action: Action,
    pub(crate) kind: Kind,
    pub(crate) default: Option<&'static str>,
    pub(crate) help: Option<&'static str>,
    pub(crate) exclusive: bool,
    pub(crate) scope_with: Option<&'static str>,
    pub(crate) signed: Signed,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct CommandSpec {
    pub(crate) name: &'static str,
    pub(crate) help: &'static str,
    pub(crate) args: &'static [ArgSpec],
    pub(crate) scope: Scope,
    pub(crate) epilog: Option<&'static [Block]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scope {
    Workspace,
    Free,
    Home,
}

const fn opt(flags: &'static [&'static str], dest: &'static str) -> ArgSpec {
    ArgSpec {
        flags,
        aliases: &[],
        dest,
        metavar: None,
        nargs: Nargs::One,
        action: Action::Store,
        kind: Kind::Text,
        default: None,
        help: None,
        exclusive: false,
        scope_with: None,
        signed: Signed::Always,
    }
}

const fn flag(flags: &'static [&'static str], dest: &'static str) -> ArgSpec {
    ArgSpec {
        nargs: Nargs::Zero,
        action: Action::StoreTrue,
        ..opt(flags, dest)
    }
}

const fn positional(dest: &'static str, nargs: Nargs) -> ArgSpec {
    ArgSpec {
        nargs,
        ..opt(&[], dest)
    }
}

impl ArgSpec {
    const fn aliases(mut self, names: &'static [&'static str]) -> ArgSpec {
        self.aliases = names;
        self
    }

    const fn help(mut self, text: &'static str) -> ArgSpec {
        self.help = Some(text);
        self
    }

    const fn metavar(mut self, name: &'static str) -> ArgSpec {
        self.metavar = Some(name);
        self
    }

    const fn append(mut self) -> ArgSpec {
        self.action = Action::Append;
        self
    }

    const fn once(mut self) -> ArgSpec {
        self.action = Action::Once;
        self
    }

    const fn int(mut self, default: Option<&'static str>) -> ArgSpec {
        self.kind = Kind::Int;
        self.default = default;
        self
    }

    const fn exclusive(mut self) -> ArgSpec {
        self.exclusive = true;
        self
    }

    const fn scope_with(mut self, flag: &'static str) -> ArgSpec {
        self.scope_with = Some(flag);
        self
    }

    const fn signed_when_given(mut self) -> ArgSpec {
        self.signed = Signed::Given;
        self
    }

    const fn unsigned(mut self) -> ArgSpec {
        self.signed = Signed::Never;
        self
    }

    pub(crate) fn is_positional(&self) -> bool {
        self.flags.is_empty()
    }
}

pub(crate) const DESCRIPTION: &str = "bead: a Beads-compatible issue tracker for agent crews \
     working across worktrees and machines. `bead help` gives the overview, `bead help COMMAND` \
     one command's page.";

const fn command(name: &'static str, help: &'static str, args: &'static [ArgSpec]) -> CommandSpec {
    CommandSpec {
        name,
        help,
        args,
        scope: Scope::Workspace,
        epilog: None,
    }
}

const fn free(name: &'static str, help: &'static str, args: &'static [ArgSpec]) -> CommandSpec {
    CommandSpec {
        scope: Scope::Free,
        ..command(name, help, args)
    }
}

const fn home(name: &'static str, help: &'static str, args: &'static [ArgSpec]) -> CommandSpec {
    CommandSpec {
        scope: Scope::Home,
        ..command(name, help, args)
    }
}

impl CommandSpec {
    const fn epilog(mut self, text: &'static [Block]) -> CommandSpec {
        self.epilog = Some(text);
        self
    }
}

pub(crate) const COMMANDS: [CommandSpec; 35] = [
    command("init", "create the tracker for this repository", INIT),
    command("import", "import a Beads JSONL export", IMPORT),
    command("export", "write Beads-compatible JSONL", EXPORT),
    command("create", "create an issue", CREATE).epilog(texts::CREATE_EPILOG),
    command(
        "update",
        "change fields, labels or parent; --claim or --status in_progress claims",
        UPDATE,
    ),
    command(
        "claim",
        "take ownership; it lasts until release, close or takeover",
        CLAIM,
    ),
    command("release", "give up your claim", RELEASE),
    command(
        "takeover",
        "replace the current owner after investigating; needs --reason",
        TAKEOVER,
    ),
    command(
        "claims",
        "who holds what, and when each owner was last active",
        &[],
    ),
    command("close", "close issues", CLOSE),
    command("reopen", "reopen issues", TRANSITION),
    command("delete", "delete issues", TRANSITION),
    command("show", "full detail for one or more issues", SHOW),
    command(
        "context",
        "one-shot briefing: issue, ancestors, predecessors, dependents, git",
        CONTEXT,
    ),
    command("list", "list issues (open ones by default)", LIST),
    command("ready", "open issues with nothing blocking them", READY),
    command(
        "blocked",
        "issues waiting on something (or --bottlenecks)",
        BLOCKED,
    ),
    command(
        "tree",
        "top-down parent-child hierarchy with progress",
        TREE,
    ),
    command(
        "stats",
        "tracker or subtree counts, priorities and health",
        STATS,
    ),
    command(
        "search",
        "text search over ids, titles, bodies and comments",
        SEARCH,
    ),
    command(
        "dep",
        "dependencies between issues: add, remove, list, tree, cycles",
        DEP,
    )
    .epilog(texts::DEP_EPILOG),
    command(
        "comments",
        "read an issue's comments, or `comments add ID TEXT` to record one",
        COMMENTS,
    )
    .epilog(texts::COMMENTS_EPILOG),
    command(
        "conflicts",
        "list unresolved concurrent field conflicts",
        &[],
    ),
    command("resolve", "settle a concurrent field conflict", RESOLVE),
    command("lint", "open work items without acceptance criteria", &[]),
    command(
        "sync",
        "exchange the journal with other machines through the coordination ref",
        SYNC,
    ),
    command(
        "diff",
        "events and touched issues since a causal cursor",
        DIFF,
    ),
    command(
        "log",
        "who did what: time, machine, actor (its name, else agent and thread), operation",
        LOG,
    ),
    command("info", "where the tracker lives and who you are", &[]),
    command("machines", "machines seen in the journal", MACHINES),
    home("recap", "new activity across every local tracker", RECAP).epilog(texts::RECAP_EPILOG),
    free(
        "help",
        "this overview, or `help COMMAND` for one command's usage",
        HELP,
    ),
    free(
        "prime",
        "the workflow and live standing an agent should load at session start",
        PRIME,
    ),
    free("onboard", "a snippet for CLAUDE.md / AGENTS.md", &[]),
    free(
        "schema",
        "machine-readable CLI commands, flags, and error codes",
        SCHEMA,
    ),
];

pub(crate) fn find(name: &str) -> Option<&'static CommandSpec> {
    COMMANDS.iter().find(|c| c.name == name)
}

#[cfg(test)]
mod tests;

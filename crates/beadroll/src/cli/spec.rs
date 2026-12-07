use super::layout::Block;
use super::texts;
use args::{
    CLAIM, CLOSE, COMMENTS, CREATE, DEP, EXPORT, HELP, IMPORT, INIT, LIST, LOG, MACHINES, READY,
    RECAP, RELEASE, SEARCH, SHOW, SYNC, TAKEOVER, TRANSITION, UPDATE,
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

pub(crate) const COMMANDS: [CommandSpec; 29] = [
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
    command("list", "list issues (open ones by default)", LIST),
    command("ready", "open issues with nothing blocking them", READY),
    command("blocked", "issues waiting on something", &[]),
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
    command("lint", "open work items without acceptance criteria", &[]),
    command(
        "sync",
        "exchange the journal with other machines through the coordination ref",
        SYNC,
    ),
    command(
        "log",
        "who did what: time, machine, actor (its name, else agent and thread), operation",
        LOG,
    ),
    command("info", "where the tracker lives and who you are", &[]),
    command(
        "snapshot",
        "the whole tracker at once, for programs: info, the journal's frontier, every issue in full",
        &[],
    ),
    command("machines", "machines seen in the journal", MACHINES),
    home("recap", "new activity across every local tracker", RECAP).epilog(texts::RECAP_EPILOG),
    free(
        "help",
        "this overview, or `help COMMAND` for one command's usage",
        HELP,
    ),
    free(
        "prime",
        "the workflow an agent should load at the start of a session",
        &[],
    ),
    free("onboard", "a snippet for CLAUDE.md / AGENTS.md", &[]),
];

pub(crate) fn find(name: &str) -> Option<&'static CommandSpec> {
    COMMANDS.iter().find(|c| c.name == name)
}

#[cfg(test)]
mod tests;

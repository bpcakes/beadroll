use beadroll_core::code::{Code, ErrorGroup};

use super::layout::{BLANK, Block, Row, lay_out, lay_out_lines, row};
use crate::commands::Line;

pub(crate) const BOARD_OVERVIEW: &[Block<'static>] = &[
    Block::Rows(&[
        row(
            "Catch up",
            "pending",
            "threads awaiting your response (alias: queue)",
        ),
        row("", "triage", "review and answer requests interactively"),
        row(
            "",
            "snooze ID",
            "defer locally with --for 1h (alias: defer)",
        ),
        row(
            "",
            "inbox [--peek]",
            "show unread items (--peek keeps them unread)",
        ),
        row("", "channels   read [TARGET]   wait [TARGET]", ""),
        row(
            "",
            "search [TEXT]",
            "find messages or links to an issue or PR",
        ),
        row("Discuss", "post CHANNEL TEXT   reply THREAD_ID TEXT", ""),
        row("", "ack THREAD_ID", "acknowledge a routine request"),
        row("", "ask THREAD_ID HANDLE...   escalate THREAD_ID", ""),
        row("Manage", "resolve   reopen   archive   retract", ""),
        row("Boards", "list   sync   whoami   config   doctor", ""),
        row(
            "Set up",
            "init REMOTE   join REMOTE   leave ALIAS   rebind   rekey",
            "",
        ),
        row("Agents", "prime   onboard   hook", ""),
        BLANK,
        row("Examples", "bead board inbox --peek", ""),
        row("", "bead board read general", ""),
        row(
            "",
            "bead board post general \"Ship today?\" --as alice --ask sam",
            "",
        ),
    ]),
    Block::Text("Run bead board COMMAND --help for arguments and options."),
];

pub(crate) const OVERVIEW: &[Block<'static>] = &[
    Block::Text("Usage: bead [--json] [--actor NAME] [--color WHEN] COMMAND [ARGS...]"),
    Block::Text(
        "bead: a Beads-compatible issue tracker for agent crews working across worktrees and \
         machines. State lives outside the checkout, sync goes through a git ref, and a claim is \
         exclusive once the remote accepts it. Every event records machine, agent, thread, \
         branch and commit.",
    ),
    Block::Rows(COMMANDS),
];

const COMMANDS: &[Row<'static>] = &[
    row(
        "Find work",
        "ready [ID]",
        "unblocked open issues nobody holds; --sort leverage, ID: subtree",
    ),
    row(
        "",
        "list [-s STATUS] [-a]",
        "issues (open ones by default); --parent, --subtree, --mine, -l, -t, -p",
    ),
    row(
        "",
        "count [--by FIELD]",
        "count issues matching list filters",
    ),
    row(
        "",
        "show ID...   context ID",
        "full detail, or full causal bundle (ancestors, blockers, dependents)",
    ),
    row(
        "",
        "tree [ID]   stats [ID]   search TEXT   blocked [--bottlenecks]",
        "",
    ),
    row("", "dep tree ID   dep cycles   conflicts   resolve ID", ""),
    row(
        "",
        "stale --days N",
        "open or in progress and inactive for at least N days",
    ),
    row(
        "",
        "landed [--since DATE]",
        "open issues referenced by merged commits",
    ),
    row(
        "Do work",
        "claim ID...",
        "take ownership (or: update ID --status in_progress)",
    ),
    row(
        "",
        "claim --next [ID]",
        "take the first unmerged ready issue and print it in full; ID: only its subtree",
    ),
    row("", "comments add ID TEXT", "record progress and decisions"),
    row(
        "",
        "update ID [--title T] [--notes N] [--add-label L] [--parent P] [--status S]",
        "",
    ),
    row(
        "",
        "set-state ID DIM=VALUE [-r REASON]",
        "set or clear an exclusive dimension label (dim:value)",
    ),
    row(
        "",
        "close ID [-r REASON]",
        "finish: ends your claim and publishes at once",
    ),
    row("", "duplicate ID --of CANON   supersede OLD --with NEW", ""),
    row(
        "",
        "release ID   takeover ID -r REASON   reopen ID   delete ID [-r REASON]",
        "",
    ),
    row(
        "Shape work",
        "create TITLE [-t TYPE] [-p 0-4] [--parent P] [--deps blocks:ID] [-l LABEL]",
        "",
    ),
    row("", "create TITLE --external-ref KEY --if-absent", ""),
    row(
        "",
        "dep add A B [--type blocks|parent-child]   dep remove A B   lint",
        "",
    ),
    row(
        "Coordinate",
        "sync",
        "exchange journals with the other machines",
    ),
    row("", "claims", "who holds what, on which branch, since when"),
    row(
        "",
        "reclaim [ID...] -r REASON",
        "return abandoned claims to open, preview with --dry-run",
    ),
    row(
        "",
        "diff --since CURSOR",
        "changes since a prior cursor from prime, sync or diff",
    ),
    row("", "log ID [-v]   info   snapshot   machines", ""),
    row("", "recap", "new activity across every local tracker"),
    row(
        "",
        "board [COMMAND]",
        "cross-repo discussion board for humans and agents",
    ),
    row(
        "Agents",
        "prime [--sync] [--compact]",
        "live briefing and workflow to load at the start of a session",
    ),
    row(
        "",
        "schema [COMMAND]",
        "machine-readable CLI commands, flags and error codes (--json)",
    ),
    row("", "onboard", "a snippet for CLAUDE.md / AGENTS.md"),
    row(
        "Data",
        "init [--prefix P] [--tracked] [--import FILE]   import FILE   export [-o FILE]",
        "",
    ),
    BLANK,
    row(
        "Flags",
        "--json",
        "anywhere, for machine output; errors are {\"error\":{\"code\",\"message\",\"retryable\",\"hint\"}} on stderr",
    ),
    row("", "--actor NAME", "to name yourself"),
    row(
        "",
        "--color WHEN",
        "auto (the default: on a terminal, unless NO_COLOR), always or never",
    ),
    row(
        "",
        "--offline",
        "record locally only; a claim made so is provisional",
    ),
    row(
        "",
        "--by-uid",
        "resolve every issue argument by UID rather than key",
    ),
    row("", "--", "ends options"),
    row(
        "Help",
        "help COMMAND",
        "one command's page, as bead COMMAND --help shows it",
    ),
    row("", "--version", "this bead's version"),
];

pub(crate) const PRIME_TITLE: &str = "beadroll workflow: read once per session, then act.";

pub(crate) fn prime_text() -> String {
    with_prime_blocks(|blocks| lay_out(blocks, None))
}

pub(crate) fn prime_lines(width: Option<usize>) -> Vec<Line> {
    with_prime_blocks(|blocks| lay_out_lines(blocks, width))
}

fn with_prime_blocks<T>(render: impl FnOnce(&[Block<'_>]) -> T) -> T {
    let abouts = prime_error_abouts();
    let error_rows: Vec<Row<'_>> = ErrorGroup::ALL
        .iter()
        .enumerate()
        .map(|(index, group)| {
            row(
                if index == 0 { "Errors" } else { "" },
                group.label(),
                &abouts[index],
            )
        })
        .collect();
    let blocks = [
        Block::Rows(STEPS),
        Block::Rows(RULES),
        Block::Rows(&error_rows),
    ];
    render(&blocks)
}

fn prime_error_abouts() -> [String; ErrorGroup::ALL.len()] {
    let specs: Vec<_> = Code::ALL.into_iter().map(Code::spec).collect();
    ErrorGroup::ALL.map(|group| {
        let mut members: Vec<_> = specs
            .iter()
            .filter(|spec| spec.group == group)
            .copied()
            .collect();
        members.sort_by_key(|spec| (spec.prime_order, spec.code.as_str()));
        let names: Vec<&str> = members.iter().map(|spec| spec.code.as_str()).collect();
        format!("{}: {}", names.join(", "), group.guidance())
    })
}

const STEPS: &[Row<'static>] = &[
    row(
        "1. Find work",
        "bead ready [ID] --sort leverage --json",
        "unblocked issues ranked by critical-path impact",
    ),
    row(
        "",
        "bead context ID --json",
        "issue + ancestors, closed blockers, dependents, active siblings",
    ),
    row(
        "",
        "bead tree [ID]   bead stats [ID]   bead claims",
        "hierarchy, health counts, and who holds what",
    ),
    row(
        "2. Take it",
        "bead claim --next [ID] [--sort leverage] [--context]",
        "claim the first unmerged ready issue as the remote has it now and print it in full",
    ),
    row(
        "",
        "bead claim ID",
        "exclusive once the remote accepts it; ALREADY_CLAIMED: pick another",
    ),
    row(
        "3. Work",
        "bead comments add ID \"...\"",
        "progress and decisions, for the next session and other agents",
    ),
    row(
        "",
        "bead update ID --notes \"...\" | --add-label L | --parent P",
        "",
    ),
    row(
        "",
        "bead create \"title\" --parent ID -t task",
        "split off follow-ups",
    ),
    row(
        "4. Finish",
        "bead close ID -r \"what was done\"",
        "ends your claim, publishes at once, and reports what it unblocked",
    ),
    row(
        "",
        "bead release ID -r \"why\"",
        "hand it back unfinished with a note",
    ),
    row(
        "",
        "bead sync   bead diff --since CURSOR",
        "catch up or inspect only what changed since your last check",
    ),
];

const RULES: &[Row<'static>] = &[
    row(
        "Rules",
        "",
        "Ownership belongs to your agent thread; a new session is a new owner. Continue your own \
         earlier work with bead takeover ID -r \"same task, new session\". Never --force or take \
         over someone else's work without a reason you have verified.",
    ),
    row(
        "",
        "",
        "Inspect concurrent conflicts with bead conflicts and settle them with bead resolve ID. \
         --offline claims are provisional, never exclusive.",
    ),
    row(
        "",
        "",
        "Use --json for machine output; errors include structured code, message, and recovery \
         hints (details/retryable/hint). Run bead schema --json for full machine schemas.",
    ),
];

pub(crate) const ONBOARD: &str = r#"## Work tracking (bead)

This repository tracks its work with `bead` (beadroll): one tracker shared by every worktree,
clone and machine of this repository, stored outside the working tree, never on a code branch.

- Start every session with `bead prime` and follow it. It prints the current workflow, who you
  are and what you hold; it is the source of truth, not this file.
- Find work with `bead ready`, claim an issue before working on it, record progress and decisions
  with `bead comments add`, split follow-ups with `bead create "title" --parent ID`, and close with
  `bead close ID -r "what was done"`. Every write is published at once; when a command says
  "not yet published" (`--offline`, or the remote did not answer), run `bead sync` before you stop.
- A claim belongs to your agent thread and lasts until release, close or takeover. A new session
  continues its own earlier work with `bead takeover ID -r "same task, new session"`; never take
  over someone else's work without a reason you have verified.
- Add `--json` for machine-readable output. Errors are structured; `bead prime` lists the codes
  and what to do about each.
- If a `.beads/` directory is still here, it is history: do not edit it or run `br`/`bd` in this
  repository. `bead export` writes Beads JSONL when another tool needs it.

<!-- Project specifics go here: the issue prefix and the epics to start from, what "done" means
     (tests, docs, merged where), and the branch or PR conventions a close reason should name. -->
"#;

pub(crate) const COUNT_EPILOG: &[Block<'static>] = &[
    Block::Text(
        "Counts every matching issue once, with no page limit. By default, list and count \
         skip deferred, closed and deleted issues. Use --all to include them.",
    ),
    Block::Text(
        "--by adds groups in key order. Priorities use P0 through P4. Each issue counts \
         toward every label it has, so label counts can add up to more than the total.",
    ),
    Block::Text(
        "With --json the result has count and, with --by, a groups array of {key, count} \
         objects. Missing labels or assignees come first as (unlabeled) or (unassigned), \
         with a null key in JSON.",
    ),
];

pub(crate) const LANDED_EPILOG: &[Block<'static>] = &[Block::Text(
    "Checks full keys in the last 2,000 first-parent commit messages on the default branch. \
     Uses local Git history only. Verify each issue's acceptance criteria before closing it. \
     This command never closes issues.",
)];

pub(crate) const CREATE_EPILOG: &[Block<'static>] = &[
    Block::Text("A new issue is an open task at priority 2 unless -s, -t or -p say otherwise."),
    Block::Text(
        "--if-absent checks the local tracker for an exact external reference match. It returns \
         the smallest live ID without writing. After syncing, use bead lint to find duplicates.",
    ),
    Block::Text(
        "--deps names the issues the new one depends on. ISSUE (or blocks:ISSUE) keeps it from \
         being ready until ISSUE is done: closed or deleted. Another type, such as \
         related:ISSUE or discovered-from:ISSUE, records a link that blocks nothing.",
    ),
];

pub(crate) const RECAP_EPILOG: &[Block<'static>] = &[
    Block::Text(
        "It reads every tracker under BEAD_HOME, from any directory, without git or the network: \
         sync a repository first to see the latest from its other machines.",
    ),
    Block::Text(
        "It shows what is new since a recap last marked activity seen: the first time, the last \
         24 hours, and for a tracker first seen later, what came since that recap. Output to a \
         terminal marks what it showed as seen; a pipe, a file or --json only shows it, unless \
         --advance.",
    ),
    Block::Rows(&[
        row(
            "--format:",
            "events",
            "one line per event, as log prints it, with its issue's title",
        ),
        row(
            "",
            "issues",
            "one line per issue: its status, what happened, who wrote last and when",
        ),
        row(
            "",
            "full",
            "every event with its summary, machine, agent, thread, branch and commit",
        ),
    ]),
    Block::Text("--json always lists every event in full."),
];

pub(crate) const DEP_EPILOG: &[Block<'static>] = &[
    Block::Rows(&[
        row(
            "forms:",
            "dep add A B",
            "A depends on B; --type TYPE, blocks by default",
        ),
        row(
            "",
            "dep remove A B",
            "take that back; with --type, only that type",
        ),
        row(
            "",
            "dep [list] A",
            "what A depends on, and what depends on A",
        ),
        row(
            "",
            "dep tree A",
            "what A depends on, what that depends on, and so on",
        ),
        row(
            "",
            "dep cycles",
            "dependency cycles; --blocking-only: blocks only",
        ),
    ]),
    Block::Text(
        "types: blocks keeps A from being ready until B is done (closed or deleted); \
         parent-child makes A a child of B: what holds B holds A, and an epic B waits for A; any \
         other word, such as related, records a link that blocks nothing.",
    ),
];

pub(crate) const COMMENTS_EPILOG: &[Block<'static>] = &[Block::Rows(&[
    row("forms:", "comments [list] ISSUE", "its comments"),
    row(
        "",
        "comments add ISSUE TEXT ...",
        "record one; or its text from -m or -f",
    ),
])];

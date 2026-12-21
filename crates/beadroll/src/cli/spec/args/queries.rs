use super::super::{ArgSpec, Nargs, flag, opt, positional};
use super::{
    BY_UID, EXCLUDE_LABEL, FIELDS, IDS, INCLUDE_EXCLUDED, LABEL_ANY, MAX_PRIORITY, OFFLINE_LOCAL,
    REMOTE_COORDINATED, SORT, UNCONTESTED,
};
use crate::commands::{CountBy, Layout};

const fn filters(limit: Option<&'static str>, limit_help: &'static str) -> [ArgSpec; 5] {
    [
        opt(&["-t", "--type"], "type")
            .append()
            .help("only these types (repeat it or use commas)"),
        opt(&["-l", "--label"], "label").append().help(
            "only issues matching all these labels (repeat it or use commas; * and ? wildcards)",
        ),
        opt(&["-p", "--priority"], "priority").help("only this priority, 0 to 4"),
        opt(&["--assignee"], "assignee").help("only issues assigned to ASSIGNEE"),
        opt(&["--limit"], "limit")
            .int(limit)
            .metavar("N")
            .help(limit_help),
    ]
}

const LIST_FILTERS: [ArgSpec; 5] =
    filters(Some("50"), "at most N issues (default 50; 0 lists all)");
const READY_FILTERS: [ArgSpec; 5] = filters(
    None,
    "at most N issues (default 50, or all with --json; 0 lists all)",
);
const SEARCH_FILTERS: [ArgSpec; 5] = filters(Some("0"), "at most N issues (default: all)");

pub(in super::super) const SHOW: &[ArgSpec] = &[
    IDS,
    opt(&["--last-comments"], "last_comments")
        .non_negative_int(None)
        .exclusive_group("comments")
        .metavar("N")
        .help("keep only the last N comments")
        .presentation(),
    flag(&["--no-comments"], "no_comments")
        .exclusive_group("comments")
        .help("omit comments")
        .presentation(),
    FIELDS,
    BY_UID,
];

macro_rules! list_args {
    ($($extra:expr),* $(,)?) => {
        &[
            opt(&["-s", "--status"], "status")
                .append()
                .help("only these statuses (repeat it or use commas); all: any"),
            flag(&["-a", "--all"], "all").help("every status, closed and deleted included"),
            flag(&["--deferred"], "deferred").help("deferred issues too"),
            opt(&["--title-contains"], "title_contains")
                .metavar("TEXT")
                .help("only titles containing TEXT, in any case"),
            opt(&["--id"], "id")
                .append()
                .issue_ref()
                .help("only these ids (repeat it or use commas)"),
            opt(&["--parent"], "parent")
                .once()
                .issue_ref()
                .metavar("ID")
                .help("only ID's direct children"),
            opt(&["--subtree"], "subtree")
                .once()
                .issue_ref()
                .metavar("ID")
                .help("only ID and its subtree"),
            flag(&["--mine"], "mine")
                .exclusive_group("claim_filter")
                .help("only issues you currently hold"),
            flag(&["--unclaimed"], "unclaimed")
                .exclusive_group("claim_filter")
                .help("only issues nobody holds"),
            flag(&["--conflicted"], "conflicted").help("only issues with unresolved field conflicts"),
            LIST_FILTERS[0],
            LIST_FILTERS[1],
            LABEL_ANY,
            EXCLUDE_LABEL,
            LIST_FILTERS[2],
            MAX_PRIORITY,
            LIST_FILTERS[3],
            $($extra,)*
            BY_UID,
        ]
    };
}

pub(in super::super) const LIST: &[ArgSpec] = list_args!(
    LIST_FILTERS[4],
    opt(&["--offset"], "offset")
        .non_negative_int(Some("0"))
        .metavar("N")
        .help("skip the first N matching issues"),
    SORT,
    FIELDS,
);

pub(in super::super) const COUNT: &[ArgSpec] = list_args!(
    opt(&["--by"], "by")
        .once()
        .no_hyphen_values()
        .choices(&CountBy::NAMES)
        .metavar("FIELD")
        .help("group by status, label, type, priority or assignee"),
);

pub(in super::super) const LANDED: &[ArgSpec] = &[
    opt(&["--since"], "since")
        .metavar("DATE")
        .help("only commits at or after this ISO date or timestamp (UTC by default)"),
    opt(&["--limit"], "limit")
        .non_negative_int(Some("0"))
        .metavar("N")
        .help("show at most N matching issues (default 0 shows all)"),
    flag(&["--match-short"], "match_short").help(
        "also match short IDs before a hyphen in the last path segment of merged branch names",
    ),
];

pub(in super::super) const READY: &[ArgSpec] = &[
    positional("root", Nargs::Optional)
        .issue_ref()
        .metavar("ID")
        .help("only issues in ID's subtree: its children, theirs, and so on")
        .exclusive_group("scope"),
    opt(&["--epic"], "epic")
        .once()
        .issue_ref()
        .metavar("ID")
        .help("the same as ID, as in br")
        .exclusive_group("scope"),
    opt(&["--parent"], "parent")
        .once()
        .issue_ref()
        .metavar("ID")
        .help("only ID's direct children")
        .exclusive_group("scope"),
    READY_FILTERS[0],
    READY_FILTERS[1],
    LABEL_ANY,
    EXCLUDE_LABEL,
    READY_FILTERS[2],
    MAX_PRIORITY,
    READY_FILTERS[3],
    READY_FILTERS[4],
    SORT,
    UNCONTESTED,
    INCLUDE_EXCLUDED,
    FIELDS,
    BY_UID,
];

pub(in super::super) const BLOCKED: &[ArgSpec] = &[
    positional("root", Nargs::Optional)
        .issue_ref()
        .metavar("ID")
        .help("only ID and its subtree"),
    flag(&["--bottlenecks"], "bottlenecks")
        .help("rank open blockers by how many issues they hold up"),
    BY_UID,
];

pub(in super::super) const SEARCH: &[ArgSpec] = &[
    positional("query", Nargs::One)
        .metavar("TEXT")
        .help("text to find, in any case"),
    flag(&["-a", "--all"], "all").help("closed and deleted issues too"),
    opt(&["-s", "--status"], "status")
        .append()
        .help("only these statuses (repeat it or use commas)"),
    SEARCH_FILTERS[0],
    SEARCH_FILTERS[1],
    LABEL_ANY,
    EXCLUDE_LABEL,
    SEARCH_FILTERS[2],
    MAX_PRIORITY,
    SEARCH_FILTERS[3],
    SEARCH_FILTERS[4],
    opt(&["--epic"], "epic")
        .once()
        .issue_ref()
        .metavar("ID")
        .help("only ID and its subtree"),
    opt(&["--parent"], "parent")
        .once()
        .issue_ref()
        .metavar("ID")
        .help("only ID's direct children"),
    flag(&["--snippets"], "snippets")
        .help("print matching text excerpts under each hit")
        .presentation(),
    FIELDS,
    BY_UID,
];

pub(in super::super) const DEP: &[ArgSpec] = &[
    positional("words", Nargs::ZeroOrMore)
        .metavar("ARGS")
        .help("a form and its issues (below)"),
    opt(&["--type"], "type").help("the dependency's type, for add and remove (below)"),
    flag(&["--blocking-only"], "blocking_only")
        .aliases(&["b"])
        .help("cycles: blocks dependencies only"),
    BY_UID,
    OFFLINE_LOCAL,
];

pub(in super::super) const COMMENTS: &[ArgSpec] = &[
    positional("words", Nargs::ZeroOrMore)
        .metavar("ARGS")
        .help("[list] ISSUE or add ISSUE TEXT ... (below)"),
    opt(&["-m", "--message"], "message")
        .metavar("TEXT")
        .help("the comment's text"),
    opt(&["-f", "--file"], "file")
        .help("the comment's text, read from FILE (- for standard input)"),
    opt(&["--author"], "author").help("the author recorded, when it is not you"),
    BY_UID,
    OFFLINE_LOCAL,
];

pub(in super::super) const SYNC: &[ArgSpec] = &[
    opt(&["--remote"], "remote").help("coordination remote (name or URL) for this sync"),
    opt(&["--expect-remote"], "expect_remote")
        .metavar("URL")
        .help("sync only if the coordination remote matches this URL or `bead snapshot` remote_id"),
    opt(&["--expect-ref"], "expect_ref")
        .metavar("REF")
        .help("sync only if the coordination ref is this one, as `bead info` prints it"),
];

pub(in super::super) const LOG: &[ArgSpec] = &[
    positional("key", Nargs::Optional)
        .issue_ref()
        .metavar("ID")
        .help("only this issue's events"),
    opt(&["--limit"], "limit")
        .int(Some("30"))
        .metavar("N")
        .help("the last N events (default 30; 0: all; -N: all but the first N)"),
    flag(&["-v", "--verbose"], "verbose")
        .help("show change summaries and commit hashes")
        .presentation(),
    opt(&["--since"], "since")
        .metavar("WHEN")
        .help("only events at/after an ISO timestamp, or after a cursor (v1:...)"),
    opt(&["--by"], "by")
        .metavar("ACTOR")
        .help("only events by this actor, agent, thread or machine"),
    opt(&["--op"], "op")
        .append()
        .metavar("OP")
        .help("only these operations (repeat or use commas)"),
    BY_UID,
];

pub(in super::super) const TREE: &[ArgSpec] = &[
    positional("root", Nargs::Optional)
        .issue_ref()
        .metavar("ID")
        .help("root issue to expand (default: all top-level issues)"),
    flag(&["-a", "--all"], "all").help("include closed and deleted issues"),
    opt(&["--depth"], "depth")
        .non_negative_int(None)
        .metavar("N")
        .help("maximum depth beneath each root"),
    FIELDS,
    BY_UID,
];

pub(in super::super) const STATS: &[ArgSpec] = &[
    positional("root", Nargs::Optional)
        .issue_ref()
        .metavar("ID")
        .help("limit counts to ID and its subtree"),
    BY_UID,
];

pub(in super::super) const CONTEXT: &[ArgSpec] = &[
    positional("id", Nargs::One)
        .issue_ref()
        .metavar("ID")
        .help("the issue to gather context for"),
    flag(&["--no-git"], "no_git")
        .help("omit local git branch and commit history")
        .presentation(),
    FIELDS,
    BY_UID,
];

pub(in super::super) const DIFF: &[ArgSpec] = &[
    opt(&["--since"], "since")
        .metavar("CURSOR")
        .help("cursor returned by prime, sync, or an earlier diff"),
    opt(&["--epic"], "epic")
        .once()
        .issue_ref()
        .metavar("ID")
        .help("only events touching ID or its subtree"),
    flag(&["--sync"], "sync").help("sync with the remote before computing the diff"),
    REMOTE_COORDINATED,
    opt(&["--limit"], "limit")
        .non_negative_int(None)
        .metavar("N")
        .help("at most N events (0: all; default: all with --since, 20 without)"),
    BY_UID,
];

pub(in super::super) const PRIME: &[ArgSpec] = &[
    flag(&["--sync"], "sync").help("sync with the remote before summarizing standing"),
    REMOTE_COORDINATED,
    flag(&["--compact"], "compact")
        .help("print live standing only, omitting the static reference")
        .presentation(),
    INCLUDE_EXCLUDED,
];

pub(in super::super) const SCHEMA: &[ArgSpec] = &[positional("command_name", Nargs::ZeroOrMore)
    .metavar("COMMAND")
    .help("inspect one command instead of the full CLI")];

pub(in super::super) const MACHINES: &[ArgSpec] = &[opt(&["--name"], "name")
    .metavar("ID=ALIAS")
    .help("give a machine a local display name")];

pub(in super::super) const RECAP: &[ArgSpec] = &[
    opt(&["--format"], "format")
        .choices(&Layout::NAMES)
        .default_text("events")
        .metavar("FORMAT")
        .help("events (the default), issues or full: how the activity is laid out")
        .presentation(),
    flag(&["--all"], "all").help("every event, seen or not"),
    flag(&["--advance"], "advance")
        .exclusive_group("advance_mode")
        .help("mark what it shows as seen even when the output is not a terminal"),
    flag(&["--no-advance"], "no_advance")
        .exclusive_group("advance_mode")
        .help("mark nothing as seen, even on a terminal"),
];

pub(in super::super) const HELP: &[ArgSpec] = &[positional("command_name", Nargs::ZeroOrMore)
    .metavar("COMMAND")
    .help("the command to explain")];

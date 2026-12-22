mod board;
mod queries;

use beadroll_core::event::{ESTIMATE_MAX, ESTIMATE_MIN};
use beadroll_core::query::SortOrder;

use super::{ArgSpec, Nargs, flag, opt, positional};
pub(super) use board::BOARD_COMMANDS;
pub(super) use queries::{
    BLOCKED, COMMENTS, CONTEXT, COUNT, DEP, DIFF, HELP, LANDED, LIST, LOG, MACHINES, PRIME, READY,
    RECAP, SCHEMA, SEARCH, SHOW, STATS, SYNC, TREE,
};

const OFFLINE_LOCAL: ArgSpec = flag(&["--offline"], "offline")
    .help("record locally only; the next sync or online command publishes it");
const OFFLINE_COORDINATED: ArgSpec = flag(&["--offline"], "offline")
    .help("do not contact the remote; a claim made this way is provisional");
const OFFLINE_REFUSED: ArgSpec =
    flag(&["--offline"], "offline").help("refused: a takeover is only ever coordinated online");
const REMOTE_COORDINATED: ArgSpec =
    opt(&["--remote"], "remote").help("coordination remote (name or URL) for this call");
const IDS: ArgSpec = positional("ids", Nargs::OneOrMore)
    .issue_ref()
    .metavar("ID")
    .help("issue ids, in full or without the prefix");
const BY_UID: ArgSpec = flag(&["--by-uid"], "by_uid")
    .help("resolve every issue argument by UID rather than key")
    .signed_when_given();
const REASON: ArgSpec = opt(&["-r", "--reason"], "reason");
const EXPECT_OWNER: ArgSpec = opt(&["--expect-owner"], "expect_owner")
    .once()
    .metavar("OWNER")
    .signed_when_given()
    .help("require this exact confirmed owner from `bead claims` on every target");
const FIELDS: ArgSpec = opt(&["--fields"], "fields")
    .append()
    .field_list()
    .metavar("FIELDS")
    .help("keep only these JSON fields (repeat or use commas)")
    .presentation();
const SORT: ArgSpec = opt(&["--sort"], "sort")
    .choices(&SortOrder::NAMES)
    .metavar("ORDER")
    .help("priority (default), leverage, epic-finish, or recent");
const MAX_PRIORITY: ArgSpec = opt(&["--max-priority"], "max_priority")
    .metavar("P")
    .help("at most this priority (0 is highest; 2 means P0-P2)");
const LABEL_ANY: ArgSpec = opt(&["--label-any"], "label_any")
    .append()
    .metavar("LABEL")
    .help("only issues matching any of these labels (repeat or use commas; * and ? wildcards)");
const EXCLUDE_LABEL: ArgSpec = opt(&["--exclude-label"], "exclude_label")
    .append()
    .metavar("LABEL")
    .help("skip issues matching any of these labels (repeat or use commas; * and ? wildcards)");
const INCLUDE_EXCLUDED: ArgSpec = flag(&["--include-excluded"], "include_excluded")
    .help("include ready issues excluded by .beadroll.json ready_exclude_labels");
const UNCONTESTED: ArgSpec = flag(&["--uncontested"], "uncontested")
    .help("skip epics where someone else holds an open issue");

macro_rules! content_args {
    ($subject:expr, $title:expr, $($extra:expr),* $(,)?) => {
        &[
            $subject,
            $title,
            opt(&["-d", "--description"], "description").help("the body"),
            opt(&["--description-file"], "description_file")
                .metavar("FILE")
                .help("the body, read from FILE (- for standard input)"),
            opt(
                &["--acceptance-criteria", "--acceptance"],
                "acceptance_criteria",
            )
            .metavar("TEXT")
            .help("what done means (`bead lint` lists work without it)"),
            opt(&["--notes"], "notes").help("working notes"),
            opt(&["--design"], "design").help("design notes"),
            opt(&["-p", "--priority"], "priority").help("0 (most urgent) to 4"),
            opt(&["-t", "--type"], "type")
                .help("task, bug, feature, epic, chore, or a word of your own"),
            opt(&["--status", "-s"], "status")
                .help("open, blocked, deferred or closed; in_progress is reached by claiming"),
            opt(&["--assignee"], "assignee").help("who it is assigned to"),
            opt(&["--estimate"], "estimate")
                .int_range(None, Some(ESTIMATE_MIN), Some(ESTIMATE_MAX))
                .metavar("MINUTES")
                .help("estimated minutes"),
            opt(&["--external-ref"], "external_ref").help("a reference elsewhere: gh-12, a URL"),
            opt(&["--parent"], "parent")
                .issue_ref()
                .help("the issue it is a child of"),
            $($extra,)*
        ]
    };
}

pub(super) const INIT: &[ArgSpec] = &[
    opt(&["--prefix"], "prefix").help("the issue id prefix (default: from the repository's name)"),
    opt(&["--import"], "import_path")
        .metavar("BEADS_JSONL")
        .help("a Beads JSONL export to import (- for standard input)"),
    flag(&["--tracked"], "tracked")
        .help("write .beadroll.json naming this tracker, to commit: only for a remote other than origin, or \"where\": false"),
    opt(&["--remote"], "remote").help("coordination remote (name or URL) if it is not origin"),
    OFFLINE_LOCAL,
    DRY_RUN,
];

pub(super) const IMPORT: &[ArgSpec] = &[
    positional("path", Nargs::One)
        .metavar("FILE")
        .help("a Beads JSONL export (- for standard input)"),
    OFFLINE_LOCAL,
    DRY_RUN,
];

const DRY_RUN: ArgSpec = flag(&["--dry-run"], "dry_run")
    .help("say what the import would do and import nothing, asking no remote");

pub(super) const EXPORT: &[ArgSpec] = &[opt(&["-o", "--output"], "output")
    .metavar("FILE")
    .help("write to FILE instead of standard output")];

pub(super) const CREATE: &[ArgSpec] = content_args!(
    positional("title_pos", Nargs::Optional)
        .metavar("TITLE")
        .help("the issue's title"),
    opt(&["--title"], "title").help("the title, given as an option instead"),
    opt(&["-l", "--labels", "--label"], "labels")
        .append()
        .metavar("LABEL")
        .help("a label (repeat it or use commas)"),
    opt(&["--deps"], "deps")
        .append()
        .metavar("[TYPE:]ISSUE")
        .help("issues it depends on, comma-separated (below)"),
    flag(&["--if-absent"], "if_absent")
        .requires("external_ref")
        .help("return a live issue with the same --external-ref if one exists locally"),
    flag(&["--silent"], "silent")
        .help("print only the issue id")
        .presentation(),
    BY_UID,
    OFFLINE_LOCAL,
);

pub(super) const UPDATE: &[ArgSpec] = content_args!(
    IDS,
    opt(&["--title"], "title").help("the new title"),
    flag(&["--claim"], "claim").help("claim it too: the claim and the edits land together"),
    flag(&["--force"], "force").help("change the status of an issue someone else has claimed"),
    opt(&["--add-label", "--label"], "add_label")
        .append()
        .metavar("LABEL")
        .help("a label to add (repeat it or use commas)"),
    opt(&["--remove-label"], "remove_label")
        .append()
        .metavar("LABEL")
        .help("a label to remove (repeat it or use commas)"),
    opt(&["--set-labels"], "set_labels")
        .metavar("LABELS")
        .help("replace every label with these, comma-separated"),
    BY_UID,
    OFFLINE_COORDINATED,
    REMOTE_COORDINATED,
);

pub(super) const SET_STATE: &[ArgSpec] = &[
    positional("id", Nargs::One)
        .issue_ref()
        .metavar("ID")
        .help("the issue to update"),
    positional("state", Nargs::One)
        .metavar("DIM=VALUE")
        .help("exclusive dimension label to set (dim:value), or DIM= to clear"),
    REASON.help("record a comment explaining the state change"),
    BY_UID,
    OFFLINE_LOCAL,
];

const CLAIM_IDS: ArgSpec = positional("ids", Nargs::OneOrMore)
    .issue_ref()
    .metavar("ID")
    .help("issue ids, in full or without the prefix; with --next, one at most: only its subtree")
    .scope_with("next");

pub(super) const CLAIM: &[ArgSpec] = &[
    CLAIM_IDS,
    flag(&["--next"], "next")
        .help("claim the first unmerged issue `bead ready [ID]` would list, judged on what the remote has now, and print it in full")
        .signed_when_given(),
    opt(&["-t", "--type"], "type")
        .append()
        .requires("next")
        .help("with --next: only these types (repeat it or use commas)")
        .signed_when_given(),
    opt(&["-l", "--label"], "label")
        .append()
        .requires("next")
        .help("with --next: only issues matching all these labels (repeat it or use commas; * and ? wildcards)")
        .signed_when_given(),
    LABEL_ANY.requires("next").signed_when_given(),
    EXCLUDE_LABEL.requires("next").signed_when_given(),
    opt(&["-p", "--priority"], "priority")
        .requires("next")
        .help("with --next: only this priority, 0 to 4")
        .signed_when_given(),
    MAX_PRIORITY.requires("next").signed_when_given(),
    opt(&["--assignee"], "assignee")
        .requires("next")
        .help("with --next: only issues assigned to ASSIGNEE")
        .signed_when_given(),
    opt(&["--parent"], "parent")
        .once()
        .issue_ref()
        .requires("next")
        .metavar("ID")
        .help("with --next: only ID's direct children")
        .signed_when_given(),
    SORT.requires("next").signed_when_given(),
    UNCONTESTED.requires("next").signed_when_given(),
    INCLUDE_EXCLUDED.requires("next").signed_when_given(),
    flag(&["--context"], "context")
        .help("return the full context bundle (ancestors, predecessors, dependents, git)")
        .presentation(),
    FIELDS,
    BY_UID,
    OFFLINE_COORDINATED,
    REMOTE_COORDINATED,
];

pub(super) const RELEASE: &[ArgSpec] = &[
    IDS,
    REASON.help("why, for whoever takes it next"),
    BY_UID,
    OFFLINE_COORDINATED,
    REMOTE_COORDINATED,
];

pub(super) const TAKEOVER: &[ArgSpec] = &[
    IDS,
    REASON
        .required_by_command()
        .help("required: why, and what you checked first"),
    EXPECT_OWNER,
    BY_UID,
    OFFLINE_REFUSED,
    REMOTE_COORDINATED,
];

pub(super) const RECLAIM: &[ArgSpec] = &[
    positional("ids", Nargs::ZeroOrMore)
        .issue_ref()
        .metavar("ID")
        .help("apply to these IDs unless --dry-run is given. Without IDs, give a filter"),
    flag(&["--landed"], "landed").help("match work landed in the local default branch history"),
    flag(&["--not-local"], "not_local")
        .help("match branches or commits missing locally (either Git filter may match)"),
    opt(&["--idle"], "idle")
        .no_hyphen_values()
        .once()
        .metavar("DURATION")
        .help("also require owner inactivity of at least this long (e.g. 30m, 12h, 7d)"),
    REASON
        .required_by_command()
        .no_hyphen_values()
        .help("required even for previews. Explain why the claim is abandoned"),
    EXPECT_OWNER.no_hyphen_values(),
    flag(&["--apply"], "apply")
        .exclusive_group("action")
        .help("apply the selection, required when using filters without IDs"),
    flag(&["--dry-run"], "dry_run")
        .exclusive_group("action")
        .help("preview without publishing (default without IDs)"),
    BY_UID,
    flag(&["--offline"], "offline").help("refused, including for previews"),
    REMOTE_COORDINATED.no_hyphen_values(),
];

pub(super) const STALE: &[ArgSpec] = &[opt(&["--days"], "days")
    .required_by_command()
    .non_negative_int(None)
    .metavar("N")
    .help("required minimum number of full days since the last update")];

macro_rules! transition_args {
    ($subject:expr, $owner:expr $(, $extra:expr)* $(,)?) => {
        &[
            $subject,
            REASON.help("recorded with it: what was done, or why"),
            $($extra,)*
            flag(&["--force"], "force").help("act on an issue someone else has claimed"),
            $owner,
            BY_UID,
            OFFLINE_COORDINATED,
            REMOTE_COORDINATED,
        ]
    };
}

pub(super) const TRANSITION: &[ArgSpec] = transition_args!(IDS, EXPECT_OWNER);

pub(super) const CLOSE: &[ArgSpec] = transition_args!(
    IDS,
    EXPECT_OWNER,
    flag(&["--recursive"], "recursive")
        .help("close everything beneath each ID too, children first"),
);

const CLOSING: ArgSpec = positional("id", Nargs::One)
    .issue_ref()
    .metavar("ID")
    .help("the issue to close");

const CLOSING_OWNER: ArgSpec =
    EXPECT_OWNER.help("require this confirmed owner on the issue being closed");

pub(super) const DUPLICATE: &[ArgSpec] = transition_args!(
    CLOSING,
    CLOSING_OWNER,
    opt(&["--of"], "of")
        .issue_ref()
        .required_by_parser()
        .once()
        .no_hyphen_values()
        .metavar("CANON")
        .help("the canonical issue that ID duplicates"),
);

pub(super) const SUPERSEDE: &[ArgSpec] = transition_args!(
    CLOSING.metavar("OLD"),
    CLOSING_OWNER,
    opt(&["--with"], "with")
        .issue_ref()
        .required_by_parser()
        .once()
        .no_hyphen_values()
        .metavar("NEW")
        .help("the replacement issue that supersedes OLD"),
);

pub(super) const RESOLVE: &[ArgSpec] = &[
    positional("id", Nargs::One)
        .issue_ref()
        .metavar("ID")
        .help("the conflicted issue to settle"),
    opt(&["--field"], "field")
        .metavar("FIELD")
        .help("which disputed field to settle (optional when only one is disputed)"),
    opt(&["--take"], "take")
        .exclusive_group("resolution")
        .metavar("EVENT")
        .help("adopt the value from this conflicting event id (or unique prefix)"),
    opt(&["--value"], "value")
        .exclusive_group("resolution")
        .metavar("VALUE")
        .help("settle the field to an explicit value"),
    REASON.help("close or reopen reason when settling status"),
    flag(&["--force"], "force").help("settle status even if someone else holds the claim"),
    BY_UID,
    OFFLINE_LOCAL,
    REMOTE_COORDINATED,
];

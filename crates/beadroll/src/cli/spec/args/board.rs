mod search;
mod write;

use super::super::{
    ArgSpec, BoardCommand, CommandId, CommandSpec, Nargs, command, flag, positional,
};
use super::FIELDS;
use crate::commands::board::fields;
use write::{
    BOARD_ACK, BOARD_ASK, BOARD_ESCALATE, BOARD_POST, BOARD_REPLY, BOARD_RETRACT, BOARD_SNOOZE,
    BOARD_STATUS_TRANSITION,
};

const OBJECT_FORMATS: &[&str] = &["sha1", "sha256"];
const BOARD_AGENTS: &[&str] = &["claude", "codex", "cursor", "antigravity"];

const fn opt(flags: &'static [&'static str], dest: &'static str) -> ArgSpec {
    super::super::opt(flags, dest).no_hyphen_values()
}

pub(super) const BOARD_OPT: ArgSpec = opt(&["--board"], "board")
    .metavar("ALIAS")
    .help("board alias (overrides BEAD_BOARD and default)");
const BOARD_OPT_MULTI: ArgSpec = BOARD_OPT.exclusive_group("board_select");
const ALL_BOARDS_FLAG: ArgSpec = flag(&["--all-boards"], "all_boards")
    .exclusive_group("board_select")
    .help("query across all joined boards");
pub(super) const AS_OPT: ArgSpec = opt(&["--as"], "as_handle")
    .metavar("HANDLE")
    .help("use this lowercase handle instead of --actor or BEAD_ACTOR");
const LOCAL_FLAG: ArgSpec =
    flag(&["--local"], "local").help("read local cached state without contacting the remote");
const FORCE_FLAG: ArgSpec = flag(&["--force"], "force")
    .help("override safety checks (reconciliation, unpublished segments, or artifacts)");

const fn remote_argument(dest: &'static str) -> ArgSpec {
    positional(dest, Nargs::One)
        .metavar("REMOTE")
        .exclusive_group("remote_source")
        .help("Git remote URL or local repository path")
}

const fn remote_option(dest: &'static str) -> ArgSpec {
    opt(&["--remote"], dest)
        .metavar("URL")
        .once()
        .exclusive_group("remote_source")
        .help("supply the URL or path in place of REMOTE")
}

const ALIAS_OPT: ArgSpec = opt(&["--alias"], "alias")
    .metavar("ALIAS")
    .help("local alias for this board (default: derived from remote name)");
const REF_OPT: ArgSpec = opt(&["--ref"], "ref_name")
    .metavar("REF")
    .default_text(beadroll_core::board::DEFAULT_BOARD_REF)
    .help("Git ref storing the board journal");
const HANDLE_OPT: ArgSpec = opt(&["--handle"], "handle")
    .metavar("HANDLE")
    .help("per-board default handle for human writes");
const SSH_OPT: ArgSpec = opt(&["--ssh-command"], "ssh_command")
    .metavar("CMD")
    .help("custom GIT_SSH_COMMAND pinned for this board");
const DEFAULT_FLAG: ArgSpec = flag(&["--default"], "default").help("make this board the default");

// Keep the remote schema key on each command's original spelling.
const BOARD_INIT: &[ArgSpec] = &[
    remote_argument("remote_arg"),
    remote_option("remote"),
    ALIAS_OPT,
    opt(&["--prefix"], "prefix")
        .metavar("PREFIX")
        .default_text(beadroll_core::board::DEFAULT_BOARD_PREFIX)
        .help("thread short-id prefix"),
    REF_OPT,
    opt(&["--object-format"], "object_format")
        .choices(OBJECT_FORMATS)
        .metavar("FORMAT")
        .help("Git object format when initializing an empty remote (sha1 or sha256)"),
    HANDLE_OPT,
    SSH_OPT,
    DEFAULT_FLAG,
];

const BOARD_JOIN: &[ArgSpec] = &[
    remote_argument("remote"),
    remote_option("remote_opt"),
    ALIAS_OPT,
    REF_OPT,
    HANDLE_OPT,
    SSH_OPT,
    DEFAULT_FLAG,
    FORCE_FLAG,
];

const BOARD_REBIND: &[ArgSpec] = &[
    positional("alias", Nargs::One)
        .metavar("ALIAS")
        .help("joined board alias to rebind"),
    positional("new_remote", Nargs::One)
        .metavar("NEW_REMOTE")
        .help("new Git remote URL or local repository path"),
    opt(&["--ssh-command"], "ssh_command")
        .metavar("CMD")
        .exclusive_group("ssh_change")
        .help("set custom GIT_SSH_COMMAND on the rebound board"),
    flag(&["--clear-ssh-command"], "clear_ssh_command")
        .exclusive_group("ssh_change")
        .help("clear pinned GIT_SSH_COMMAND on the rebound board"),
    FORCE_FLAG,
];

const BOARD_CONFIG: &[ArgSpec] = &[
    opt(&["--handle"], "handle")
        .metavar("HANDLE")
        .exclusive_group("handle_change")
        .help("set machine default handle (or per-board handle with --board)"),
    flag(&["--clear-handle"], "clear_handle")
        .exclusive_group("handle_change")
        .help("clear machine default handle (or per-board handle with --board)"),
    opt(&["--default"], "default")
        .metavar("ALIAS")
        .exclusive_group("default_change")
        .help("set the default board alias"),
    flag(&["--clear-default"], "clear_default")
        .exclusive_group("default_change")
        .help("clear the default board alias"),
    opt(&["--ssh-command"], "ssh_command")
        .metavar("CMD")
        .exclusive_group("ssh_change")
        .help("set pinned GIT_SSH_COMMAND for the selected board"),
    flag(&["--clear-ssh-command"], "clear_ssh_command")
        .exclusive_group("ssh_change")
        .help("clear pinned GIT_SSH_COMMAND for the selected board"),
    BOARD_OPT,
];

const BOARD_LIST: &[ArgSpec] = &[
    flag(&["-a", "--all"], "all").help("include retained unjoined board stores"),
    FIELDS.help("keep only these JSON fields per board or retained store (repeat or use commas)"),
];

const BOARD_LEAVE: &[ArgSpec] = &[
    positional("alias", Nargs::One)
        .metavar("ALIAS")
        .exclusive_group("leave_target")
        .help("joined board alias to leave"),
    opt(&["--store"], "store")
        .metavar("HASH")
        .exclusive_group("leave_target")
        .requires("forget")
        .help("retained store id or directory name to remove (requires --forget)"),
    flag(&["--forget"], "forget").help("delete the local board store after checking publication"),
    flag(&["--force"], "force")
        .requires("forget")
        .help("delete even if unpublished segments or recovery artifacts exist"),
];

const BOARD_SYNC: &[ArgSpec] = &[
    BOARD_OPT_MULTI,
    ALL_BOARDS_FLAG.help("sync every joined board and report failures after trying each one"),
];

const BOARD_REKEY: &[ArgSpec] = &[BOARD_OPT, FORCE_FLAG];

const BOARD_WHOAMI: &[ArgSpec] = &[BOARD_OPT, AS_OPT];

const BOARD_DOCTOR: &[ArgSpec] = &[
    BOARD_OPT_MULTI,
    ALL_BOARDS_FLAG.help("check every joined board and summarize overall health"),
];

const BOARD_ONBOARD: &[ArgSpec] = &[opt(&["--agent"], "agent")
    .choices(BOARD_AGENTS)
    .metavar("AGENT")
    .help("print setup snippet for one agent harness (claude, codex, cursor, or antigravity)")];

const BOARD_HOOK: &[ArgSpec] = &[
    positional("agent", Nargs::One)
        .choices(BOARD_AGENTS)
        .metavar("AGENT")
        .help("agent harness invoking the hook (claude, codex, cursor, or antigravity)"),
    BOARD_OPT,
    opt(&["--timeout"], "timeout")
        .metavar("DURATION")
        .default_text("8s")
        .help("total wall-clock budget up to 24h (e.g. 500ms, 8s, 1m30s)"),
];

const CHANNEL_FILTER: ArgSpec = opt(&["--channel"], "channel")
    .once()
    .metavar("CH")
    .help("filter by exact channel path");
const PENDING_KIND: ArgSpec = opt(&["--kind"], "kind")
    .append()
    .metavar("KIND")
    .help("filter pending threads by kind (repeat or use commas)");

const BOARD_TRIAGE: &[ArgSpec] = &[
    BOARD_OPT_MULTI,
    ALL_BOARDS_FLAG,
    AS_OPT,
    CHANNEL_FILTER,
    PENDING_KIND,
    LOCAL_FLAG.help("review cached requests without contacting the remote or posting replies"),
];

const BOARD_PENDING: &[ArgSpec] = &[
    BOARD_OPT_MULTI,
    ALL_BOARDS_FLAG,
    AS_OPT,
    CHANNEL_FILTER,
    PENDING_KIND,
    flag(&["--snoozed"], "snoozed")
        .help("show only your locally snoozed requests and when they wake"),
    FIELDS.help("keep JSON fields per item (repeat or use commas). Select requests for handoffs, source message UIDs and review tokens"),
    LOCAL_FLAG,
];

const BOARD_PRIME: &[ArgSpec] = &[BOARD_OPT, AS_OPT, LOCAL_FLAG];

const BOARD_INBOX: &[ArgSpec] = &[
    BOARD_OPT_MULTI,
    ALL_BOARDS_FLAG,
    AS_OPT,
    opt(&["--limit"], "limit")
        .non_negative_int(Some("30"))
        .metavar("N")
        .help(
            "maximum unread items to deliver (0 for unlimited; 32 KiB body budget still applies)",
        ),
    flag(&["--peek"], "peek").help("show unread items without advancing your inbox cursor"),
    FIELDS
        .requires("peek")
        .help("keep only these JSON fields per item (requires --peek, repeat or use commas)"),
    LOCAL_FLAG,
];

const BOARD_CHANNELS: &[ArgSpec] = &[
    BOARD_OPT,
    flag(&["-a", "--all"], "all")
        .help("include channels with only resolved, archived, or retracted threads"),
    FIELDS.help("keep only these JSON fields per channel (repeat or use commas)"),
    LOCAL_FLAG,
];

const BOARD_READ: &[ArgSpec] = &[
    flag(&["--resolve-links"], "resolve_links").help(
        "check issue UUIDs in this checkout only if the workspace matches (never fetch links)",
    ),
    positional("target", Nargs::Optional)
        .metavar("TARGET")
        .exclusive_group("read_target")
        .help("channel path or thread id"),
    opt(&["--channel"], "channel")
        .metavar("CH")
        .exclusive_group("read_target")
        .help("read threads in this channel"),
    opt(&["--thread"], "thread")
        .metavar("ID")
        .exclusive_group("read_target")
        .help("read one thread by short id or UUID"),
    BOARD_OPT,
    AS_OPT
        .help("highlight requests awaiting this lowercase handle and include awaiting_you and requests in JSON"),
    opt(&["--kind"], "kind")
        .append()
        .metavar("KIND")
        .help("filter threads by kind (repeat or use commas)"),
    FIELDS.help(
        "keep JSON fields per thread summary or on the selected thread (repeat or use commas). \
         Select messages to include the full message objects",
    ),
    flag(&["-a", "--all"], "all").help("include resolved, archived, and retracted-root threads"),
    opt(&["--limit"], "limit")
        .non_negative_int(None)
        .metavar("N")
        .help(
            "show the newest N threads (default 20) or the first N messages in a thread, \
             oldest first (default unlimited). Use 0 for unlimited",
        ),
    LOCAL_FLAG,
];

const BOARD_WAIT: &[ArgSpec] = &[
    positional("target", Nargs::Optional)
        .metavar("TARGET")
        .exclusive_group("wait_target")
        .help("channel or thread ID to watch. With --all-boards, use a channel or pass --channel for ID-like names"),
    opt(&["--channel"], "channel")
        .metavar("CH")
        .exclusive_group("wait_target")
        .help("watch threads in this channel"),
    opt(&["--thread"], "thread")
        .metavar("ID")
        .exclusive_group("wait_target")
        .help("watch one thread by short id or UUID"),
    flag(&["--inbox"], "inbox")
        .exclusive_group("wait_target")
        .help("watch unread inbox items (and thread invalidations with --stream)"),
    BOARD_OPT_MULTI,
    ALL_BOARDS_FLAG,
    AS_OPT,
    opt(&["--after"], "after")
        .metavar("MSG_ID")
        .help("start after this message ID on a single thread (concurrent replies still match)"),
    LOCAL_FLAG,
    opt(&["--timeout"], "timeout")
        .metavar("DURATION")
        .default_text("30m")
        .help("total wait time (e.g. 500ms, 1m30s, or inf). Expiry exits 1 with TIMEOUT, even after streaming events"),
    opt(&["--interval"], "interval")
        .metavar("DURATION")
        .default_text("15s")
        .help("polling interval (e.g. 15s, 2s, 200ms)"),
    flag(&["--stream"], "stream").help(
        "stream matching events and thread invalidations as NDJSON on stdout. Warnings and errors use JSON on stderr even without --json",
    ),
    opt(&["--cursor-file"], "cursor_file")
        .metavar("PATH")
        .help("persist private watch cursor at PATH (must be outside BEAD_HOME)"),
];

const fn sub(id: BoardCommand, help: &'static str, args: &'static [ArgSpec]) -> CommandSpec {
    command(CommandId::BoardSub(id), help, args)
}

pub(in crate::cli::spec) const BOARD_COMMANDS: [CommandSpec; 30] = [
    sub(
        BoardCommand::Init,
        "initialize a new board on a Git remote",
        BOARD_INIT,
    )
    .required_groups(&["remote_source"]),
    sub(
        BoardCommand::Join,
        "join an existing board on a Git remote",
        BOARD_JOIN,
    )
    .required_groups(&["remote_source"]),
    sub(
        BoardCommand::Rebind,
        "rebind a joined board to a new remote URL or SSH command",
        BOARD_REBIND,
    ),
    sub(
        BoardCommand::Config,
        "inspect or update board handles, default alias, or SSH command",
        BOARD_CONFIG,
    )
    .epilog(&[crate::cli::layout::Block::Text(
        "BEAD_BOARD selects the board for SSH settings. Handle changes are machine-wide unless \
         you pass --board ALIAS. When BEAD_BOARD is set, pass --board to update both together.",
    )]),
    sub(
        BoardCommand::List,
        "list joined boards (and retained stores with --all)",
        BOARD_LIST,
    )
    .project_target(fields::LIST),
    sub(
        BoardCommand::Leave,
        "unregister a board alias or forget a local board store",
        BOARD_LEAVE,
    )
    .required_groups(&["leave_target"]),
    sub(
        BoardCommand::Sync,
        "exchange board events with the bound remote",
        BOARD_SYNC,
    ),
    sub(
        BoardCommand::Rekey,
        "mint a fresh board store replica identity to recover from a fork",
        BOARD_REKEY,
    ),
    sub(
        BoardCommand::Whoami,
        "show your resolved board handle, caller key, and ownership mode",
        BOARD_WHOAMI,
    ),
    sub(
        BoardCommand::Doctor,
        "diagnose board store health, clock skew, and detached SSH configuration",
        BOARD_DOCTOR,
    )
    .epilog(&[crate::cli::layout::Block::Text(
        "Completed reports exit 0 even if unhealthy. Check the verdict or the JSON healthy field.",
    )]),
    sub(
        BoardCommand::Onboard,
        "print hands-off board setup snippets and sandbox hints for coding agents",
        BOARD_ONBOARD,
    ),
    sub(
        BoardCommand::Pending,
        "list threads currently awaiting your response",
        BOARD_PENDING,
    )
    .project_target(fields::PENDING)
    .aliases(&["queue"]),
    sub(
        BoardCommand::Triage,
        "review pending requests in full and confirm replies in a terminal",
        BOARD_TRIAGE,
    )
    .json_help("use bead board pending --json and bead board read --thread ID --json for scripts")
    .epilog(&[crate::cli::layout::Block::Text(
        "Choose a numbered option, type reply or use ack for a routine request. Only an explicit yes sends a public reply. Type snooze 30m to refresh the request and save a local reminder. Use thread, skip, refresh or quit to navigate. --local is read-only. Your inbox stays unread.",
    )]),
    sub(
        BoardCommand::Snooze,
        "defer a pending thread on this machine without answering it or marking it read",
        BOARD_SNOOZE,
    )
    .aliases(&["defer"])
    .usage("bead board snooze [OPTIONS] <THREAD_ID> <--for <DURATION>|--clear>")
    .required_groups(&["snooze_action"])
    .epilog(&[crate::cli::layout::Block::Text(
        "Uses local board state. A new request or a change of kind wakes the thread early. Review reminders with bead board pending --snoozed.",
    )]),
    sub(
        BoardCommand::Prime,
        "board workflow, no-secrets reminder, and local standing counts",
        BOARD_PRIME,
    ),
    sub(
        BoardCommand::Inbox,
        "deliver unread board items in causal-prefix order",
        BOARD_INBOX,
    )
    .project_target(fields::INBOX),
    sub(
        BoardCommand::Channels,
        "list channels on the board",
        BOARD_CHANNELS,
    )
    .project_target(fields::CHANNELS),
    sub(
        BoardCommand::Read,
        "read threads in a channel or all messages in a thread",
        BOARD_READ,
    )
    .project_target(fields::READ),
    sub(
        BoardCommand::Search,
        "find visible messages by text, a linked issue or a pull request",
        search::BOARD_SEARCH,
    )
    .project_target(fields::SEARCH)
    .epilog(&[crate::cli::layout::Block::Text(
        "Give TEXT, one exact link filter, or both. Results include local writes. Sync before \
         sharing IDs because rekey can replace unpublished IDs. Linked trackers and PRs are never fetched.",
    )]),
    sub(
        BoardCommand::Wait,
        "wait for or stream board messages and thread state changes",
        BOARD_WAIT,
    )
    .json_help(
        "write one JSON document for the first batch, or one NDJSON record per event with --stream. Errors go to stderr",
    ),
    sub(
        BoardCommand::Post,
        "open a thread in a channel and print only the thread ID unless --json is given",
        BOARD_POST,
    )
    .usage("bead board post [OPTIONS] <CHANNEL> <TEXT|--file <FILE>>")
    .required_groups(&["body_source"]),
    sub(
        BoardCommand::Reply,
        "reply to a thread and print only the reply ID unless --json is given",
        BOARD_REPLY,
    )
    .usage("bead board reply [OPTIONS] <THREAD_ID> <TEXT|--file <FILE>|--choose <KEY>>")
    .required_groups(&["body_source"]),
    sub(
        BoardCommand::Ack,
        "reply with “Acknowledged.” to one routine pending request after a fresh pull",
        BOARD_ACK,
    )
    .epilog(&[crate::cli::layout::Block::Text(
        "A receipt leaves the thread open and does not advance your inbox cursor. It cannot grant \
         approval. Ambiguous requests, decisions, approvals and questions with options require a \
         separate reply. Reopen a resolved or archived thread to acknowledge a pending request. \
         With no pending request, no receipt is sent. Use --expect-request for scripted retries.",
    )]),
    sub(
        BoardCommand::Ask,
        "replace or clear handles awaited on a thread",
        BOARD_ASK,
    )
    .usage("bead board ask [OPTIONS] <THREAD_ID> <HANDLE|--clear>")
    .required_groups(&["ask_action"]),
    sub(
        BoardCommand::Escalate,
        "change a thread's kind",
        BOARD_ESCALATE,
    ),
    sub(
        BoardCommand::Resolve,
        "mark a thread resolved and clear awaiting tags",
        BOARD_STATUS_TRANSITION,
    ),
    sub(
        BoardCommand::Reopen,
        "reopen a resolved or archived thread",
        BOARD_STATUS_TRANSITION,
    ),
    sub(
        BoardCommand::Archive,
        "archive a thread and clear awaiting tags",
        BOARD_STATUS_TRANSITION,
    ),
    sub(
        BoardCommand::Retract,
        "retract or restore a board root or reply message",
        BOARD_RETRACT,
    ),
    sub(
        BoardCommand::Hook,
        "bounded pull-only agent hook that prints at most one notice",
        BOARD_HOOK,
    )
    .json_help("applies to help only. The hook always uses the agent's notice format"),
];

mod write;

use super::super::{
    ArgSpec, BoardCommand, CommandId, CommandSpec, Nargs, command, flag, opt, positional,
};
use super::FIELDS;
use crate::commands::board::fields;
use write::{
    BOARD_ASK, BOARD_ESCALATE, BOARD_POST, BOARD_REPLY, BOARD_RETRACT, BOARD_STATUS_TRANSITION,
};

const OBJECT_FORMATS: &[&str] = &["sha1", "sha256"];
const BOARD_AGENTS: &[&str] = &["claude", "codex", "cursor", "antigravity"];

pub(super) const BOARD_OPT: ArgSpec = opt(&["--board"], "board")
    .metavar("ALIAS")
    .help("board alias (overrides BEAD_BOARD and default)");
const BOARD_OPT_MULTI: ArgSpec = opt(&["--board"], "board")
    .metavar("ALIAS")
    .exclusive_group("board_select")
    .help("board alias (overrides BEAD_BOARD and default)");
const ALL_BOARDS_FLAG: ArgSpec = flag(&["--all-boards"], "all_boards")
    .exclusive_group("board_select")
    .help("query across all joined boards");
pub(super) const AS_OPT: ArgSpec = opt(&["--as"], "as_handle")
    .metavar("HANDLE")
    .help("override your board handle for this invocation");
const LOCAL_FLAG: ArgSpec =
    flag(&["--local"], "local").help("read local cached state without contacting the remote");
const FORCE_FLAG: ArgSpec = flag(&["--force"], "force")
    .help("override safety checks (reconciliation, unpublished segments, or artifacts)");

const BOARD_INIT: &[ArgSpec] = &[
    opt(&["--remote"], "remote")
        .metavar("URL")
        .required()
        .help("Git remote URL or local bare repository path for the board"),
    opt(&["--alias"], "alias")
        .metavar("ALIAS")
        .help("local alias for this board (default: derived from remote name)"),
    opt(&["--prefix"], "prefix")
        .metavar("PREFIX")
        .default_text(beadroll_core::board::DEFAULT_BOARD_PREFIX)
        .help("thread short-id prefix"),
    opt(&["--ref"], "ref_name")
        .metavar("REF")
        .default_text(beadroll_core::board::DEFAULT_BOARD_REF)
        .help("Git ref storing the board journal"),
    opt(&["--object-format"], "object_format")
        .choices(OBJECT_FORMATS)
        .metavar("FORMAT")
        .help("Git object format when initializing an empty remote (sha1 or sha256)"),
    opt(&["--handle"], "handle")
        .metavar("HANDLE")
        .help("per-board default handle for human writes"),
    opt(&["--ssh-command"], "ssh_command")
        .metavar("CMD")
        .help("custom GIT_SSH_COMMAND pinned for this board"),
    flag(&["--default"], "default").help("make this board the default"),
];

const BOARD_JOIN: &[ArgSpec] = &[
    positional("remote", Nargs::One)
        .metavar("REMOTE")
        .help("Git remote URL or local repository path"),
    opt(&["--alias"], "alias")
        .metavar("ALIAS")
        .help("local alias for this board (default: derived from remote name)"),
    opt(&["--ref"], "ref_name")
        .metavar("REF")
        .default_text(beadroll_core::board::DEFAULT_BOARD_REF)
        .help("Git ref storing the board journal"),
    opt(&["--handle"], "handle")
        .metavar("HANDLE")
        .help("per-board default handle for human writes"),
    opt(&["--ssh-command"], "ssh_command")
        .metavar("CMD")
        .help("custom GIT_SSH_COMMAND pinned for this board"),
    flag(&["--default"], "default").help("make this board the default"),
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

const BOARD_SYNC: &[ArgSpec] = &[BOARD_OPT];

const BOARD_REKEY: &[ArgSpec] = &[BOARD_OPT, FORCE_FLAG];

const BOARD_WHOAMI: &[ArgSpec] = &[BOARD_OPT, AS_OPT];

const BOARD_DOCTOR: &[ArgSpec] = &[BOARD_OPT];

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
        .help("maximum total wall-clock budget (e.g. 8s, 500ms)"),
];

const BOARD_PENDING: &[ArgSpec] = &[
    BOARD_OPT_MULTI,
    ALL_BOARDS_FLAG,
    AS_OPT,
    opt(&["--kind"], "kind")
        .append()
        .metavar("KIND")
        .help("filter pending threads by kind (repeat or use commas)"),
    FIELDS.help("keep only these JSON fields per pending item (repeat or use commas)"),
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
        .help("highlight requests awaiting this lowercase handle and include awaiting_you in JSON"),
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
        .help("maximum threads or messages to show (0 for unlimited)"),
    LOCAL_FLAG,
];

const BOARD_WAIT: &[ArgSpec] = &[
    positional("target", Nargs::Optional)
        .metavar("TARGET")
        .exclusive_group("wait_target")
        .help("channel path or thread id to watch"),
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
        .help("maximum wall-clock time to wait (e.g. 30m, 10s, 500ms, or inf)"),
    opt(&["--interval"], "interval")
        .metavar("DURATION")
        .default_text("15s")
        .help("polling interval (e.g. 15s, 2s, 200ms)"),
    flag(&["--stream"], "stream").help("stream matching events and thread invalidations as NDJSON"),
    opt(&["--cursor-file"], "cursor_file")
        .metavar("PATH")
        .help("persist private watch cursor at PATH (must be outside BEAD_HOME)"),
];

const fn sub(id: BoardCommand, help: &'static str, args: &'static [ArgSpec]) -> CommandSpec {
    command(CommandId::BoardSub(id), help, args)
}

pub(in crate::cli::spec) const BOARD_COMMANDS: [CommandSpec; 26] = [
    sub(
        BoardCommand::Init,
        "initialize a new board on a Git remote",
        BOARD_INIT,
    ),
    sub(
        BoardCommand::Join,
        "join an existing board on a Git remote",
        BOARD_JOIN,
    ),
    sub(
        BoardCommand::Rebind,
        "rebind a joined board to a new remote URL or SSH command",
        BOARD_REBIND,
    ),
    sub(
        BoardCommand::Config,
        "inspect or update board handles, default alias, or SSH command",
        BOARD_CONFIG,
    ),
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
    ),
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
        BoardCommand::Wait,
        "wait for or stream board messages and thread state changes",
        BOARD_WAIT,
    )
    .json_help(
        "write one JSON document, or one NDJSON record per event with --stream. \
         Errors go to stderr",
    ),
    sub(
        BoardCommand::Post,
        "open a new board thread in a channel",
        BOARD_POST,
    )
    .required_groups(&["body_source"]),
    sub(
        BoardCommand::Reply,
        "reply to an existing board thread",
        BOARD_REPLY,
    )
    .required_groups(&["body_source"]),
    sub(
        BoardCommand::Ask,
        "replace or clear handles awaited on a thread",
        BOARD_ASK,
    )
    .required_groups(&["ask_action"]),
    sub(
        BoardCommand::Escalate,
        "change a thread's kind (default: blocker)",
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

use super::super::super::{ArgSpec, Nargs, flag, positional};
use super::super::FIELDS;
use super::{ALL_BOARDS_FLAG, AS_OPT, BOARD_OPT, BOARD_OPT_MULTI, LOCAL_FLAG, opt};

pub(super) const BOARD_INBOX: &[ArgSpec] = &[
    BOARD_OPT_MULTI,
    ALL_BOARDS_FLAG,
    AS_OPT,
    flag(&["--mine"], "mine").help(
        "deliver only threads awaiting, mentioning, or replying to you, or that you participated in",
    ),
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

pub(super) const BOARD_CHANNELS: &[ArgSpec] = &[
    BOARD_OPT,
    flag(&["-a", "--all"], "all")
        .help("include channels with only resolved, archived, or retracted threads"),
    FIELDS.help("keep only these JSON fields per channel (repeat or use commas)"),
    LOCAL_FLAG,
];

pub(super) const BOARD_READ: &[ArgSpec] = &[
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

pub(super) const BOARD_WAIT: &[ArgSpec] = &[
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
    flag(&["--mine"], "mine")
        .requires("inbox")
        .help("with --inbox, watch only threads awaiting, mentioning, or replying to you, or that you participated in"),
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

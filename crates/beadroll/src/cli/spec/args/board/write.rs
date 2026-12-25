use super::super::super::{ArgSpec, Nargs, flag, positional};
use super::{AS_OPT, BOARD_OPT, opt};

const OFFLINE_FLAG: ArgSpec = flag(&["--offline"], "offline")
    .aliases(&["o"])
    .help("append locally without contacting the remote; sync later with `bead board sync`");
const ASK_OPT: ArgSpec = opt(&["--ask"], "ask")
    .append()
    .metavar("HANDLE")
    .help("request a response from HANDLE (repeat --ask or use commas, never \"all\")");
const OPTION: ArgSpec = opt(&["--option"], "option")
    .append()
    .metavar("KEY=LABEL")
    .help("offer 2 to 9 choices in order (repeat with a unique lowercase key for each)");
const RECOMMEND: ArgSpec = opt(&["--recommend"], "recommend")
    .once()
    .requires("option")
    .metavar("KEY")
    .help("mark an offered option as recommended without choosing it");
const ISSUE: ArgSpec = opt(&["--issue"], "issue")
    .append()
    .metavar("KEY")
    .help("confirm a current issue in this checkout at the terminal (repeatable)");
const ISSUE_REF: ArgSpec = opt(&["--issue-ref"], "issue_ref")
    .append()
    .metavar("WORKSPACE/UID")
    .help("link an exact tracker workspace and issue UUID, without a lookup (repeatable)");
const PR: ArgSpec = opt(&["--pr"], "pr")
    .append()
    .metavar("URL")
    .help("link a full HTTPS pull request URL without credentials or a query (repeatable)");
const BODY_TEXT: ArgSpec = positional("text", Nargs::Optional)
    .metavar("TEXT")
    .exclusive_group("body_source")
    .help("message body text");
const BODY_FILE: ArgSpec = opt(&["--file"], "file")
    .metavar("FILE")
    .exclusive_group("body_source")
    .help("read message body from FILE (- for standard input)");
const EXPECT_REQUEST: ArgSpec = opt(&["--expect-request"], "expect_request")
    .once()
    .metavar("TOKEN")
    .help("require the reviewed request token from pending --json or read --as HANDLE --json");
const THREAD_ID: ArgSpec = positional("thread_id", Nargs::One)
    .metavar("THREAD_ID")
    .help("target thread short id or UUID");
const OPTIONAL_REASON: ArgSpec = positional("reason", Nargs::Optional)
    .metavar("REASON")
    .exclusive_group("reason_source")
    .help("optional reason (max 1024 bytes)");
const REASON_OPT: ArgSpec = opt(&["-r", "--reason"], "reason_opt")
    .metavar("REASON")
    .once()
    .exclusive_group("reason_source")
    .help("supply the reason in place of positional REASON");

pub(super) const BOARD_POST: &[ArgSpec] = &[
    positional("channel", Nargs::One)
        .metavar("CHANNEL")
        .help("channel path (lowercase [a-z0-9._-] segments separated by /)"),
    BODY_TEXT,
    BOARD_OPT,
    AS_OPT,
    BODY_FILE,
    ISSUE,
    ISSUE_REF,
    PR,
    opt(&["--kind"], "kind")
        .default_text(beadroll_core::board::DEFAULT_THREAD_KIND)
        .metavar("KIND")
        .help("thread kind (blocker, approval, decision, question, fyi, or custom)"),
    ASK_OPT,
    OPTION,
    RECOMMEND,
    OFFLINE_FLAG,
];

pub(super) const BOARD_REPLY: &[ArgSpec] = &[
    opt(&["--choose"], "choose")
        .once()
        .metavar("KEY")
        .exclusive_group("body_source")
        .help("answer the unique pending question using its option key (requires a fresh pull)"),
    EXPECT_REQUEST,
    flag(&["--expect-read"], "expect_read").help(
        "refuse to send when this thread has unread items in your inbox (requires a fresh pull)",
    ),
    THREAD_ID,
    BODY_TEXT,
    BOARD_OPT,
    AS_OPT,
    BODY_FILE,
    ISSUE,
    ISSUE_REF,
    PR,
    opt(&["--to"], "reply_to")
        .metavar("MSG_ID")
        .help("specific message id (thread id or m-...) being replied to"),
    ASK_OPT,
    OPTION,
    RECOMMEND,
    flag(&["--keep-awaiting"], "keep_awaiting")
        .exclusive_group("await_mode")
        .help("leave existing awaiting tags untouched instead of answering your matched tags"),
    flag(&["--clear-awaiting"], "clear_awaiting")
        .exclusive_group("await_mode")
        .help("clear all observed awaiting tags on this thread"),
    OFFLINE_FLAG,
];

pub(super) const BOARD_ACK: &[ArgSpec] = &[THREAD_ID, BOARD_OPT, AS_OPT, EXPECT_REQUEST];

pub(super) const BOARD_ASK: &[ArgSpec] = &[
    THREAD_ID,
    positional("handles", Nargs::OneOrMore)
        .metavar("HANDLE")
        .exclusive_group("ask_action")
        .help("handles to await, separated by spaces or commas (preserves co-requester tags)"),
    flag(&["--clear"], "clear")
        .exclusive_group("ask_action")
        .help("clear all observed awaiting tags on this thread"),
    BOARD_OPT,
    AS_OPT,
    OFFLINE_FLAG,
];

pub(super) const BOARD_ESCALATE: &[ArgSpec] = &[
    THREAD_ID,
    opt(&["--kind"], "kind")
        .default_text("blocker")
        .metavar("KIND")
        .help("new thread kind"),
    BOARD_OPT,
    AS_OPT,
    OFFLINE_FLAG,
];

pub(super) const BOARD_STATUS_TRANSITION: &[ArgSpec] = &[
    THREAD_ID,
    OPTIONAL_REASON,
    REASON_OPT,
    BOARD_OPT,
    AS_OPT,
    OFFLINE_FLAG,
];

pub(super) const BOARD_RETRACT: &[ArgSpec] = &[
    positional("message_id", Nargs::One)
        .metavar("MSG_ID")
        .help("root thread id or reply message id (m-...) or UUID"),
    OPTIONAL_REASON,
    REASON_OPT,
    BOARD_OPT,
    AS_OPT,
    flag(&["--undo"], "undo").help("restore a previously retracted message"),
    flag(&["--force"], "force").help("retract or restore a message authored by a different handle"),
    OFFLINE_FLAG,
];

pub(super) const BOARD_SNOOZE: &[ArgSpec] = &[
    THREAD_ID,
    BOARD_OPT,
    AS_OPT,
    opt(&["--for"], "duration")
        .once()
        .metavar("DURATION")
        .exclusive_group("snooze_action")
        .help("defer a pending reminder for a positive duration such as 30m, 1h30m or 1d"),
    flag(&["--clear"], "clear")
        .exclusive_group("snooze_action")
        .help("clear your local reminder for this thread"),
];

use super::super::super::{Nargs, flag, positional};
use super::{ALL_BOARDS_FLAG, ArgSpec, BOARD_OPT_MULTI, FIELDS, LOCAL_FLAG, opt};

pub(super) const BOARD_SEARCH: &[ArgSpec] = &[
    positional("text", Nargs::Optional)
        .metavar("TEXT")
        .help("case-insensitive literal text in a post or reply, including option labels"),
    opt(&["--issue"], "issue")
        .once()
        .exclusive_group("reference")
        .metavar("KEY")
        .help("find links to the current issue in this checkout (use --issue-ref for old keys)"),
    opt(&["--issue-ref"], "issue_ref")
        .once()
        .exclusive_group("reference")
        .metavar("WORKSPACE/UID")
        .help("find links by exact tracker workspace and issue UUID"),
    opt(&["--pr"], "pr")
        .once()
        .exclusive_group("reference")
        .metavar("URL")
        .help("find links to a full HTTPS pull request URL"),
    BOARD_OPT_MULTI,
    ALL_BOARDS_FLAG,
    opt(&["--channel"], "channel")
        .once()
        .metavar("CH")
        .help("search only this channel"),
    opt(&["--kind"], "kind")
        .append()
        .metavar("KIND")
        .help("filter threads by kind (repeat or use commas)"),
    flag(&["-a", "--all"], "all")
        .help("include resolved and archived threads, always excluding retracted content"),
    opt(&["--limit"], "limit")
        .non_negative_int(Some("20"))
        .metavar("N")
        .help("show the newest N matching messages across all selected boards (0 for unlimited)"),
    FIELDS.help("keep only these JSON fields per match (repeat or use commas)"),
    LOCAL_FLAG,
];

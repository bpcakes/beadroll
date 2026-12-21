mod board;
mod receipts;

use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

use beadroll_test_support::os_args;

use super::*;
use crate::cli::spec::COMMANDS;

pub(super) fn with_globals(list: &[&str]) -> (Namespace, Globals) {
    match parse(&os_args(list)) {
        Parsed::Command(namespace, globals) => (namespace, globals),
        other => panic!("{list:?}: {other:?}"),
    }
}

fn parsed(list: &[&str]) -> Namespace {
    with_globals(list).0
}

fn usage(list: &[&str]) -> String {
    usage_with_globals(list).0
}

/// Returns the usage message and globals from the same rejected command line.
pub(super) fn usage_with_globals(list: &[&str]) -> (String, Globals) {
    match parse(&os_args(list)) {
        Parsed::Usage(usage, globals) => (
            String::from_utf8_lossy(&usage.message).into_owned(),
            globals,
        ),
        other => panic!("{list:?}: {other:?}"),
    }
}

pub(super) fn text(namespace: &Namespace, dest: &str) -> Option<String> {
    namespace
        .text(dest)
        .map(|t| t.to_string_lossy().into_owned())
}

fn texts(namespace: &Namespace, dest: &str) -> Vec<String> {
    namespace
        .texts(dest)
        .iter()
        .map(|t| t.to_string_lossy().into_owned())
        .collect()
}

#[test]
fn the_table_builds_a_command_line_clap_accepts() {
    command(None).debug_assert();
    command(Some(40)).debug_assert();
    strict_command_from(&COMMANDS).debug_assert();
    for spec in &COMMANDS {
        for arg in spec.args {
            let list = matches!(arg.nargs, Nargs::ZeroOrMore | Nargs::OneOrMore)
                || arg.action == Action::Append;
            assert!(
                !list || !matches!(arg.value, ArgValue::Flag | ArgValue::Int { .. }),
                "{}",
                arg.dest
            );
        }
    }
}

#[test]
fn an_unambiguous_prefix_names_its_option() {
    let ns = parsed(&[
        "create",
        "--description=",
        "--tit=t",
        "x",
        "--acceptance-c",
        "a",
    ]);
    assert_eq!(ns.spec.id.as_str(), "create");
    assert_eq!(text(&ns, "description"), Some(String::new()));
    assert_eq!(text(&ns, "title"), Some("t".into()));
    assert_eq!(text(&ns, "title_pos"), Some("x".into()));
    assert_eq!(text(&ns, "acceptance_criteria"), Some("a".into()));
    assert_eq!(
        texts(&parsed(&["list", "--stat", "closed"]), "status"),
        ["closed"]
    );
    assert!(usage(&["create", "--desc", "x"]).contains("--desc"));
    assert_eq!(
        text(&parsed(&["create", "--", "--desc"]), "title_pos"),
        Some("--desc".into())
    );
}

#[test]
fn the_last_value_wins_lists_keep_every_value_and_a_scope_is_given_once() {
    let ns = parsed(&[
        "create",
        "x",
        "--title",
        "a",
        "--title",
        "b",
        "-l",
        "p",
        "-lq",
        "--label=r",
    ]);
    assert_eq!(text(&ns, "title"), Some("b".into()));
    assert_eq!(texts(&ns, "labels"), ["p", "q", "r"]);
    assert!(parsed(&["create", "x"]).texts("labels").is_empty());
    assert_eq!(
        usage(&["list", "--parent", "a", "--parent", "b"]),
        "the argument '--parent <ID>' cannot be used multiple times"
    );
    assert!(usage(&["ready", "x", "--epic", "y"]).contains("cannot be used with"));
    assert!(usage(&["ready", "--epic", "a", "--parent", "b"]).contains("cannot be used with"));
    let ns = parsed(&["ready", "--epic", "a"]);
    assert_eq!(text(&ns, "epic"), Some("a".into()));
    assert_eq!(ns.text("root"), None);
}

#[test]
fn positionals_and_options_mix() {
    assert_eq!(
        texts(&parsed(&["update", "A", "--status", "open", "B"]), "ids"),
        ["A", "B"]
    );
    assert!(usage(&["create", "a", "b"]).contains("'b'"));
    let ns = parsed(&["dep", "add", "--type", "blocks", "A", "B"]);
    assert_eq!(texts(&ns, "words"), ["add", "A", "B"]);
    assert_eq!(text(&ns, "type"), Some("blocks".into()));
    let ns = parsed(&["comments", "--", "add", "X", "-m"]);
    assert_eq!(texts(&ns, "words"), ["add", "X", "-m"]);
    assert!(parsed(&["dep"]).texts("words").is_empty());
}

#[test]
fn an_options_value_may_start_with_a_dash_and_a_positionals_after_a_double_dash() {
    assert_eq!(
        text(&parsed(&["create", "--", "- dash title"]), "title_pos"),
        Some("- dash title".into())
    );
    assert!(usage(&["create", "- dash title"]).contains("'--"));
    let ns = parsed(&["comments", "add", "X", "-m", "- note", "--offline"]);
    assert_eq!(texts(&ns, "words"), ["add", "X"]);
    assert_eq!(text(&ns, "message"), Some("- note".into()));
    assert!(ns.flag("offline"));
    assert_eq!(
        text(&parsed(&["create", "-p", "-1", "t"]), "priority"),
        Some("-1".into())
    );
    assert_eq!(
        text(&parsed(&["create", "-pfoo", "t"]), "priority"),
        Some("foo".into())
    );
    assert_eq!(
        text(&parsed(&["create", "--title", "--notes", "x"]), "title"),
        Some("--notes".into())
    );
    assert_eq!(
        parsed(&["log", "--limit", "-2"]).int("limit"),
        Some(&Int::from(-2))
    );
    let mistyped = usage(&["update", "A", "--stauts", "open"]);
    assert!(mistyped.contains("'--status'"), "{mistyped}");
}

#[test]
fn flags_take_no_value_and_short_ones_combine() {
    assert!(usage(&["create", "--silent=yes", "t"]).contains("'yes'"));
    let ns = parsed(&["list", "-as", "open"]);
    assert!(ns.flag("all"));
    assert_eq!(texts(&ns, "status"), ["open"]);
    assert!(parsed(&["list", "-asopen"]).flag("all"));
    assert!(parsed(&["init", "--tracked"]).flag("tracked"));
    assert!(!parsed(&["init"]).flag("tracked"));
}

#[test]
fn numbers_are_whole_numbers_and_defaults_apply() {
    let ns = parsed(&["list", "--limit", " 10 "]);
    assert_eq!(ns.int("limit"), Some(&Int::from(10)));
    assert_eq!(parsed(&["list"]).int("limit"), Some(&Int::from(50)));
    assert_eq!(parsed(&["search", "t"]).int("limit"), Some(&Int::from(0)));
    assert_eq!(parsed(&["ready"]).int("limit"), None);
    assert_eq!(parsed(&["log"]).int("limit"), Some(&Int::from(30)));
    assert_eq!(parsed(&["create", "t"]).int("estimate"), None);
    assert!(usage(&["list", "-a", "--limit", "x"]).contains("not a whole number"));
    let many = "1".repeat(40);
    assert!(usage(&["create", "--estimate", &many]).contains("not a whole number"));
    assert!(usage(&["list", "-a", "--limit", "1_0"]).contains("not a whole number"));
    assert_eq!(
        parsed(&["list", "--limit", " +7 "]).int("limit"),
        Some(&Int::from(7))
    );
}

#[test]
fn errors_name_what_is_missing_or_unknown_and_suggest() {
    assert!(usage(&["show"]).contains("<ID>"));
    assert!(usage(&["search"]).contains("<TEXT>"));
    let unknown = usage(&["lis"]);
    assert!(
        unknown.contains("'lis'") && unknown.contains("'list'"),
        "{unknown}"
    );
    let flag = usage(&["list", "--stauts", "open"]);
    assert!(flag.contains("'--status'"), "{flag}");
    assert!(!usage(&["--bogus"]).is_empty());
}

#[test]
fn help_is_answered_for_the_command_it_follows() {
    let page = |list: &[&str]| match parse(&os_args(list)) {
        Parsed::Help(Page::Command(path), _) => crate::cli::spec::join_path(&path),
        Parsed::Help(Page::Top, _) => "bead".to_owned(),
        other => panic!("{list:?}: {other:?}"),
    };
    assert_eq!(page(&["create", "--help"]), "create");
    assert_eq!(page(&["show", "--he"]), "show");
    assert_eq!(page(&["list", "-h"]), "list");
    assert_eq!(page(&["-h", "create"]), "bead");
    assert_eq!(page(&["--he", "create"]), "bead");
    assert_eq!(page(&["--actor", "alice", "create", "--help"]), "create");
    assert_eq!(page(&["--json", "--help"]), "bead");
    assert_eq!(page(&["--color=always", "list", "--help"]), "list");
    assert_eq!(page(&["board"]), "board");
    assert_eq!(page(&["board", "--json"]), "board");
    assert_eq!(page(&["board", "--help"]), "board");
}

#[test]
fn bytes_that_are_not_utf8_stay_as_given() {
    let raw = OsString::from_vec(vec![b'x', 0xff]);
    let ns = match parse(&[OsString::from("create"), raw.clone()]) {
        Parsed::Command(ns, _) => ns,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        ns.text("title_pos").map(OsStr::as_bytes),
        Some(raw.as_bytes())
    );
    assert!(matches!(
        parse(&["list".into(), "--limit".into(), raw]),
        Parsed::Usage(_, _)
    ));
}

#[test]
fn a_flag_that_makes_a_positional_a_scope_takes_one_value_of_it_at_most() {
    let ns = parsed(&["claim", "--next"]);
    assert!(ns.flag("next"));
    assert!(ns.texts("ids").is_empty());
    assert_eq!(texts(&parsed(&["claim", "--next", "A"]), "ids"), ["A"]);
    assert_eq!(texts(&parsed(&["claim", "A", "--next"]), "ids"), ["A"]);
    let several = "the argument '--next' cannot be used with more than one <ID>";
    assert_eq!(usage(&["claim", "--next", "A", "B"]), several);
    assert_eq!(usage(&["claim", "A", "--next", "B"]), several);
    let ns = parsed(&["claim", "A", "B"]);
    assert!(!ns.flag("next"));
    assert_eq!(texts(&ns, "ids"), ["A", "B"]);
    assert!(usage(&["claim"]).contains("<ID>"));
    assert!(usage(&["claim", "--offline"]).contains("<ID>"));
}

#[test]
fn idempotent_creation_requires_an_external_reference_and_linked_closures_take_one_pair() {
    assert!(usage(&["create", "Title", "--if-absent"]).contains("--external-ref"));
    assert!(parsed(&["create", "Title", "--external-ref", "ci", "--if-absent"]).flag("if_absent"));
    for (command, option) in [("duplicate", "--of"), ("supersede", "--with")] {
        assert!(usage(&[command, "A"]).contains(option));
        assert!(usage(&[command, "A", "B", option, "C"]).contains("B"));
        assert!(usage(&[command, "A", option, "B", option, "C"]).contains(option));
        let ns = parsed(&[command, "A", option, "B", "-r", "done"]);
        assert_eq!(text(&ns, "id").as_deref(), Some("A"));
        assert_eq!(text(&ns, "reason").as_deref(), Some("done"));
    }
}

#[test]
fn by_uid_is_accepted_on_every_issue_command_and_refused_elsewhere() {
    let uid = "01a11621-e285-7398-ab1c-b9af4864eaa2";
    for argv in [
        &["create", "Title", "--by-uid", "--parent", uid][..],
        &["update", "--by-uid", uid, "--parent", uid],
        &["claim", "--by-uid", uid],
        &["claim", "--next", "--by-uid", uid],
        &["release", "--by-uid", uid],
        &["takeover", "--by-uid", uid, "-r", "why"],
        &["close", "--by-uid", uid],
        &["duplicate", "--by-uid", uid, "--of", uid],
        &["supersede", "--by-uid", uid, "--with", uid],
        &["reopen", "--by-uid", uid],
        &["delete", "--by-uid", uid],
        &["show", "--by-uid", uid],
        &["list", "--by-uid", "--id", uid, "--parent", uid],
        &["ready", "--by-uid", uid],
        &["blocked", "--by-uid", uid],
        &["search", "--by-uid", "needle", "--epic", uid],
        &["tree", "--by-uid", uid],
        &["stats", "--by-uid", uid],
        &["resolve", "--by-uid", uid],
        &["context", "--by-uid", uid],
        &["diff", "--by-uid", "--epic", uid],
        &["dep", "--by-uid", "add", uid, uid],
        &["set-state", "--by-uid", uid, "waiting=owner"],
        &["comments", "--by-uid", "add", "--", uid, "decision"],
        &["log", "--by-uid", uid],
    ] {
        let ns = parsed(argv);
        assert!(ns.flag("by_uid"), "{argv:?}");
    }
    let comments = parsed(&["comments", "--by-uid", "add", "--", uid, "decision"]);
    assert_eq!(texts(&comments, "words"), ["add", uid, "decision"]);
    for non_issue in [
        "init",
        "import",
        "export",
        "claims",
        "conflicts",
        "lint",
        "sync",
        "info",
        "machines",
        "recap",
        "help",
        "prime",
        "onboard",
        "schema",
    ] {
        assert!(
            usage(&[non_issue, "--by-uid"]).contains("--by-uid"),
            "{non_issue} unexpectedly accepted --by-uid"
        );
    }
}

#[test]
fn dep_cycles_keeps_double_dash_b_abbreviation_alongside_by_uid() {
    let short = parsed(&["dep", "cycles", "--b"]);
    assert!(short.flag("blocking_only"));
    assert!(!short.flag("by_uid"));

    let prefix = parsed(&["dep", "cycles", "--bl"]);
    assert!(prefix.flag("blocking_only"));
    assert!(!prefix.flag("by_uid"));

    let by = parsed(&["dep", "--by", "add", "ex-1", "ex-2"]);
    assert!(by.flag("by_uid"));
    assert!(!by.flag("blocking_only"));
}

#[test]
fn declarative_requires_exclusive_groups_and_min_bounds_are_enforced() {
    assert!(usage(&["claim", "ex-1", "--sort", "leverage"]).contains("--next"));
    assert!(usage(&["claim", "ex-1", "--uncontested"]).contains("--next"));
    assert!(
        usage(&["show", "ex-1", "--no-comments", "--last-comments", "1"])
            .contains("cannot be used with")
    );
    assert!(
        usage(&["resolve", "ex-1", "--take", "a", "--value", "b"]).contains("cannot be used with")
    );
    assert!(usage(&["list", "--mine", "--unclaimed"]).contains("cannot be used with"));

    for (argv, option) in [
        (&["list", "--offset", "-1"][..], "--offset"),
        (&["tree", "--depth", "-2"], "--depth"),
        (
            &["show", "ex-1", "--last-comments", "-1"],
            "--last-comments",
        ),
        (&["diff", "--limit", "-1"], "--limit"),
    ] {
        let error = parsed(argv)
            .validate_bounds()
            .expect_err("the negative value must fail validation");
        assert_eq!(error.code, Code::Validation, "{argv:?}");
        assert_eq!(
            error.message,
            format!("{option} cannot be negative"),
            "{argv:?}"
        );
    }

    assert!(parsed(&["list", "--limit", "-1"]).validate_bounds().is_ok());
}

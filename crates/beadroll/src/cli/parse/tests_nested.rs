use beadroll_test_support::os_args;

use super::*;
use crate::cli::help::page_in;
use crate::cli::paint::{Color, When};
use crate::cli::spec::{
    BareAction, CommandId, CommandSpec, Nargs, command, flag, join_path, opt, positional,
};
use crate::commands::OutputMode;

const PENDING_ARGS: &[ArgSpec] = &[
    opt(&["--board"], "board").exclusive_group("scope"),
    flag(&["--all-boards"], "all_boards").exclusive_group("scope"),
    opt(&["--as"], "as_handle"),
];

const ASK_ARGS: &[ArgSpec] = &[
    positional("thread", Nargs::One),
    positional("handles", Nargs::OneOrMore).exclusive_group("ask_target"),
    flag(&["--clear"], "clear").exclusive_group("ask_target"),
];

const WAIT_ARGS: &[ArgSpec] = &[
    opt(&["--board"], "board").exclusive_group("board_scope"),
    flag(&["--all-boards"], "all_boards").exclusive_group("board_scope"),
    flag(&["--inbox"], "inbox").exclusive_group("target"),
    opt(&["--thread"], "thread").exclusive_group("target"),
    opt(&["--cursor-file"], "cursor_file"),
    opt(&["--after"], "after").conflicts_with(&["all_boards", "inbox", "cursor_file"]),
];

const OPT_GROUP_ARGS: &[ArgSpec] = &[
    positional("alias", Nargs::One).exclusive_group("selector"),
    opt(&["--store"], "store").exclusive_group("selector"),
];

const CHILD_COMMANDS: &[CommandSpec] = &[
    command(
        CommandId::Test("pending"),
        "list threads awaiting you",
        PENDING_ARGS,
    )
    .aliases(&["queue"]),
    command(CommandId::Test("ask"), "request handles", ASK_ARGS).required_groups(&["ask_target"]),
    command(CommandId::Test("wait"), "wait for events", WAIT_ARGS),
    command(
        CommandId::Test("inspect"),
        "inspect optional group",
        OPT_GROUP_ARGS,
    ),
];

const NESTED_TABLE: &[CommandSpec] = &[command(CommandId::Test("board"), "discussion board", &[])
    .bare_action(BareAction::ShowHelp)
    .subcommands(CHILD_COMMANDS)];

fn parse_nested(list: &[&str]) -> Parsed {
    parse_with(NESTED_TABLE, &os_args(list))
}

#[test]
fn nested_subcommands_aliases_globals_and_bare_help_work_at_depth_two() {
    command_from(NESTED_TABLE, None).debug_assert();
    strict_command_from(NESTED_TABLE).debug_assert();

    assert!(matches!(
        parse_nested(&["board"]),
        Parsed::Help(Page::Command(path), Globals { output: OutputMode::Human, .. })
            if join_path(&path) == "board"
    ));
    assert!(matches!(
        parse_nested(&["board", "--json"]),
        Parsed::Help(Page::Command(path), Globals { output: OutputMode::Json, .. })
            if join_path(&path) == "board"
    ));

    let Parsed::Command(ns, globals) = parse_nested(&[
        "--actor",
        "first",
        "board",
        "--color=never",
        "queue",
        "--as",
        "georg",
        "--actor",
        "second",
        "--json",
    ]) else {
        panic!("expected command via alias");
    };
    assert_eq!(join_path(&ns.path), "board pending");
    assert_eq!(ns.spec.id.as_str(), "pending");
    assert_eq!(ns.text("as_handle"), Some(OsStr::new("georg")));
    assert_eq!(globals.output, OutputMode::Json);
    assert_eq!(globals.color, When::Never);
    assert_eq!(globals.actor, Some(OsString::from("second")));

    let help_text = page_in(NESTED_TABLE, &ns.path, Some(80), Color::Plain);
    assert!(
        help_text.contains("Usage: bead board pending"),
        "{help_text}"
    );
    let container_help = page_in(NESTED_TABLE, &[&NESTED_TABLE[0]], Some(80), Color::Plain);
    assert!(
        container_help.contains("Usage: bead board") && container_help.contains("pending"),
        "{container_help}"
    );
}

#[test]
fn nested_help_fallback_and_exact_only_globals_work_at_depth_two() {
    let help_page = |list: &[&str]| match parse_nested(list) {
        Parsed::Help(Page::Command(path), g) => (join_path(&path), g.output),
        Parsed::Help(Page::Top, g) => ("bead".to_owned(), g.output),
        other => panic!("{list:?}: {other:?}"),
    };
    assert_eq!(
        help_page(&["board", "pending", "--help"]),
        ("board pending".to_owned(), OutputMode::Human)
    );
    assert_eq!(
        help_page(&["board", "queue", "--he", "--json"]),
        ("board pending".to_owned(), OutputMode::Json)
    );
    assert_eq!(
        help_page(&["board", "--help", "pending"]),
        ("board".to_owned(), OutputMode::Human)
    );
    assert_eq!(
        help_page(&["-h", "board", "pending"]),
        ("bead".to_owned(), OutputMode::Human)
    );

    // Value of a depth-2 option (full or unambiguous long prefix) must not misclassify
    // `--json` or `--` in fallback scan.
    let Parsed::Usage(_, globals) =
        parse_nested(&["board", "pending", "--board", "--json", "--bad"])
    else {
        panic!("expected usage error");
    };
    assert_eq!(globals.output, OutputMode::Human);

    let Parsed::Usage(_, globals) = parse_nested(&["board", "pending", "--bo", "--json", "--bad"])
    else {
        panic!("expected usage error");
    };
    assert_eq!(globals.output, OutputMode::Human);

    let Parsed::Usage(_, globals) =
        parse_nested(&["board", "pending", "--bo", "--", "--json", "--bad"])
    else {
        panic!("expected usage error");
    };
    assert_eq!(globals.output, OutputMode::Json);

    // Abbreviated global flags are refused at depth 2 with "write --<full> in full",
    // while ambiguous `--a` (colliding with `--as`/`--all-boards`) keeps normal error.
    for (argv, expected) in [
        (&["board", "pending", "--js"][..], "write --json in full"),
        (
            &["board", "queue", "--ac", "alice"],
            "write --actor in full",
        ),
        (
            &["board", "pending", "--col=never"],
            "write --color in full",
        ),
        (&["board", "pending", "--a"], "unexpected argument '--a'"),
    ] {
        let Parsed::Usage(u, _) = parse_nested(argv) else {
            panic!("expected usage error for {argv:?}");
        };
        let msg = String::from_utf8_lossy(&u.message);
        assert!(msg.contains(expected), "{argv:?}: {msg}");
    }
}

#[test]
fn nested_conflicts_with_and_required_groups_are_enforced() {
    let Parsed::Usage(missing, _) = parse_nested(&["board", "ask", "msg-1234567"]) else {
        panic!("missing required group must fail");
    };
    let missing_msg = String::from_utf8_lossy(&missing.message);
    assert!(
        missing_msg.contains("--clear") && missing_msg.contains("HANDLES"),
        "required group failure must name group alternatives: {missing_msg}"
    );
    assert!(matches!(
        parse_nested(&["board", "ask", "msg-1234567", "--clear"]),
        Parsed::Command(_, _)
    ));
    assert!(matches!(
        parse_nested(&["board", "ask", "msg-1234567", "alice", "--clear"]),
        Parsed::Usage(_, _)
    ));

    // Optional exclusive_group containing a positional allows omitting the group,
    // accepting either member, and rejecting both together.
    assert!(matches!(
        parse_nested(&["board", "inspect"]),
        Parsed::Command(_, _)
    ));
    assert!(matches!(
        parse_nested(&["board", "inspect", "team"]),
        Parsed::Command(_, _)
    ));
    assert!(matches!(
        parse_nested(&["board", "inspect", "--store", "abc"]),
        Parsed::Command(_, _)
    ));
    assert!(matches!(
        parse_nested(&["board", "inspect", "team", "--store", "abc"]),
        Parsed::Usage(_, _)
    ));

    for bad in [
        &["board", "wait", "--after", "m-1", "--all-boards"][..],
        &["board", "wait", "--after", "m-1", "--inbox"],
        &["board", "wait", "--after", "m-1", "--cursor-file", "/tmp/c"],
    ] {
        assert!(
            matches!(parse_nested(bad), Parsed::Usage(_, _)),
            "expected conflict for {bad:?}"
        );
    }
    assert!(matches!(
        parse_nested(&["board", "wait", "--thread", "msg-1234567", "--after", "m-1"]),
        Parsed::Command(_, _)
    ));
}

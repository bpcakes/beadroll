use std::ffi::OsString;

use beadroll_test_support::os_args;

use super::Globals;
use crate::cli::paint::When;
use crate::cli::parse::tests::{text, usage_with_globals, with_globals as parsed};
use crate::cli::parse::{Page, Parsed, parse};
use crate::commands::OutputMode;

#[test]
fn global_flags_do_not_steal_option_values() {
    let (ns, globals) = parsed(&[
        "--actor",
        "alice",
        "create",
        "Task",
        "-d",
        "--actor=bob",
        "--offline",
    ]);
    assert_eq!(globals.actor, Some(OsString::from("alice")));
    assert_eq!(globals.output, OutputMode::Human);
    assert_eq!(text(&ns, "description"), Some("--actor=bob".into()));
    assert!(ns.flag("offline"));

    for value in ["--color=always", "--json", "--help", "--version"] {
        let (ns, globals) = parsed(&["create", "Task", "-d", value, "--offline"]);
        assert_eq!(globals.output, OutputMode::Human, "{value}");
        assert_eq!(globals.color, When::Auto, "{value}");
        assert_eq!(text(&ns, "description").as_deref(), Some(value));
        assert!(ns.flag("offline"), "{value}");
    }
}

#[test]
fn wait_stream_prefixes_select_json_for_parse_errors_without_stealing_data() {
    for flag in ["--s", "--str", "--stream"] {
        let (_, globals) = usage_with_globals(&[
            "board",
            "wait",
            "--local",
            flag,
            "--color=always",
            "--unknown",
        ]);
        assert_eq!(globals.output, OutputMode::Json, "{flag}");
        assert_eq!(globals.color, When::Always);
        let (_, globals) = usage_with_globals(&["board", "wait", flag, "--unknown", "--help"]);
        assert_eq!(globals.output, OutputMode::Json, "{flag}");
        let (_, globals) = parsed(&["board", "wait", "--local", flag, "--timeout=0"]);
        assert_eq!(globals.output, OutputMode::Json, "{flag}");
    }
    for args in [
        &["board", "wait", "--unknown", "--", "--str"][..],
        &["board", "wait", "--channel=--str", "--unknown"],
        &["board", "wait", "--strong", "--unknown"],
    ] {
        assert_eq!(
            usage_with_globals(args).1.output,
            OutputMode::Human,
            "{args:?}"
        );
    }
}

#[test]
fn repeated_global_flags_follow_last_wins_and_stop_at_double_dash() {
    let (ns, globals) = parsed(&[
        "--actor",
        "first",
        "--color=always",
        "list",
        "--actor=second",
        "--color",
        "never",
        "--json",
    ]);
    assert_eq!(ns.spec.id.as_str(), "list");
    assert_eq!(globals.output, OutputMode::Json);
    assert_eq!(globals.actor, Some(OsString::from("second")));
    assert_eq!(globals.color, When::Never);

    let (ns, globals) = parsed(&[
        "--actor", "first", "--actor", "second", "list", "--color", "never", "--color", "always",
    ]);
    assert_eq!(ns.spec.id.as_str(), "list");
    assert_eq!(globals.actor, Some(OsString::from("second")));
    assert_eq!(globals.color, When::Always);

    let (ns, globals) = parsed(&["create", "--", "--actor=literal"]);
    assert_eq!(globals.actor, None);
    assert_eq!(text(&ns, "title_pos"), Some("--actor=literal".into()));
}

#[test]
fn top_level_version_and_help_preserve_globals() {
    for (argv, expected) in [
        (&["--version"][..], OutputMode::Human),
        (&["--json", "-V"], OutputMode::Json),
        (&["--version", "--json"], OutputMode::Json),
    ] {
        let Parsed::Version(globals) = parse(&os_args(argv)) else {
            panic!("expected version for {argv:?}");
        };
        assert_eq!(globals.output, expected, "{argv:?}");
    }
    usage_with_globals(&["--version", "list"]);
    assert!(matches!(
        parse(&os_args(["--json"])),
        Parsed::Help(
            Page::Top,
            Globals {
                output: OutputMode::Json,
                ..
            }
        )
    ));
    assert!(matches!(
        parse(&os_args(["create", "--help", "--json"])),
        Parsed::Help(
            Page::Command(path),
            Globals {
                output: OutputMode::Json,
                ..
            }
        ) if path.len() == 1 && path[0].id.as_str() == "create"
    ));
}

#[test]
fn usage_errors_preserve_json_and_color_without_reading_option_values() {
    for (argv, output, color) in [
        (
            &["info", "--actor", "--json"][..],
            OutputMode::Json,
            When::Auto,
        ),
        (&["update", "-d", "--json"], OutputMode::Human, When::Auto),
        (
            &["--color=always", "--unknown"],
            OutputMode::Human,
            When::Always,
        ),
        (
            &["--color=sometimes", "list", "--json"],
            OutputMode::Json,
            When::Auto,
        ),
    ] {
        let (_, globals) = usage_with_globals(argv);
        assert_eq!(globals.output, output, "{argv:?}");
        assert_eq!(globals.color, color, "{argv:?}");
    }
}

#[test]
fn abbreviated_global_flags_are_refused_everywhere() {
    let refused = |argv: &[&str], expected_output: OutputMode, expected_text: &str| {
        let (message, globals) = usage_with_globals(argv);
        assert_eq!(globals.output, expected_output, "{argv:?}");
        assert!(
            message.contains(expected_text),
            "{argv:?}: expected {expected_text:?} in {message:?}"
        );
    };

    for (argv, expected) in [
        (
            &["--act", "alice", "create", "Task", "--offline"][..],
            "write --actor in full",
        ),
        (
            &["create", "Task", "--act", "alice", "--offline"],
            "write --actor in full",
        ),
        (
            &["create", "Task", "--act=alice", "--offline"],
            "write --actor in full",
        ),
        (
            &["--actor", "alice", "--act", "bob", "list"],
            "write --actor in full",
        ),
        (
            &["--act", "alice", "--actor", "bob", "list"],
            "write --actor in full",
        ),
        (&["--js", "--version"], "write --json in full"),
        (&["--js", "--help"], "write --json in full"),
        (&["--js", "show"], "write --json in full"),
        (&["list", "--js"], "write --json in full"),
        (
            &["--act", "list", "create", "--help"],
            "write --actor in full",
        ),
        (&["--col=always", "list"], "write --color in full"),
        (&["list", "--col", "always"], "write --color in full"),
        (
            &["--color=never", "--col=always", "list"],
            "write --color in full",
        ),
        (&["--ver"], "write --version in full"),
        (&["list", "--ac"], "write --actor in full"),
        (&["update", "ex-1", "--c"], "unexpected argument '--c'"),
        (&["list", "--a"], "unexpected argument '--a'"),
        (&["create", "--de=x"], "'--deps'"),
    ] {
        refused(argv, OutputMode::Human, expected);
    }

    refused(
        &["--json", "--js", "list"],
        OutputMode::Json,
        "write --json in full",
    );

    let (ns, _) = parsed(&["update", "ex-1", "--cl"]);
    assert!(ns.flag("claim"));
    let (ns, _) = parsed(&["list", "--al"]);
    assert!(ns.flag("all"));

    let (ns, globals) = parsed(&[
        "--actor",
        "alice",
        "create",
        "Task",
        "-d",
        "--act=bob",
        "--offline",
    ]);
    assert_eq!(globals.actor, Some(OsString::from("alice")));
    assert_eq!(text(&ns, "description"), Some("--act=bob".into()));

    let (ns, globals) = parsed(&["--json", "create", "Task", "-d", "--js", "--offline"]);
    assert_eq!(globals.output, OutputMode::Json);
    assert_eq!(text(&ns, "description"), Some("--js".into()));

    let (ns, globals) = parsed(&[
        "--color=never",
        "create",
        "Task",
        "-d",
        "--col=always",
        "--offline",
    ]);
    assert_eq!(globals.color, When::Never);
    assert_eq!(text(&ns, "description"), Some("--col=always".into()));

    let (ns, globals) = parsed(&["--actor=--act", "info"]);
    assert_eq!(ns.spec.id.as_str(), "info");
    assert_eq!(globals.actor, Some(OsString::from("--act")));
}

#[test]
fn missing_fields_value_preserves_trailing_json_flag() {
    for (argv, output) in [
        (&["list", "--fields", "--json"][..], OutputMode::Json),
        (&["claim", "--next", "--fields", "--json"], OutputMode::Json),
        (&["show", "ex-1", "--fields", "--json"], OutputMode::Json),
        (&["list", "--fields", "--", "--json"], OutputMode::Human),
        (
            &["create", "--title", "--", "--unknown", "--json"],
            OutputMode::Json,
        ),
    ] {
        let (_, globals) = usage_with_globals(argv);
        assert_eq!(globals.output, output, "{argv:?}");
    }
}

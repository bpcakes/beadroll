use std::ffi::OsString;

use super::Globals;
use crate::cli::paint::When;
use crate::cli::parse::{Namespace, Page, Parsed, parse};
use crate::commands::OutputMode;

fn args(list: &[&str]) -> Vec<OsString> {
    list.iter().map(OsString::from).collect()
}

fn parsed(list: &[&str]) -> (Namespace, Globals) {
    match parse(&args(list)) {
        Parsed::Command(namespace, globals) => (namespace, globals),
        other => panic!("{list:?}: {other:?}"),
    }
}

fn text(namespace: &Namespace, dest: &str) -> Option<String> {
    namespace
        .text(dest)
        .map(|value| value.to_string_lossy().into_owned())
}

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

    let (ns, globals) = parsed(&["create", "Task", "-d", "--color=always", "--offline"]);
    assert_eq!(globals.color, When::Auto);
    assert_eq!(text(&ns, "description"), Some("--color=always".into()));
    assert!(ns.flag("offline"));

    let (ns, globals) = parsed(&["create", "Task", "-d", "--json", "--offline"]);
    assert_eq!(globals.output, OutputMode::Human);
    assert_eq!(text(&ns, "description"), Some("--json".into()));
    assert!(ns.flag("offline"));

    let (ns, globals) = parsed(&["create", "Task", "-d", "--help", "--offline"]);
    assert_eq!(globals.output, OutputMode::Human);
    assert_eq!(text(&ns, "description"), Some("--help".into()));
    assert!(ns.flag("offline"));

    let (ns, globals) = parsed(&["create", "Task", "-d", "--version", "--offline"]);
    assert_eq!(globals.output, OutputMode::Human);
    assert_eq!(text(&ns, "description"), Some("--version".into()));
    assert!(ns.flag("offline"));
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
    assert!(matches!(
        parse(&args(&["--version"])),
        Parsed::Version(Globals {
            output: OutputMode::Human,
            ..
        })
    ));
    assert!(matches!(
        parse(&args(&["--json", "-V"])),
        Parsed::Version(Globals {
            output: OutputMode::Json,
            ..
        })
    ));
    assert!(matches!(
        parse(&args(&["--version", "--json"])),
        Parsed::Version(Globals {
            output: OutputMode::Json,
            ..
        })
    ));
    assert!(matches!(
        parse(&args(&["--version", "list"])),
        Parsed::Usage(_, _)
    ));
    assert!(matches!(
        parse(&args(&["--json"])),
        Parsed::Help(
            Page::Top,
            Globals {
                output: OutputMode::Json,
                ..
            }
        )
    ));
    assert!(matches!(
        parse(&args(&["create", "--help", "--json"])),
        Parsed::Help(
            Page::Command(spec),
            Globals {
                output: OutputMode::Json,
                ..
            }
        ) if spec.id.as_str() == "create"
    ));
}

#[test]
fn usage_errors_preserve_json_and_color_without_reading_option_values() {
    assert!(matches!(
        parse(&args(&["info", "--actor", "--json"])),
        Parsed::Usage(
            _,
            Globals {
                output: OutputMode::Json,
                ..
            }
        )
    ));
    assert!(matches!(
        parse(&args(&["update", "-d", "--json"])),
        Parsed::Usage(
            _,
            Globals {
                output: OutputMode::Human,
                ..
            }
        )
    ));
    assert!(matches!(
        parse(&args(&["--color=always", "--unknown"])),
        Parsed::Usage(
            _,
            Globals {
                color: When::Always,
                ..
            }
        )
    ));
    assert!(matches!(
        parse(&args(&["--color=sometimes", "list", "--json"])),
        Parsed::Usage(
            _,
            Globals {
                output: OutputMode::Json,
                color: When::Auto,
                ..
            }
        )
    ));
}

#[test]
fn abbreviated_global_flags_are_refused_everywhere() {
    let refused = |argv: &[&str], expected_output: OutputMode, expected_text: &str| match parse(
        &args(argv),
    ) {
        Parsed::Usage(usage, globals) => {
            assert_eq!(globals.output, expected_output, "{argv:?}");
            let message = String::from_utf8_lossy(&usage.message);
            assert!(
                message.contains(expected_text),
                "{argv:?}: expected {expected_text:?} in {message:?}"
            );
        }
        other => panic!("{argv:?}: {other:?}"),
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
    for argv in [
        &["list", "--fields", "--json"][..],
        &["claim", "--next", "--fields", "--json"][..],
        &["show", "ex-1", "--fields", "--json"][..],
    ] {
        assert!(
            matches!(
                parse(&args(argv)),
                Parsed::Usage(
                    _,
                    Globals {
                        output: OutputMode::Json,
                        ..
                    }
                )
            ),
            "{argv:?}"
        );
    }

    assert!(matches!(
        parse(&args(&["list", "--fields", "--", "--json"])),
        Parsed::Usage(
            _,
            Globals {
                output: OutputMode::Human,
                ..
            }
        )
    ));

    assert!(matches!(
        parse(&args(&["create", "--title", "--", "--unknown", "--json"])),
        Parsed::Usage(
            _,
            Globals {
                output: OutputMode::Json,
                ..
            }
        )
    ));
}

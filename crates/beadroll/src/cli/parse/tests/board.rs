use super::{Parsed, os_args, parse, parsed, text, usage, usage_with_globals};
use crate::commands::OutputMode;

#[test]
fn the_offline_prefix_stays_available_beside_longer_option_prefixes() {
    for command in ["post", "reply"] {
        let args = parsed(&[
            "board",
            command,
            "target",
            "Choose",
            "--o",
            "--op",
            "a=A",
            "--opt=b=B",
        ]);
        assert!(args.flag("offline"));
        assert_eq!(super::texts(&args, "option"), ["a=A", "b=B"]);
    }
}

#[test]
fn board_options_reject_a_following_flag_as_their_value() {
    for args in [
        &["read", "--kind", "--all"][..],
        &["pending", "--kind", "--local"],
        &["read", "--channel", "--all"],
        &["read", "--thread", "--local"],
        &["read", "--limit", "--all"],
        &["pending", "--board", "--local"],
        &["pending", "--as", "--all-boards"],
        &["post", "general", "hi", "--ask", "--offline"],
        &["post", "general", "--file", "--offline"],
        &["reply", "ID", "hi", "--to", "--offline"],
        &["resolve", "ID", "--reason", "--offline"],
        &["init", "--remote", "--default"],
        &["init", "URL", "--alias", "--default"],
        &["init", "URL", "--prefix", "--default"],
        &["init", "URL", "--ref", "--default"],
        &["join", "URL", "--handle", "--force"],
        &["join", "URL", "--ssh-command", "--force"],
        &["config", "--default", "--clear-handle"],
        &["leave", "--store", "--forget"],
        &["wait", "ID", "--after", "--local"],
        &["wait", "--timeout", "--local"],
        &["wait", "--interval", "--local"],
        &["wait", "--cursor-file", "--local"],
        &["hook", "codex", "--timeout", "--json"],
    ] {
        let argv = [&["board"][..], args].concat();
        let error = usage(&argv);
        assert!(error.contains(args[args.len() - 2]), "{argv:?}: {error}");
    }
    let (_, globals) = usage_with_globals(&["board", "read", "--kind", "--json"]);
    assert_eq!(globals.output, OutputMode::Json);
    let post = parsed(&["board", "post", "general", "--file=-draft", "--offline"]);
    assert_eq!(text(&post, "file").as_deref(), Some("-draft"));
    assert!(post.flag("offline"));
}

#[test]
fn write_usage_errors_put_the_target_before_the_required_choice() {
    for (command, suffix) in [
        ("post", "<CHANNEL> <TEXT|--file <FILE>>"),
        ("reply", "<THREAD_ID> <TEXT|--file <FILE>|--choose <KEY>>"),
        ("ask", "<THREAD_ID> <HANDLE|--clear>"),
    ] {
        let invalid = parse(&os_args(&["board", command, "target"]));
        let Parsed::Usage(error, _) = invalid else {
            panic!("{invalid:?}");
        };
        let usage = format!("Usage: bead board {command} [OPTIONS] {suffix}");
        assert!(error.usage.starts_with(&usage), "{error:?}");
        let board = crate::cli::spec::find("board").unwrap();
        let sub = crate::cli::spec::find_in(board.subcommands, command).unwrap();
        let page =
            crate::cli::help::page_path(&[board, sub], None, crate::cli::paint::Color::Plain);
        assert!(page.lines().any(|line| line == usage), "{page}");
    }
}

#[test]
fn board_remote_and_reason_forms_cannot_be_combined_or_repeated() {
    for command in ["init", "join"] {
        assert!(usage(&["board", command]).contains("<REMOTE|--remote <URL>>"));
        usage(&["board", command, "one", "--remote", "two"]);
        usage(&["board", command, "--remote", "one", "--remote", "two"]);
    }
    for command in ["resolve", "reopen", "archive", "retract"] {
        usage(&["board", command, "ID", "one", "-r", "two"]);
        usage(&["board", command, "ID", "--reason", "one", "two"]);
        usage(&["board", command, "ID", "-r", "one", "--reason", "two"]);
    }
}

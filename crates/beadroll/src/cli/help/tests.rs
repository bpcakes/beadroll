use super::*;
use crate::cli::paint::Color;
use crate::cli::spec::COMMANDS;

fn board_page(name: &str) -> String {
    let board = crate::cli::spec::find("board").unwrap();
    let child = crate::cli::spec::find_in(board.subcommands, name).unwrap();
    page_path(&[board, child], None, Color::Plain)
}

#[test]
fn board_overview_groups_all_commands_and_examples_at_narrow_widths() {
    let board = crate::cli::spec::find("board").unwrap();
    for width in [20, 40, 80] {
        let text = page(board, Some(width), Color::Plain);
        assert!(text.lines().all(|line| line.len() <= width), "{text}");
        let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
        for child in board.subcommands {
            let name = child.id.as_str();
            assert!(
                words.split_whitespace().any(|token| token == name),
                "{name}: {text}"
            );
        }
        assert!(words.contains("Catch up pending"), "{text}");
        assert!(words.contains("Discuss post CHANNEL TEXT"), "{text}");
        assert!(words.contains("Examples bead board inbox --peek"), "{text}");
        assert!(words.contains("bead board read general"), "{text}");
        assert!(
            words.contains("bead board post general \"Ship today?\" --as alice --ask sam"),
            "{text}"
        );
        assert!(!words.contains("hold claims"), "{text}");
    }
}

#[test]
fn board_help_and_schema_explain_actor_precedence_and_case_handling() {
    let text = board_page("post");
    let schema = crate::cli::schema::run(&["board".into(), "post".into()])
        .unwrap()
        .result();
    let actor =
        beadroll_test_support::json_find(schema.get("global_options").unwrap(), "flag", "--actor");
    let help = actor.get("help").and_then(Value::as_str).unwrap();
    assert!(text.contains(help), "{text}");
    assert!(
        help.contains("--as overrides --actor, which overrides BEAD_ACTOR"),
        "{help}"
    );
    assert!(help.contains("Reads normalize"), "{help}");
    assert!(
        help.contains("Writes and --as require a valid lowercase handle"),
        "{help}"
    );
}

#[test]
fn board_help_explains_defaults_limit_order_and_id_only_output() {
    for name in ["init", "join"] {
        let text = board_page(name);
        assert!(
            text.contains(&format!(
                "Usage: bead board {name} [OPTIONS] <REMOTE|--remote <URL>>"
            )),
            "{text}"
        );
    }
    for (name, defaults) in [
        ("init", &["msg", "refs/beads/board"][..]),
        ("join", &["refs/beads/board"]),
        ("wait", &["30m", "15s"]),
        ("hook", &["8s"]),
        ("inbox", &["30"]),
        ("post", &["fyi"]),
        ("escalate", &["blocker"]),
    ] {
        let text = board_page(name);
        for value in defaults {
            assert!(text.contains(&format!("[default: {value}]")), "{text}");
        }
    }
    let read = board_page("read");
    assert!(read.contains("newest N threads (default 20)"), "{read}");
    assert!(read.contains("oldest first (default unlimited)"), "{read}");
    assert!(board_page("post").contains("print only the thread ID"));
    assert!(board_page("reply").contains("print only the reply ID"));
}

#[test]
fn board_help_describes_the_stream_and_hook_output_exceptions() {
    let board = crate::cli::spec::find("board").unwrap();
    for (name, expected) in [
        ("wait", "one NDJSON record per event with --stream"),
        ("hook", "always uses the agent's notice format"),
    ] {
        let sub = crate::cli::spec::find_in(board.subcommands, name).unwrap();
        let text = page_path(&[board, sub], None, Color::Plain);
        let schema = crate::cli::schema::run(&["board".into(), name.into()])
            .unwrap()
            .result();
        let json = beadroll_test_support::json_find(
            schema.get("global_options").unwrap(),
            "flag",
            "--json",
        );
        let usage = json.get("help").and_then(Value::as_str).unwrap();
        assert!(
            usage.contains(expected) && text.contains(usage),
            "{usage}\n{text}"
        );
    }
}

#[test]
fn every_page_says_what_its_command_does_and_how_to_call_it() {
    for spec in &COMMANDS {
        for width in [None, Some(40), Some(100)] {
            let text = page(spec, width, Color::Plain);
            let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(words.starts_with(spec.help), "{text}");
            assert!(
                text.contains(&format!("Usage: bead {}", spec.id.as_str())),
                "{text}"
            );
            assert!(!text.contains('\u{1b}'), "{text}");
        }
    }
}

#[test]
fn a_coloured_page_differs_only_by_its_colour_codes() {
    let spec = &COMMANDS[3];
    let coloured = page(spec, Some(80), Color::Ansi);
    assert!(coloured.contains("\u{1b}["), "{coloured}");
    let mut plain = String::new();
    let mut escape = false;
    for c in coloured.chars() {
        match (escape, c) {
            (false, '\u{1b}') => escape = true,
            (true, 'm') => escape = false,
            (false, c) => plain.push(c),
            _ => {}
        }
    }
    assert_eq!(plain, page(spec, Some(80), crate::cli::paint::Color::Plain));
}

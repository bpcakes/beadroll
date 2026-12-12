use std::process::{Command, Stdio};
use std::time::Duration;

use beadroll_test_support::{Machine, Run, Sandbox, drain, head, parse_json, uncoloured};

use super::terminal;

const LIMIT: Duration = Duration::from_secs(30);

fn command(machine: &Machine, args: &[&str], (name, value): (&str, &str)) -> Command {
    let mut command = machine.cmd(args).command();
    for colour in [
        "NO_COLOR",
        "FORCE_COLOR",
        "CLICOLOR",
        "CLICOLOR_FORCE",
        "TERM",
    ] {
        command.env_remove(colour);
    }
    command.env(name, value);
    command
}

fn finished(command: Command) -> Run {
    terminal::utf8(terminal::capture(command, LIMIT, LIMIT))
}

fn run_through_pipes(mut command: Command) -> Run {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    finished(command)
}

pub(crate) fn run_on_terminal(mut command: Command) -> (i32, String) {
    let (master, terminal, _) = terminal::open();
    let written = drain(master);
    let input = terminal.try_clone().expect("the terminal, again");
    let output = terminal.try_clone().expect("the terminal, again");
    command.stdin(input).stdout(output).stderr(terminal);
    let status = finished(command).returncode();
    let bytes = written
        .recv_timeout(LIMIT)
        .expect("the terminal reaches its end once bead has exited");
    let out = String::from_utf8_lossy(&bytes).replace("\r\n", "\n");
    (status, out)
}

fn set_up(sandbox: &Sandbox) -> Machine {
    Machine::new(sandbox, "help")
}

#[test]
fn help_on_a_terminal_is_coloured_unless_no_color_and_never_shows_a_code() {
    let sandbox = crate::sandbox();
    let machine = set_up(&sandbox);
    for args in [&["help", "create"][..], &["create", "--help"]] {
        let help = command(&machine, args, ("TERM", "xterm-256color"));
        let (status, out) = run_on_terminal(help);
        assert_eq!(status, 0, "{out}");
        assert!(
            !out.contains("\\x1b["),
            "{args:?} shows a code: {:?}",
            head(&out, 100)
        );
        assert!(
            out.contains('\u{1b}'),
            "{args:?} is not coloured: {:?}",
            head(&out, 100)
        );
        assert!(uncoloured(&out).contains("Usage: bead create"), "{out}");
        let mut plain = command(&machine, args, ("TERM", "xterm-256color"));
        plain.env("NO_COLOR", "1");
        let (status, out) = run_on_terminal(plain);
        assert_eq!(status, 0, "{out}");
        assert!(!out.contains('\u{1b}'), "{args:?}: {:?}", head(&out, 100));
        assert!(out.contains("Usage: bead create"), "{out}");
    }
}

#[test]
fn clicolor_zero_and_a_dumb_terminal_turn_colour_off() {
    let sandbox = crate::sandbox();
    let machine = set_up(&sandbox);
    let args = ["help", "create"];
    let (status, out) = run_on_terminal(command(&machine, &args, ("TERM", "xterm-256color")));
    assert_eq!(status, 0, "{out}");
    assert!(
        out.contains('\u{1b}'),
        "not coloured to begin with: {:?}",
        head(&out, 100)
    );
    let mut clicolor = command(&machine, &args, ("TERM", "xterm-256color"));
    clicolor.env("CLICOLOR", "0");
    let dumb = command(&machine, &args, ("TERM", "dumb"));
    for (name, plain) in [("CLICOLOR=0", clicolor), ("TERM=dumb", dumb)] {
        let (status, out) = run_on_terminal(plain);
        assert_eq!(status, 0, "{name}: {out}");
        assert!(!out.contains('\u{1b}'), "{name}: {:?}", head(&out, 100));
        assert!(out.contains("Usage: bead create"), "{name}: {out}");
    }
}

#[test]
fn forced_colour_reaches_neither_help_text_nor_json() {
    let sandbox = crate::sandbox();
    let machine = set_up(&sandbox);
    let forced = ("FORCE_COLOR", "1");
    let text = run_through_pipes(command(&machine, &["help", "create"], forced));
    assert_eq!(text.returncode(), 0, "{}", text.stderr);
    let stdout = &text.stdout;
    assert!(
        !stdout.contains("\\x1b["),
        "help through a pipe shows escaped colour codes: {:?}",
        head(stdout, 100)
    );
    assert!(!stdout.contains('\u{1b}'), "{:?}", head(stdout, 100));
    assert!(stdout.contains("Usage: bead create"), "{stdout}");
    let as_json = run_through_pipes(command(&machine, &["--json", "help", "create"], forced));
    assert_eq!(as_json.returncode(), 0, "{}", as_json.stderr);
    let document = parse_json(&as_json.stdout).unwrap();
    let page = document["help"].as_str().expect("the help page");
    assert_eq!(
        page.matches('\u{1b}').count(),
        0,
        "--json help carries ANSI codes: {:?}",
        head(page, 100)
    );
    assert!(page.contains("Usage: bead create"), "{page}");
}

use std::process::{Command, Stdio};
use std::time::Duration;

use beadroll_test_support::{Machine, Run, Sandbox, drain, head, uncoloured};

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
    Run::utf8(terminal::capture(command, LIMIT, LIMIT))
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

#[track_caller]
fn assert_plain_help(page: &str, case: impl std::fmt::Debug) {
    assert!(
        !page.contains("\\x1b[") && !page.contains('\u{1b}'),
        "{case:?}: {:?}",
        head(page, 100)
    );
    assert!(page.contains("Usage: bead create"), "{case:?}: {page}");
}

#[track_caller]
fn assert_plain_terminal(command: Command, case: impl std::fmt::Debug) {
    let (status, out) = run_on_terminal(command);
    assert_eq!(status, 0, "{case:?}: {out}");
    assert_plain_help(&out, case);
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
        assert_plain_terminal(plain, args);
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
        assert_plain_terminal(plain, name);
    }
}

#[test]
fn forced_colour_reaches_neither_help_text_nor_json() {
    let sandbox = crate::sandbox();
    let machine = set_up(&sandbox);
    let forced = ("FORCE_COLOR", "1");
    let text = run_through_pipes(command(&machine, &["help", "create"], forced));
    text.assert_ok();
    assert_plain_help(&text.stdout, "pipe");
    let as_json = run_through_pipes(command(&machine, &["--json", "help", "create"], forced));
    let document = as_json.assert_json();
    let page = document["help"].as_str().expect("the help page");
    assert_plain_help(page, "--json");
}

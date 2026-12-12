use std::fs::File;
use std::io::Write as _;
use std::process::{Command, Stdio};
use std::time::Duration;

use beadroll_test_support::{Machine, Run, Sandbox, tail};

use super::terminal;
use crate::fixtures::titles;

fn hung_up_terminal() -> File {
    let (master, terminal, name) = terminal::open();
    drop(master);
    let error = (&terminal).write_all(b"x");
    let error = error.expect_err("a write to a hung-up terminal fails");
    assert_eq!(
        error.raw_os_error(),
        Some(libc::EIO),
        "{}: {error}",
        name.display()
    );
    terminal
}

fn noise(proc: &Run) -> String {
    let stderr = &proc.stderr;
    format!(
        "exit {}, stderr ends: {:?}",
        proc.returncode(),
        tail(stderr, 300)
    )
}

fn run_within(mut command: Command, limit: Duration) -> Run {
    command.stdin(Stdio::null());
    let output = terminal::capture(command, limit, limit);
    Run {
        status: output.status,
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn setup(sandbox: &Sandbox) -> Machine {
    Machine::new(sandbox, "tty").initialized("ex")
}

fn run_bead(machine: &Machine, args: &[&str], stdout: Stdio, stderr: Stdio) -> Run {
    let mut command = machine.cmd(args).command();
    command.stdout(stdout).stderr(stderr);
    run_within(command, Duration::from_secs(30))
}

fn run_with_closed(machine: &Machine, redirection: &str, args: &[&str]) -> Run {
    let mut command = Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(format!("exec \"$0\" \"$@\" {redirection}"))
        .arg(machine.executable())
        .args(args)
        .current_dir(machine.checkout())
        .env_clear()
        .envs(machine.env(None, "codex"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    run_within(command, Duration::from_secs(30))
}

#[test]
fn committed_create_on_a_hung_up_terminal_exits_zero_quietly() {
    let sandbox = crate::sandbox();
    let machine = setup(&sandbox);
    let cases: [&[&str]; 2] = [
        &["create", "made while the terminal was gone"],
        &["create", "made as json", "--json"],
    ];
    for args in cases {
        let terminal = hung_up_terminal();
        let proc = run_bead(&machine, args, Stdio::from(terminal), Stdio::piped());
        let listed = titles(&machine);
        assert!(
            listed.iter().any(|title| title == args[1]),
            "{args:?}: {listed:?}"
        );
        assert!(!proc.crashed(), "{args:?}: {}", noise(&proc));
        assert_eq!(proc.returncode(), 0, "{args:?}: {}", noise(&proc));
    }
}

#[test]
fn read_commands_on_a_hung_up_terminal_exit_zero_quietly() {
    let sandbox = crate::sandbox();
    let machine = setup(&sandbox);
    machine.bead(["create", "something to list"]);
    let cases: [&[&str]; 5] = [
        &["list"],
        &["list", "--json"],
        &[],
        &["export"],
        &["create", "--help"],
    ];
    for args in cases {
        let terminal = hung_up_terminal();
        let proc = run_bead(&machine, args, Stdio::from(terminal), Stdio::piped());
        assert!(!proc.crashed(), "{args:?}: {}", noise(&proc));
        assert!(
            !proc.stderr.contains("Exception ignored"),
            "{args:?}: {}",
            noise(&proc)
        );
        assert_eq!(proc.returncode(), 0, "{args:?}: {}", noise(&proc));
    }
}

#[test]
fn failed_command_on_a_hung_up_terminal_keeps_its_status() {
    let sandbox = crate::sandbox();
    let machine = setup(&sandbox);
    let cases: [(&[&str], i32); 2] = [(&["show", "ex-nope"], 1), (&["no-such-command"], 2)];
    for (args, status) in cases {
        let terminal = hung_up_terminal();
        let errors = terminal.try_clone().expect("the terminal, again");
        let proc = run_bead(&machine, args, Stdio::from(terminal), Stdio::from(errors));
        assert_eq!(
            proc.returncode(),
            status,
            "`bead {}` on a hung-up terminal exited {}, not its own status {status}",
            args.join(" "),
            proc.returncode()
        );
    }
}

#[test]
fn closed_descriptors_do_not_turn_a_committed_create_into_a_crash() {
    let sandbox = crate::sandbox();
    let machine = setup(&sandbox);
    let made = run_with_closed(&machine, ">&-", &["create", "made with stdout closed"]);
    assert_eq!(titles(&machine), ["made with stdout closed"]);
    assert!(!made.crashed(), "{}", noise(&made));
    assert_eq!(made.returncode(), 0, "{}", noise(&made));
    let usage = run_with_closed(&machine, "2>&-", &["no-such-command"]);
    assert_eq!(
        (usage.returncode(), usage.stdout.as_str()),
        (2, ""),
        "a usage error with stderr closed exited {} (USAGE is 2) and wrote {:?} on stdout",
        usage.returncode(),
        usage.stdout
    );
}

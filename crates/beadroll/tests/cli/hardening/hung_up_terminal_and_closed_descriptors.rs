use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use beadroll_test_support::{Drained, Machine, Run, Sandbox, drain, exited_within};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};

fn hung_up_terminal() -> File {
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).expect("a pseudo-terminal");
    grantpt(&master).expect("grantpt");
    unlockpt(&master).expect("unlockpt");
    let name = ptsname(&master, Vec::new()).expect("the terminal's name");
    let name = Path::new(std::ffi::OsStr::from_bytes(name.as_bytes())).to_path_buf();
    let terminal = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(&name)
        .unwrap_or_else(|error| panic!("cannot open the terminal {}: {error}", name.display()));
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
    let from_end = stderr.char_indices().rev().nth(299);
    let start = from_end.map_or(0, |(at, _)| at);
    format!(
        "exit {}, stderr ends: {:?}",
        proc.returncode(),
        &stderr[start..]
    )
}

fn decoded(reader: Option<Drained>) -> String {
    let bytes = reader.map(|read| read.recv().expect("a reader"));
    let bytes = bytes.unwrap_or_default();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn run_within(mut command: Command, limit: Duration) -> Run {
    let mut child = command.stdin(Stdio::null()).spawn().expect("bead starts");
    let stdout = child.stdout.take().map(drain);
    let stderr = child.stderr.take().map(drain);
    let late = exited_within(&mut child, limit).is_none();
    if late {
        let _ = child.kill();
    }
    let status = child.wait().expect("bead's status");
    assert!(!late, "{command:?} ran longer than {limit:?}");
    Run {
        status,
        stdout: decoded(stdout),
        stderr: decoded(stderr),
    }
}

fn setup(sandbox: &Sandbox) -> Machine {
    let machine = Machine::new(sandbox, "tty");
    machine.bead(["init", "--prefix", "ex"]);
    machine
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

fn titles(machine: &Machine) -> Vec<String> {
    let listed = machine.bead(["list", "--all", "--limit", "0"]).unwrap();
    let issues = listed["issues"].as_array().expect("the listed issues");
    issues
        .iter()
        .map(|issue| issue["title"].as_str().expect("a title").to_owned())
        .collect()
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
fn closed_descriptors_do_not_turn_a_committed_create_into_a_traceback() {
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

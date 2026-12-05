use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use beadroll_test_support::{
    Drained, Machine, Run, Sandbox, drain, exited_within, parse_json, uncoloured,
};
use rustix::io::{FdFlags, fcntl_setfd};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};

const LIMIT: Duration = Duration::from_secs(30);

fn command(machine: &Machine, args: &[&str], (name, value): (&str, &str)) -> Command {
    let mut command = machine.cmd(args).command();
    for colour in [
        "NO_COLOR",
        "FORCE_COLOR",
        "CLICOLOR",
        "CLICOLOR_FORCE",
        "PYTHON_COLORS",
        "TERM",
    ] {
        command.env_remove(colour);
    }
    command.env(name, value);
    command
}

fn start(text: &str) -> String {
    text.chars().take(100).collect()
}

fn text(reader: Option<Drained>) -> String {
    let bytes = reader.map(|read| read.recv().expect("a reader"));
    String::from_utf8(bytes.unwrap_or_default()).expect("bead's output is UTF-8")
}

fn finished(mut command: Command) -> Run {
    let mut child = command
        .spawn()
        .unwrap_or_else(|error| panic!("cannot start {command:?}: {error}"));
    drop(command);
    let stdout = child.stdout.take().map(drain);
    let stderr = child.stderr.take().map(drain);
    let Some(status) = exited_within(&mut child, LIMIT) else {
        let _ = child.kill();
        panic!("bead ran longer than {LIMIT:?}");
    };
    Run {
        status,
        stdout: text(stdout),
        stderr: text(stderr),
    }
}

fn run_through_pipes(mut command: Command) -> Run {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    finished(command)
}

pub(crate) fn run_on_terminal(mut command: Command) -> (i32, String) {
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).expect("a pseudo-terminal");
    fcntl_setfd(&master, FdFlags::CLOEXEC).expect("the master closes on exec");
    grantpt(&master).expect("grantpt");
    unlockpt(&master).expect("unlockpt");
    let name = ptsname(&master, Vec::new()).expect("the terminal's name");
    let path = Path::new(OsStr::from_bytes(name.as_bytes()));
    let terminal = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(path)
        .unwrap_or_else(|error| panic!("cannot open the terminal {}: {error}", path.display()));
    let written = drained(master);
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

fn drained(master: OwnedFd) -> Receiver<Vec<u8>> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = File::from(master).read_to_end(&mut bytes);
        let _ = sender.send(bytes);
    });
    receiver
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
            start(&out)
        );
        assert!(
            out.contains('\u{1b}'),
            "{args:?} is not coloured: {:?}",
            start(&out)
        );
        assert!(uncoloured(&out).contains("Usage: bead create"), "{out}");
        let mut plain = command(&machine, args, ("TERM", "xterm-256color"));
        plain.env("NO_COLOR", "1");
        let (status, out) = run_on_terminal(plain);
        assert_eq!(status, 0, "{out}");
        assert!(!out.contains('\u{1b}'), "{args:?}: {:?}", start(&out));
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
        start(&out)
    );
    let mut clicolor = command(&machine, &args, ("TERM", "xterm-256color"));
    clicolor.env("CLICOLOR", "0");
    let dumb = command(&machine, &args, ("TERM", "dumb"));
    for (name, plain) in [("CLICOLOR=0", clicolor), ("TERM=dumb", dumb)] {
        let (status, out) = run_on_terminal(plain);
        assert_eq!(status, 0, "{name}: {out}");
        assert!(!out.contains('\u{1b}'), "{name}: {:?}", start(&out));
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
        start(stdout)
    );
    assert!(!stdout.contains('\u{1b}'), "{:?}", start(stdout));
    assert!(stdout.contains("Usage: bead create"), "{stdout}");
    let as_json = run_through_pipes(command(&machine, &["--json", "help", "create"], forced));
    assert_eq!(as_json.returncode(), 0, "{}", as_json.stderr);
    let document = parse_json(&as_json.stdout).unwrap();
    let page = document["help"].as_str().expect("the help page");
    assert_eq!(
        page.matches('\u{1b}').count(),
        0,
        "--json help carries ANSI codes: {:?}",
        start(page)
    );
    assert!(page.contains("Usage: bead create"), "{page}");
}

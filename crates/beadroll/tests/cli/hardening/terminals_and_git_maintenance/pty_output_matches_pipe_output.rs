use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::time::Duration;

use beadroll_test_support::{
    Drained, Machine, Run, drain, exited_within, scrubbed_env, shell_quoted, uncoloured, within,
};
use rustix::process::{Pid, Signal, kill_process};

use super::script;
use crate::hardening::terminal;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ColorMode {
    Plain,
    Colored,
}

struct Terminal {
    script: Child,
    input: Option<ChildStdin>,
    output: Option<Drained>,
    errors: Option<Drained>,
    holder: Option<Pid>,
    slave: PathBuf,
}

impl Terminal {
    fn open(ready: &Path) -> Terminal {
        let staged = ready.with_extension("staged");
        let line = format!(
            "echo \"$$ $(tty)\" > {staged} && mv {staged} {ready} && exec sleep 3600",
            staged = shell_quoted(staged),
            ready = shell_quoted(ready),
        );
        let env = scrubbed_env();
        let mut child = script(&line, &env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("script starts");
        let mut terminal = Terminal {
            input: child.stdin.take(),
            output: Some(drain(child.stdout.take().expect("script's output"))),
            errors: Some(drain(child.stderr.take().expect("script's errors"))),
            script: child,
            holder: None,
            slave: PathBuf::new(),
        };
        let mut ended = None;
        let signalled = within(Duration::from_secs(30), || {
            if ready.exists() {
                return true;
            }
            ended = terminal.script.try_wait().expect("script's status");
            ended.is_some()
        });
        if !signalled || ended.is_some() {
            let errors = terminal.errors.take().expect("script's errors");
            let errors = errors
                .recv_timeout(Duration::from_secs(5))
                .unwrap_or_default();
            panic!(
                "script gave no terminal ({ended:?}): {}",
                String::from_utf8_lossy(&errors)
            );
        }
        let named = std::fs::read_to_string(ready).expect("the placeholder's note");
        let (pid, slave) = named.trim().split_once(' ').expect("a pid and a terminal");
        let pid = pid.parse().expect("the placeholder's pid");
        terminal.holder = Some(Pid::from_raw(pid).expect("a pid"));
        terminal.slave = PathBuf::from(slave);
        terminal
    }

    fn slave(&self) -> File {
        OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY)
            .open(&self.slave)
            .unwrap_or_else(|error| panic!("{}: {error}", self.slave.display()))
    }

    fn close(mut self) -> Vec<u8> {
        let holder = self.holder.take().expect("an open terminal");
        kill_process(holder, Signal::KILL).expect("the placeholder ends");
        let ended = exited_within(&mut self.script, Duration::from_secs(60));
        assert!(ended.is_some(), "script went on after its terminal closed");
        self.input.take();
        let output = self.output.take().expect("script's output");
        output
            .recv_timeout(Duration::from_secs(60))
            .expect("script's output ends")
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        if let Ok(None) = self.script.try_wait() {
            if let Some(holder) = self.holder.take() {
                let _ = kill_process(holder, Signal::KILL);
            }
            let _ = self.script.kill();
            let _ = self.script.wait();
        }
    }
}

fn raw(c: char) -> bool {
    matches!(
        u32::from(c),
        0x00..=0x09
            | 0x0b..=0x1f
            | 0x7f..=0x9f
            | 0x2028
            | 0x2029
            | 0x200e
            | 0x200f
            | 0x202a..=0x202e
            | 0x2066..=0x2069
    )
}

fn bead(machine: &Machine, args: &[String], env: &BTreeMap<OsString, OsString>) -> Command {
    let mut command = Command::new(machine.executable());
    command
        .args(args)
        .current_dir(machine.checkout())
        .env_clear()
        .envs(env);
    command
}

fn piped(machine: &Machine, args: &[String], env: &BTreeMap<OsString, OsString>) -> Output {
    let mut command = bead(machine, args, env);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let limit = Duration::from_secs(60);
    terminal::capture(command, limit, limit)
}

fn on_terminals(
    machine: &Machine,
    args: &[String],
    env: &BTreeMap<OsString, OsString>,
    ready: &[PathBuf; 2],
) -> Output {
    let out_terminal = Terminal::open(&ready[0]);
    let err_terminal = Terminal::open(&ready[1]);
    let out_slave = out_terminal.slave();
    let mut command = bead(machine, args, env);
    command
        .stdin(out_slave.try_clone().expect("the slave again"))
        .stdout(out_slave)
        .stderr(err_terminal.slave());
    let mut child = command.spawn().expect("bead starts");
    drop(command);
    let status = terminal::wait(&mut child, Duration::from_secs(60));
    Output {
        status,
        stdout: out_terminal.close(),
        stderr: err_terminal.close(),
    }
}

#[test]
fn pty_output_matches_pipe_output_and_escapes_hostile_text() {
    let (sandbox, a) = crate::tracker("a");
    let long = "L".repeat(3000);
    let hostile = [
        "esc\x1b[31mRED\x1b]0;t\x07",
        "c1\u{9b}31m\u{85}",
        "bidi\u{202e}evil\u{2066}x\u{2069}",
        "tab\tX",
        "ls\u{2028}X\u{2029}",
        "cr\rX\x08",
        "nl\nFORGED",
        "\u{5bbd} e\u{301}\u{301} \u{1f469}\u{200d}\u{1f469}\u{200d}\u{1f467}",
        &long,
    ];
    let mut keys: Vec<String> = Vec::new();
    for title in hostile {
        let label = format!("l{}", keys.len());
        let created = a.bead(["create", title, "-d", title, "-l", &label]);
        let created = created.expect("the created issue");
        keys.push(created["id"].as_str().expect("an id").to_owned());
        a.bead(["comments", "add", &keys[keys.len() - 1], title]);
    }
    a.sync();
    a.cmd(["claim", &keys[2]])
        .thread("thr\u{202e}evil\x1b[2J")
        .json();
    let words = |items: &[&str]| items.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>();
    let mut show = words(&["show"]);
    show.extend(keys.iter().cloned());
    let commands = [
        show,
        words(&["list", "--all"]),
        words(&["ready"]),
        words(&["claims"]),
        words(&["log"]),
        words(&["info"]),
        words(&["sync"]),
        words(&["comments", &keys[0]]),
        words(&["show", "ex-nope\x1b[31m"]),
        words(&["bogus\x1b]0;x\x07"]),
    ];
    let modes = [ColorMode::Plain, ColorMode::Colored];
    let runs = commands
        .iter()
        .enumerate()
        .flat_map(|(index, args)| modes.map(|mode| (index, args, mode)));
    for (index, args, mode) in runs {
        let coloured = mode == ColorMode::Colored;
        let label = format!("{:?} coloured={coloured}", &args[..args.len().min(2)]);
        let env = environment(&a, mode);
        let pipe = piped(&a, args, &env);
        let terminals = ["stdout", "stderr"].map(|stream| {
            sandbox
                .root()
                .join(format!("{stream}-{index}-{coloured}.tty"))
        });
        let tty = on_terminals(&a, args, &env, &terminals);
        if coloured && args[0] == "list" {
            assert!(
                tty.stdout.contains(&0x1b),
                "{label}: not coloured on a terminal"
            );
        }
        assert_same_output(&label, pipe, tty);
    }
}

fn assert_same_output(label: &str, pipe: Output, tty: Output) {
    let pipe = Run::utf8(pipe);
    let tty = Run::utf8(tty);
    // macOS repeats the terminal's own \r when a line ends where its buffer fills. A \r that bead
    // wrote would be in the piped output too, and differ there.
    let plain = |text: &str| {
        uncoloured(text)
            .replace("\r\r\n", "\r\n")
            .replace("\r\n", "\n")
    };
    let out = plain(&tty.stdout);
    let err = plain(&tty.stderr);
    assert_eq!(tty.returncode(), pipe.returncode(), "{label}");
    assert_eq!(out, pipe.stdout, "{label}: standard output differs");
    assert_eq!(err, pipe.stderr, "{label}: standard error differs");
    if pipe.returncode() != 0 {
        assert!(out.is_empty(), "{label}: an error wrote to stdout: {out:?}");
        assert!(!err.is_empty(), "{label}");
    }
    let text = out + &err;
    let found: Vec<char> = text.chars().filter(|c| raw(*c)).collect();
    assert_eq!(found, Vec::<char>::new(), "{label}: {text:?}");
    assert!(!text.contains("\nFORGED"), "{label}: {text:?}");
    let run = Run {
        status: tty.status,
        stdout: String::new(),
        stderr: text,
    };
    assert!(!run.crashed(), "{label}: {}", run.stderr);
}

fn environment(machine: &Machine, coloured: ColorMode) -> BTreeMap<OsString, OsString> {
    let mut env = machine.env(None, "codex");
    for colour in ["NO_COLOR", "CLICOLOR", "CLICOLOR_FORCE", "TERM"] {
        env.remove(OsStr::new(colour));
    }
    env.insert("TERM".into(), "xterm-256color".into());
    if coloured != ColorMode::Colored {
        env.insert("NO_COLOR".into(), "1".into());
    }
    env
}

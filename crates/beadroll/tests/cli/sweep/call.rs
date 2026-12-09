use std::fmt;
use std::os::unix::process::ExitStatusExt as _;
use std::process::{ExitStatus, Stdio};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use beadroll_test_support::{Invocation, Json, drain, parse_json};

const HANG_AFTER: Duration = Duration::from_secs(180);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Rc {
    Exit(i32),
    Hang,
}

impl Rc {
    pub(super) fn is(self, status: i32) -> bool {
        self == Rc::Exit(status)
    }
}

impl fmt::Display for Rc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Rc::Exit(status) => write!(f, "{status}"),
            Rc::Hang => f.write_str("HANG"),
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct Step {
    pub(super) step: String,
    pub(super) machine: String,
    pub(super) thread: String,
    pub(super) argv: Vec<String>,
    pub(super) rc: Rc,
    pub(super) code: Option<String>,
    pub(super) ms: u128,
    pub(super) out: Option<Json>,
    pub(super) raw: String,
    pub(super) err: String,
}

impl Step {
    pub(super) fn first(&self) -> Json {
        match &self.out {
            Some(out) if out.truthy() => out[0].clone(),
            _ => Json::Object(Default::default()),
        }
    }
}

pub(super) struct Ran {
    pub(super) rc: Rc,
    pub(super) stdout: String,
    pub(super) stderr: String,
    pub(super) ms: u128,
}

impl Ran {
    pub(super) fn crashed(&self, code: Option<&str>) -> bool {
        self.rc == Rc::Hang
            || code == Some("CRASH")
            || self.stderr.contains("panicked at")
            || matches!(self.rc, Rc::Exit(101 | -6 | -11))
    }
}

pub(super) fn exec(invocation: Invocation<'_>) -> Ran {
    let started = Instant::now();
    let mut command = invocation.command();
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .unwrap_or_else(|error| panic!("cannot start {:?}: {error}", command.get_program()));
    let stdout = drain(child.stdout.take().expect("bead's standard output"));
    let stderr = drain(child.stderr.take().expect("bead's standard error"));
    let deadline = started + HANG_AFTER;
    let finished = received(&stdout, deadline).and_then(|out| {
        let err = received(&stderr, deadline)?;
        let status = exited(&mut child, deadline)?;
        Some((status, out, err))
    });
    let ms = started.elapsed().as_millis();
    let Some((status, out, err)) = finished else {
        let _ = child.kill();
        let _ = child.wait();
        return Ran {
            rc: Rc::Hang,
            stdout: String::new(),
            stderr: "no exit within 180 s".to_owned(),
            ms,
        };
    };
    Ran {
        rc: returncode(status),
        stdout: text(out, "standard output"),
        stderr: text(err, "standard error"),
        ms,
    }
}

fn received(receiver: &Receiver<Vec<u8>>, deadline: Instant) -> Option<Vec<u8>> {
    let left = deadline.saturating_duration_since(Instant::now());
    receiver.recv_timeout(left).ok()
}

fn exited(child: &mut std::process::Child, deadline: Instant) -> Option<ExitStatus> {
    loop {
        if let Some(status) = child.try_wait().expect("bead's status") {
            return Some(status);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn returncode(status: ExitStatus) -> Rc {
    match (status.code(), status.signal()) {
        (Some(code), _) => Rc::Exit(code),
        (None, Some(signal)) => Rc::Exit(-signal),
        (None, None) => panic!("{status:?} has neither an exit code nor a signal"),
    }
}

fn text(bytes: Vec<u8>, stream: &str) -> String {
    String::from_utf8(bytes).unwrap_or_else(|error| panic!("bead's {stream} is not UTF-8: {error}"))
}

pub(super) fn answer(ran: &Ran) -> (Option<Json>, Option<String>) {
    let out = if ran.rc.is(0) && !ran.stdout.trim().is_empty() {
        parse_json(&ran.stdout).ok()
    } else {
        None
    };
    let code = if ran.rc.is(0) || ran.rc == Rc::Hang || ran.stderr.trim().is_empty() {
        None
    } else {
        let reported = parse_json(&ran.stderr).ok();
        let code = reported.and_then(|error| error["error"]["code"].as_str().map(str::to_owned));
        code.or_else(|| {
            let panicked =
                ran.stderr.contains("panicked at") || matches!(ran.rc, Rc::Exit(101 | -6 | -11));
            panicked.then(|| "CRASH".to_owned())
        })
    };
    (out, code)
}

pub(super) fn tail(text: &str, n: usize) -> &str {
    let skip = text.chars().count().saturating_sub(n);
    text.char_indices()
        .nth(skip)
        .map_or("", |(at, _)| &text[at..])
}

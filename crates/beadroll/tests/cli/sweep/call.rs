use std::fmt;
use std::time::{Duration, Instant};

pub(super) use beadroll_test_support::tail;
use beadroll_test_support::{Invocation, Json, ProcessGroup, failure_code, parse_json};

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
    pub(super) code: Option<String>,
    pub(super) crashed: bool,
}

impl Ran {
    pub(super) fn document(&self) -> Option<Json> {
        if self.rc.is(0) && !self.stdout.trim().is_empty() {
            parse_json(&self.stdout).ok()
        } else {
            None
        }
    }
}

pub(super) fn exec(invocation: Invocation<'_>) -> Ran {
    let started = Instant::now();
    let result = invocation
        .spawn(ProcessGroup::Inherited)
        .finish_by(started + HANG_AFTER);
    let ms = started.elapsed().as_millis();
    let Some(run) = result else {
        return Ran {
            rc: Rc::Hang,
            stdout: String::new(),
            stderr: format!("no exit within {} s", HANG_AFTER.as_secs()),
            ms,
            code: None,
            crashed: true,
        };
    };
    let code = if run.status.success() || run.stderr.trim().is_empty() {
        None
    } else {
        failure_code(&run)
    };
    Ran {
        rc: Rc::Exit(run.returncode()),
        crashed: run.crashed() || code.as_deref() == Some("CRASH"),
        stdout: run.stdout,
        stderr: run.stderr,
        ms,
        code,
    }
}

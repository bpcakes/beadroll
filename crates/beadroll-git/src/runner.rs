use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::File;
use std::io::{self, Seek as _, SeekFrom, Write as _};
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::FileExt as _;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

mod wait;

use wait::Running;
pub(crate) use wait::kill;

use crate::cancel::{Cancel, Deadline, Limits};
use crate::env::ConfigCount;
use crate::error::{Error, IoError};
use crate::signal::signal_name;
use crate::text::{strip, strip_ascii};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KillScope {
    Client,
    ProcessGroup,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Env {
    vars: Arc<BTreeMap<OsString, OsString>>,
    dir: Option<PathBuf>,
    tmp: PathBuf,
    pub(crate) limits: Limits,
}

impl Env {
    pub fn new(
        vars: impl IntoIterator<Item = (OsString, OsString)>,
        dir: Option<PathBuf>,
        tmp: PathBuf,
    ) -> Result<Env, Error> {
        let mut vars = vars.into_iter().collect();
        ConfigCount::normalize(&mut vars)?;
        Ok(Env {
            vars: Arc::new(vars),
            dir,
            tmp,
            limits: Limits::default(),
        })
    }

    pub fn var(&self, name: impl AsRef<OsStr>) -> Option<&OsStr> {
        self.vars.get(name.as_ref()).map(OsString::as_os_str)
    }

    pub fn vars(&self) -> &BTreeMap<OsString, OsString> {
        &self.vars
    }

    pub fn tmp(&self) -> &Path {
        &self.tmp
    }

    pub fn with_vars(&self, mut vars: BTreeMap<OsString, OsString>) -> Result<Env, Error> {
        ConfigCount::normalize(&mut vars)?;
        Ok(Env {
            vars: Arc::new(vars),
            ..self.clone()
        })
    }

    pub fn with_tmp(&self, tmp: PathBuf) -> Env {
        Env {
            tmp,
            ..self.clone()
        }
    }

    pub fn with_dir(&self, dir: PathBuf) -> Env {
        Env {
            dir: Some(dir),
            ..self.clone()
        }
    }

    pub fn with_deadline(&self, deadline: Deadline, cancel: Arc<Cancel>) -> Env {
        Env {
            limits: Limits::with_deadline(deadline, cancel),
            ..self.clone()
        }
    }

    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    pub fn deadline(&self) -> Deadline {
        self.limits.deadline
    }

    pub fn cancellation(&self) -> Option<&Arc<Cancel>> {
        self.limits.cancel.as_ref()
    }

    pub(crate) fn command<I, S>(&self, args: I) -> Command
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut command = Command::new("git");
        command.args(args);
        self.configure(&mut command);
        command
    }

    fn configure(&self, command: &mut Command) {
        command.env_clear().envs(self.vars());
        if let Some(dir) = &self.dir {
            command.current_dir(dir);
        }
        detach(command);
    }

    pub fn git<I, S>(&self, args: I) -> Git<'_>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        Git {
            env: self,
            limits: self.limits.clone(),
            args: args.into_iter().map(|a| a.as_ref().to_owned()).collect(),
            input: None,
            timeout: None,
            kill_scope: KillScope::ProcessGroup,
        }
    }
}

#[derive(Debug)]
pub struct Git<'a> {
    env: &'a Env,
    pub(crate) limits: Limits,
    args: Vec<OsString>,
    input: Option<Vec<u8>>,
    timeout: Option<Duration>,
    kill_scope: KillScope,
}

impl Git<'_> {
    pub fn input(mut self, data: impl Into<Vec<u8>>) -> Self {
        self.input = Some(data.into());
        self
    }

    pub fn timeout(mut self, limit: impl Into<Option<Duration>>) -> Self {
        self.timeout = limit.into();
        self
    }

    pub fn reap(mut self, scope: KillScope) -> Self {
        self.kill_scope = scope;
        self
    }

    pub fn run(self) -> Result<Output, Error> {
        self.run_on_start(|| {})
    }

    pub fn run_on_start(self, started: impl FnOnce()) -> Result<Output, Error> {
        self.execute(started)
    }

    pub fn check(self) -> Result<Output, Error> {
        let output = self.execute(|| {})?;
        if output.success() {
            return Ok(output);
        }
        Err(failure(&self.args, &output))
    }

    fn text(self) -> Result<OsString, Error> {
        let output = self.check()?;
        Ok(OsString::from_vec(strip_ascii(&output.stdout).to_vec()))
    }

    pub fn string(self) -> Result<String, Error> {
        Ok(self.text()?.to_string_lossy().into_owned())
    }

    pub(crate) fn has_timeout(&self) -> bool {
        self.timeout.is_some()
    }

    fn execute(&self, started: impl FnOnce()) -> Result<Output, Error> {
        let running = self.start()?;
        started();
        running.finish()
    }

    fn policy(&self) -> RunPolicy<'_> {
        RunPolicy {
            tmp: self.env.tmp(),
            limits: &self.limits,
            timeout: self
                .timeout
                .map(|duration| (duration, self.args.as_slice())),
            max_output: None,
            kill_scope: self.kill_scope,
        }
    }

    pub(crate) fn start(&self) -> Result<Running<'_>, Error> {
        let mut command = self.env.command(&self.args);
        let capture = ProcessCapture::new(self.policy(), &mut command, self.input.as_deref())?;
        Running::start(capture, || {
            command.spawn().map_err(|e| spawn_error(&command, &e))
        })
    }
}

struct RunPolicy<'a> {
    tmp: &'a Path,
    limits: &'a Limits,
    timeout: Option<(Duration, &'a [OsString])>,
    max_output: Option<usize>,
    kill_scope: KillScope,
}

pub struct ProcessCapture<'a> {
    policy: RunPolicy<'a>,
    stdout: File,
    stderr: File,
}

impl<'a> ProcessCapture<'a> {
    /// Apply the explicit environment, detached process group and capped output capture
    /// to a diagnostic command. The environment supplies its deadline and cancellation.
    pub fn prepare(env: &'a Env, command: &mut Command, max_output: usize) -> Result<Self, Error> {
        env.configure(command);
        let policy = RunPolicy {
            tmp: env.tmp(),
            limits: &env.limits,
            timeout: None,
            max_output: Some(max_output),
            kill_scope: KillScope::ProcessGroup,
        };
        Self::new(policy, command, None)
    }

    /// Spawn the prepared command under the shared spawn guard, then wait for and reap it.
    pub fn run(self, spawn: impl FnOnce() -> Result<Child, Error>) -> Result<Output, Error> {
        Running::start(self, spawn)?.finish()
    }

    fn new(
        policy: RunPolicy<'a>,
        command: &mut Command,
        input: Option<&[u8]>,
    ) -> Result<Self, Error> {
        policy.limits.check()?;
        let tmp = policy.tmp;
        let unlinked = || tempfile::tempfile_in(tmp).map_err(|e| Error::Io(IoError::at(&e, tmp)));
        let stdout = unlinked()?;
        let stderr = unlinked()?;
        let stdin = match input {
            Some(data) => {
                let mut file = unlinked()?;
                let written = file
                    .write_all(data)
                    .and_then(|()| file.seek(SeekFrom::Start(0)).map(drop));
                written.map_err(|e| Error::Io(IoError::at(&e, tmp)))?;
                Stdio::from(file)
            }
            None => Stdio::null(),
        };
        let clone = |file: &File| file.try_clone().map_err(|e| Error::Io(IoError::bare(&e)));
        command
            .stdin(stdin)
            .stdout(clone(&stdout)?)
            .stderr(clone(&stderr)?);
        Ok(Self {
            policy,
            stdout,
            stderr,
        })
    }
}

fn seconds(timeout: Duration) -> String {
    let text = format!("{:.3}", timeout.as_secs_f64());
    let text = text.trim_end_matches('0');
    text.strip_suffix('.').unwrap_or(text).to_owned()
}

pub(crate) fn finished(
    status: ExitStatus,
    out: &File,
    err: &File,
    tmp: &Path,
    limits: &Limits,
    max_output: Option<usize>,
) -> Result<Output, Error> {
    let ended = match status.code() {
        Some(code) => Ended::Exit(code),
        None => Ended::Signal(status.signal().unwrap_or_default()),
    };
    let stdout = read_whole(out, tmp, limits, max_output)?;
    let stderr = read_whole(err, tmp, limits, max_output)?;
    if ended != Ended::Exit(0) {
        limits.check()?;
    }
    Ok(Output {
        ended,
        stdout,
        stderr,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    Exit(i32),
    Signal(i32),
}

impl fmt::Display for Ended {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Ended::Exit(code) => write!(f, "{code}"),
            Ended::Signal(signal) => write!(f, "-{signal}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Output {
    pub ended: Ended,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Output {
    pub fn success(&self) -> bool {
        self.ended == Ended::Exit(0)
    }

    pub fn killed(&self) -> bool {
        matches!(self.ended, Ended::Signal(_))
    }

    pub fn failed(&self, args: &[&OsStr]) -> Error {
        let args: Vec<OsString> = args.iter().map(|arg| arg.to_os_string()).collect();
        failure(&args, self)
    }

    pub fn stdout_lines(&self) -> impl Iterator<Item = &[u8]> {
        crate::text::byte_lines(&self.stdout)
    }

    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(strip_ascii(&self.stdout)).into_owned()
    }
}

fn failure(args: &[OsString], output: &Output) -> Error {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut said = strip(&stderr).to_owned();
    if let Ended::Signal(signal) = output.ended {
        let name = signal_name(signal);
        said = if said.is_empty() {
            format!("killed by {name}")
        } else {
            format!("killed by {name}: {said}")
        };
    }
    let command: Vec<String> = args
        .iter()
        .take(2)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    Error::Failed {
        command: command.join(" "),
        said,
    }
}

#[allow(
    unsafe_code,
    reason = "one of the two audited unsafe spots (AGENTS.md): code that runs in the child between fork and exec"
)]
pub(crate) fn detach(command: &mut Command) {
    // SAFETY: the closure runs in the forked child before exec, where only async-signal-safe calls
    // are allowed. It calls setsid(2) and signal(2), both async-signal-safe, and builds an
    // io::Error from errno, which neither allocates nor takes a lock. It touches no memory shared
    // with the parent's other threads.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            // Restore SIGXFSZ default because bead ignores it and signal dispositions survive exec.
            libc::signal(libc::SIGXFSZ, libc::SIG_DFL);
            Ok(())
        });
    }
}

pub fn spawn_error(command: &Command, error: &io::Error) -> Error {
    let missing = command.get_current_dir().filter(|dir| !dir.is_dir());
    Error::Io(IoError::at(
        error,
        missing.unwrap_or_else(|| Path::new(command.get_program())),
    ))
}

fn read_whole(
    file: &File,
    tmp: &Path,
    limits: &Limits,
    max_output: Option<usize>,
) -> Result<Vec<u8>, Error> {
    const CHUNK: usize = 1024 * 1024;
    let io = |e: io::Error| Error::Io(IoError::at(&e, tmp));
    let raw_size = usize::try_from(file.metadata().map_err(io)?.len()).unwrap_or(usize::MAX);
    let size = match max_output {
        Some(cap) => raw_size.min(cap),
        None => raw_size,
    };
    if size > CHUNK {
        limits.check()?;
    }
    let mut data = vec![0; size];
    let mut offset = 0usize;
    while offset < size {
        if offset > 0 {
            limits.check()?;
        }
        let end = size.min(offset + CHUNK);
        file.read_exact_at(&mut data[offset..end], offset as u64)
            .map_err(io)?;
        offset = end;
    }
    Ok(data)
}

pub(super) fn timeout_command(args: &[OsString]) -> String {
    let mut i = 0;
    while args.get(i).is_some_and(|a| a == "-c") {
        i += 2;
    }
    args.get(i)
        .or_else(|| args.first())
        .map(|a| a.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;

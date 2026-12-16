use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::File;
use std::io::{self, Seek as _, SeekFrom, Write as _};
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::FileExt as _;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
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
        command.args(args).env_clear().envs(self.vars());
        if let Some(dir) = &self.dir {
            command.current_dir(dir);
        }
        detach(&mut command);
        command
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

    pub(crate) fn start(&self) -> Result<Running<'_>, Error> {
        self.limits.check()?;
        let tmp = &self.env.tmp;
        let unlinked = || tempfile::tempfile_in(tmp).map_err(|e| Error::Io(IoError::at(&e, tmp)));
        let stdout = unlinked()?;
        let stderr = unlinked()?;
        let stdin = match &self.input {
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
        let mut command = self.env.command(&self.args);
        command
            .stdin(stdin)
            .stdout(clone(&stdout)?)
            .stderr(clone(&stderr)?);
        Running::start(self, command, stdout, stderr)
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
) -> Result<Output, Error> {
    let ended = match status.code() {
        Some(code) => Ended::Exit(code),
        None => Ended::Signal(status.signal().unwrap_or_default()),
    };
    let stdout = read_whole(out, tmp, limits)?;
    let stderr = read_whole(err, tmp, limits)?;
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

pub(crate) fn spawn_error(command: &Command, error: &io::Error) -> Error {
    let missing = command.get_current_dir().filter(|dir| !dir.is_dir());
    Error::Io(IoError::at(error, missing.unwrap_or(Path::new("git"))))
}

fn read_whole(file: &File, tmp: &Path, limits: &Limits) -> Result<Vec<u8>, Error> {
    const CHUNK: usize = 1024 * 1024;
    let io = |e: io::Error| Error::Io(IoError::at(&e, tmp));
    let size = usize::try_from(file.metadata().map_err(io)?.len()).unwrap_or(usize::MAX);
    let mut data = vec![0; size];
    let mut offset = 0usize;
    while offset < size {
        if offset > 0 {
            limits.check_cancel()?;
        }
        let end = size.min(offset + CHUNK);
        file.read_exact_at(&mut data[offset..end], offset as u64)
            .map_err(io)?;
        offset = end;
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_at(dir: Option<PathBuf>, tmp: PathBuf) -> Env {
        let path = std::env::var_os("PATH").unwrap_or_default();
        Env::new([(OsString::from("PATH"), path)], dir, tmp).unwrap()
    }

    #[test]
    fn a_start_directory_that_is_gone_is_named() {
        let (scratch, _) = crate::testing::scratch();
        let gone = scratch.path().join("deleted-worktree");
        let error = env_at(Some(gone), scratch.path().to_path_buf())
            .git(["--version"])
            .run()
            .unwrap_err();
        assert!(error.to_string().contains("deleted-worktree"), "{error}");
    }

    #[test]
    fn a_temporary_directory_that_is_missing_is_named() {
        let (scratch, _) = crate::testing::scratch();
        let missing = scratch.path().join("no-tmp-here");
        let error = env_at(None, missing).git(["--version"]).run().unwrap_err();
        assert!(error.to_string().contains("no-tmp-here"), "{error}");
    }

    #[test]
    fn a_failure_names_the_command_and_what_git_said() {
        let (_dir, scratch) = crate::testing::scratch();
        let error = scratch
            .git(["rev-parse", "--verify", "refs/nothing/here"])
            .check()
            .unwrap_err();
        match error {
            Error::Failed { command, said } => {
                assert_eq!(command, "rev-parse --verify");
                assert!(said.contains("fatal") || said.contains("Needed"), "{said}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn input_reaches_git_and_output_comes_back_whole() {
        let (_dir, scratch) = crate::testing::scratch();
        let sha = scratch
            .git(["hash-object", "--stdin"])
            .input(b"hello\n".to_vec())
            .string()
            .unwrap();
        assert_eq!(sha, "ce013625030ba8dba906f756967f9e9ca394464a");
    }

    #[test]
    fn a_signal_death_reads_killed_by_its_name() {
        let (_dir, shell) = crate::testing::scratch();
        let error = shell
            .git(["-c", "alias.die=!kill -9 $$", "die"])
            .check()
            .unwrap_err();
        let Error::Failed { said, .. } = error else {
            panic!("{error:?}");
        };
        assert!(
            said.contains("SIGKILL") || said.contains("signal"),
            "{said}"
        );
    }

    #[test]
    fn a_signal_ends_git_killed_and_its_own_exit_does_not() {
        let tmp = std::env::temp_dir();
        let (out, err) = (
            tempfile::tempfile_in(&tmp).unwrap(),
            tempfile::tempfile_in(&tmp).unwrap(),
        );
        let none = Limits::default();
        let killed =
            finished(ExitStatus::from_raw(libc::SIGKILL), &out, &err, &tmp, &none).unwrap();
        assert!(killed.killed() && !killed.success());
        let exited = finished(ExitStatus::from_raw(128 << 8), &out, &err, &tmp, &none).unwrap();
        assert!(!exited.killed() && !exited.success());
        assert_eq!(exited.ended, Ended::Exit(128));
        assert_eq!(killed.ended, Ended::Signal(libc::SIGKILL));
        let error = killed.failed(&[OsStr::new("cat-file"), OsStr::new("blob")]);
        assert_eq!(error.to_string(), "git cat-file blob: killed by SIGKILL");
    }

    #[test]
    fn a_timeout_reads_in_seconds_to_the_millisecond() {
        let read = [
            (45.0, "45"),
            (10.0, "10"),
            (100.0, "100"),
            (1.0, "1"),
            (2.5, "2.5"),
            (0.2, "0.2"),
            (0.25, "0.25"),
            (0.1234, "0.123"),
            (0.0, "0"),
        ];
        for (timeout, shown) in read {
            assert_eq!(
                seconds(Duration::from_secs_f64(timeout)),
                shown,
                "{timeout}"
            );
        }
    }

    #[test]
    fn a_missing_git_is_an_io_error_naming_git() {
        let empty = Env::new(
            [(OsString::from("PATH"), OsString::from("/nonexistent"))],
            None,
            std::env::temp_dir(),
        )
        .unwrap();
        let error = empty.git(["--version"]).run().unwrap_err();
        assert_eq!(error.to_string(), "No such file or directory: git");
    }

    #[test]
    fn a_failed_output_read_names_the_capture_directory() {
        let (scratch, _) = crate::testing::scratch();
        let tmp = scratch.path().join("capture-tmp");
        std::fs::create_dir(&tmp).unwrap();
        let path = scratch.path().join("write-only-out");
        std::fs::write(&path, b"stdout").unwrap();
        let write_only = File::options().write(true).open(&path).unwrap();
        let err = tempfile::tempfile_in(&tmp).unwrap();
        let error = finished(
            ExitStatus::from_raw(0),
            &write_only,
            &err,
            &tmp,
            &Limits::default(),
        )
        .unwrap_err();
        let Error::Io(io_error) = error else {
            panic!("{error:?}");
        };
        assert_eq!(io_error.path.as_deref(), Some(tmp.as_path()));
    }
}

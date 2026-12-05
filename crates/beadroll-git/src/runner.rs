//! Runs every git process bead starts. Capture output in unlinked files and wait for git's exit
//! rather than output EOF: hooks and transports may leave background processes holding stderr
//! open. Each git has its own session, away from the caller's terminal. On fetch timeout, kill
//! the process group; a push uses `reap(KillScope::Client)` to kill only the client, allowing the receiver to
//! finish. Ownership settling resolves that uncertain outcome.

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
use std::sync::mpsc;
use std::time::Duration;

use crate::env::ConfigCount;
use crate::error::{Error, IoError};
use crate::signal::signal_name;
use crate::text::{strip, strip_ascii};

/// Which processes are killed when a git invocation ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KillScope {
    /// Git alone, so that a push's receiving side finishes on its own.
    Client,
    /// Git and every helper it started, the default (a fetch).
    ProcessGroup,
}

/// Why [`Git::launch`] gave no output, by whether git started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stopped {
    /// git never started (its output files, its input or its process could not be made), so it
    /// did nothing.
    Unstarted(Error),
    /// git started, and then ran out of time, or its end or its output was lost.
    Started(Error),
}

impl From<Stopped> for Error {
    fn from(stopped: Stopped) -> Error {
        match stopped {
            Stopped::Unstarted(error) | Stopped::Started(error) => error,
        }
    }
}

/// A git process's explicit environment, working directory (`None` inherits the caller's) and
/// output-file directory. The CLI builds the initial environment; [`crate::sync_env`] derives the
/// private repository's environment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Env {
    vars: BTreeMap<OsString, OsString>,
    dir: Option<PathBuf>,
    tmp: PathBuf,
}

impl Env {
    /// An environment starting in `dir`, with output files in `tmp`. A supplied
    /// `GIT_CONFIG_COUNT` is checked and normalized before any command can run.
    pub fn new(
        vars: impl IntoIterator<Item = (OsString, OsString)>,
        dir: Option<PathBuf>,
        tmp: PathBuf,
    ) -> Result<Env, Error> {
        let mut vars = vars.into_iter().collect();
        ConfigCount::normalize(&mut vars)?;
        Ok(Env { vars, dir, tmp })
    }

    /// The variable `name`, if it is set (to anything, the empty string included).
    pub fn var(&self, name: impl AsRef<OsStr>) -> Option<&OsStr> {
        self.vars.get(name.as_ref()).map(OsString::as_os_str)
    }

    /// Every variable.
    pub fn vars(&self) -> &BTreeMap<OsString, OsString> {
        &self.vars
    }

    /// The directory git starts in, when it is not the caller's.
    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    /// Where the files that take git's output are made.
    pub fn tmp(&self) -> &Path {
        &self.tmp
    }

    /// The same directories with new variables checked as in [`Env::new`].
    pub fn with_vars(&self, vars: BTreeMap<OsString, OsString>) -> Result<Env, Error> {
        Self::new(vars, self.dir.clone(), self.tmp.clone())
    }

    /// The same environment and directory with output files made in `tmp`.
    pub fn with_tmp(&self, tmp: PathBuf) -> Env {
        Env {
            vars: self.vars.clone(),
            dir: self.dir.clone(),
            tmp,
        }
    }

    /// The same environment and output files with git starting in `dir`.
    pub fn with_dir(&self, dir: PathBuf) -> Env {
        Env {
            vars: self.vars.clone(),
            dir: Some(dir),
            tmp: self.tmp.clone(),
        }
    }

    /// `git ARGS` in this environment, to adjust and run.
    pub fn git<I, S>(&self, args: I) -> Git<'_>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        Git {
            env: self,
            args: args.into_iter().map(|a| a.as_ref().to_owned()).collect(),
            input: None,
            timeout: None,
            kill_scope: KillScope::ProcessGroup,
        }
    }
}

/// One git invocation: its arguments, what it reads on standard input, how long it may take, and
/// what dies when it takes too long.
#[derive(Debug)]
pub struct Git<'a> {
    env: &'a Env,
    args: Vec<OsString>,
    input: Option<Vec<u8>>,
    timeout: Option<Duration>,
    kill_scope: KillScope,
}

impl Git<'_> {
    /// git reads `data` on its standard input (otherwise `/dev/null`).
    pub fn input(mut self, data: impl Into<Vec<u8>>) -> Self {
        self.input = Some(data.into());
        self
    }

    /// Allows git to run for `limit`, then kills it and returns [`Error::Timeout`]; `None` sets no
    /// limit.
    pub fn timeout(mut self, limit: impl Into<Option<Duration>>) -> Self {
        self.timeout = limit.into();
        self
    }

    /// What a timeout kills: the whole process group by default (for a fetch), or
    /// [`KillScope::Client`] alone for a push.
    pub fn reap(mut self, scope: KillScope) -> Self {
        self.kill_scope = scope;
        self
    }

    /// Runs git and returns its result regardless of exit status.
    pub fn run(self) -> Result<Output, Error> {
        Ok(self.launch()?)
    }

    /// [`Git::run`], with a failure told by whether git started: a git that started may have
    /// done its work (a push that landed) whatever became of its answer.
    pub fn launch(self) -> Result<Output, Stopped> {
        let (output, _) = self.execute()?;
        Ok(output)
    }

    /// Runs git, returning [`Error::Failed`] on unsuccessful exit.
    pub fn check(self) -> Result<Output, Error> {
        let (output, args) = self.execute()?;
        if output.success() {
            return Ok(output);
        }
        Err(failure(&args, &output))
    }

    /// Runs git and returns stdout without surrounding ASCII whitespace. An unsuccessful exit
    /// returns [`Error::Failed`].
    pub fn text(self) -> Result<OsString, Error> {
        let output = self.check()?;
        Ok(OsString::from_vec(strip_ascii(&output.stdout).to_vec()))
    }

    /// The same as [`Git::text`], as a string: git's ids, names and formats are ASCII.
    pub fn string(self) -> Result<String, Error> {
        Ok(self.text()?.to_string_lossy().into_owned())
    }

    /// Whether this git has a time limit.
    pub(crate) fn has_timeout(&self) -> bool {
        self.timeout.is_some()
    }

    /// Where this git's unlinked output files live.
    pub(crate) fn tmp(&self) -> &Path {
        &self.env.tmp
    }

    fn execute(self) -> Result<(Output, Vec<OsString>), Stopped> {
        let (command, out, err) = self.prepare().map_err(Stopped::Unstarted)?;
        let waited = wait_for(command, self.timeout, self.kill_scope)?;
        let Some(status) = waited else {
            let first = self.args.first().map(|a| a.to_string_lossy());
            return Err(Stopped::Started(Error::Timeout {
                command: first.unwrap_or_default().into_owned(),
                seconds: seconds(self.timeout.unwrap_or_default()),
            }));
        };
        Ok((collected(status, &out, &err, &self.env.tmp)?, self.args))
    }

    /// The command that runs this git, its output going to the two unlinked files returned with it.
    pub(crate) fn prepare(&self) -> Result<(Command, File, File), Error> {
        let tmp = &self.env.tmp;
        let unlinked = || tempfile::tempfile_in(tmp).map_err(|e| Error::Io(IoError::at(&e, tmp)));
        let out = unlinked()?;
        let err = unlinked()?;
        let stdin = match &self.input {
            Some(data) => {
                let mut file = unlinked()?;
                let written = file
                    .write_all(data)
                    .and_then(|()| file.seek(SeekFrom::Start(0)).map(drop));
                // the file is unlinked: the directory it is in is the path to name
                written.map_err(|e| Error::Io(IoError::at(&e, tmp)))?;
                Stdio::from(file)
            }
            None => Stdio::null(),
        };
        let clone = |file: &File| file.try_clone().map_err(|e| Error::Io(IoError::bare(&e)));
        let mut command = Command::new("git");
        command
            .args(&self.args)
            .env_clear()
            .envs(&self.env.vars)
            .stdin(stdin)
            .stdout(clone(&out)?)
            .stderr(clone(&err)?);
        if let Some(dir) = &self.env.dir {
            command.current_dir(dir);
        }
        detach(&mut command);
        Ok((command, out, err))
    }
}

/// A timeout as [`Error::Timeout`] gives it: in seconds, to the millisecond and without trailing
/// zeros (`45`, `0.2`), as `BEAD_NET_TIMEOUT` is set.
fn seconds(timeout: Duration) -> String {
    let text = format!("{:.3}", timeout.as_secs_f64());
    let text = text.trim_end_matches('0');
    text.strip_suffix('.').unwrap_or(text).to_owned()
}

/// [`finished`] for a git [`Git::launch`] ran: a failure to read back what it said is
/// [`Stopped::Started`], since git ran and may have done its work.
fn collected(status: ExitStatus, out: &File, err: &File, tmp: &Path) -> Result<Output, Stopped> {
    finished(status, out, err, tmp).map_err(Stopped::Started)
}

/// A completed git's status and captured output, naming `tmp` if reading an unlinked output file
/// fails.
pub(crate) fn finished(
    status: ExitStatus,
    out: &File,
    err: &File,
    tmp: &Path,
) -> Result<Output, Error> {
    let ended = match status.code() {
        Some(code) => Ended::Exit(code),
        None => Ended::Signal(status.signal().unwrap_or_default()),
    };
    Ok(Output {
        ended,
        stdout: read_whole(out, tmp)?,
        stderr: read_whole(err, tmp)?,
    })
}

/// How a git ended: by its own exit, or by a signal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    /// It exited with this status.
    Exit(i32),
    /// This signal ended it.
    Signal(i32),
}

impl fmt::Display for Ended {
    /// The status, or minus the signal: what a message about the end of a git has always said.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Ended::Exit(code) => write!(f, "{code}"),
            Ended::Signal(signal) => write!(f, "-{signal}"),
        }
    }
}

/// A git result: how it ended, plus captured output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Output {
    /// How git ended.
    pub ended: Ended,
    /// Its standard output.
    pub stdout: Vec<u8>,
    /// Its standard error.
    pub stderr: Vec<u8>,
}

impl Output {
    /// Whether git exited with status 0.
    pub fn success(&self) -> bool {
        self.ended == Ended::Exit(0)
    }

    /// Whether a signal ended git rather than its own exit: a failure that says nothing of what
    /// git was reading, since something outside it (an OOM killer, say) cut it short.
    pub fn killed(&self) -> bool {
        matches!(self.ended, Ended::Signal(_))
    }

    /// The [`Error::Failed`] [`Git::check`] gives when `git ARGS` answered with this output.
    pub fn failed(&self, args: &[&OsStr]) -> Error {
        let args: Vec<OsString> = args.iter().map(|arg| arg.to_os_string()).collect();
        failure(&args, self)
    }

    /// Stdout with surrounding ASCII whitespace removed, decoded with replacement for invalid
    /// UTF-8.
    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(strip_ascii(&self.stdout)).into_owned()
    }

    /// What [`Git::text`] gives when `git ARGS` answered with this output: standard output without
    /// the ASCII whitespace at either end, or [`Error::Failed`] naming the command.
    pub fn checked_text(self, args: &[&str]) -> Result<OsString, Error> {
        if !self.success() {
            let args: Vec<OsString> = args.iter().map(OsString::from).collect();
            return Err(failure(&args, &self));
        }
        Ok(OsString::from_vec(strip_ascii(&self.stdout).to_vec()))
    }
}

/// The error from a failed git: its first two arguments, followed by its diagnostic or
/// terminating signal.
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

/// Starts `command` and waits for it: `Some(status)`, or `None` when it took longer than `timeout`
/// and was killed (its group with [`KillScope::ProcessGroup`], else the client alone) and
/// then reaped. A failure is [`Stopped::Started`] once git is spawned.
fn wait_for(
    mut command: Command,
    timeout: Option<Duration>,
    kill_scope: KillScope,
) -> Result<Option<ExitStatus>, Stopped> {
    // The waiter exists before git does, so that a git is never started without someone to reap it:
    // a blocking wait on its own thread, not a loop of sleeps.
    let (give, child_slot) = mpsc::channel::<Child>();
    let (tell, done) = mpsc::channel::<io::Result<ExitStatus>>();
    let waiter = std::thread::Builder::new()
        .name("git-waiter".into())
        .spawn(move || {
            if let Ok(mut child) = child_slot.recv() {
                let _ = tell.send(child.wait());
            }
        })
        .map_err(|e| Stopped::Unstarted(Error::Io(IoError::bare(&e))))?;
    let child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            drop(give);
            let _ = waiter.join();
            return Err(Stopped::Unstarted(spawn_error(&command, &error)));
        }
    };
    let pid = child.id();
    drop(command); // our copies of git's output files and input go now
    let gone = || {
        Error::Io(IoError::bare(&io::Error::other(
            "the git waiter thread is gone",
        )))
    };
    if give.send(child).is_err() {
        return Err(Stopped::Started(gone()));
    }
    let status = match timeout.map(|limit| done.recv_timeout(limit)) {
        None => done.recv(),
        Some(Ok(status)) => Ok(status),
        Some(Err(mpsc::RecvTimeoutError::Disconnected)) => Err(mpsc::RecvError),
        Some(Err(mpsc::RecvTimeoutError::Timeout)) => {
            kill(pid, kill_scope);
            let _ = done.recv(); // dead now: reaped, so it leaves no zombie
            let _ = waiter.join();
            return Ok(None);
        }
    };
    let _ = waiter.join();
    let status = status.map_err(|_| Stopped::Started(gone()))?;
    status
        .map(Some)
        .map_err(|e| Stopped::Started(Error::Io(IoError::bare(&e))))
}

/// Kills git (with [`KillScope::ProcessGroup`], its whole process group: git and every helper it
/// started) after a timeout, or when one nothing waited for is dropped (a session ended, a git run
/// alongside). Already gone is fine.
pub(crate) fn kill(pid: u32, scope: KillScope) {
    let Some(pid) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    else {
        return;
    };
    let signal = rustix::process::Signal::KILL;
    let _ = match scope {
        KillScope::ProcessGroup => rustix::process::kill_process_group(pid, signal),
        KillScope::Client => rustix::process::kill_process(pid, signal),
    };
}

/// Gives the child a separate session and restores the default SIGXFSZ action before exec.
///
/// setsid detaches git and helpers from the caller's process group and controlling terminal,
/// prevents terminal prompts and confines fetch-timeout killing to git's group. Do not call
/// process_group(0) first, because a group leader cannot call setsid. Bead ignores SIGXFSZ and
/// that disposition survives exec, so restoring it ensures git dies when it exceeds the file-size
/// limit.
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
            libc::signal(libc::SIGXFSZ, libc::SIG_DFL);
            Ok(())
        });
    }
}

/// An OS error from starting `command`: a directory to start in that is gone (a deleted worktree)
/// fails the spawn as a missing `git` would, so name what is missing.
pub(crate) fn spawn_error(command: &Command, error: &io::Error) -> Error {
    let missing = command.get_current_dir().filter(|dir| !dir.is_dir());
    Error::Io(IoError::at(error, missing.unwrap_or(Path::new("git"))))
}

/// Reads `file` (an unlinked file in `tmp`) from the start without changing the shared offset,
/// allowing surviving git children to keep appending.
fn read_whole(file: &File, tmp: &Path) -> Result<Vec<u8>, Error> {
    let io = |e: io::Error| Error::Io(IoError::at(&e, tmp));
    let size = file.metadata().map_err(io)?.len();
    let mut data = vec![0; usize::try_from(size).unwrap_or(usize::MAX)];
    file.read_exact_at(&mut data, 0).map_err(io)?;
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An `Env` on the test's own `PATH`, starting git in `dir` with its temporary files in `tmp`.
    fn env_at(dir: Option<PathBuf>, tmp: PathBuf) -> Env {
        let path = std::env::var_os("PATH").unwrap_or_default();
        Env::new([(OsString::from("PATH"), path)], dir, tmp).unwrap()
    }

    /// A directory to start git in that is gone (a deleted worktree) is named, not `git`, which a
    /// spawn's "No such file or directory" would otherwise blame.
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

    /// A temporary directory git's output cannot go to is named in the error, as every OS error is.
    #[test]
    fn a_temporary_directory_that_is_missing_is_named() {
        let (scratch, _) = crate::testing::scratch();
        let missing = scratch.path().join("no-tmp-here");
        let error = env_at(None, missing).git(["--version"]).run().unwrap_err();
        assert!(error.to_string().contains("no-tmp-here"), "{error}");
    }

    /// A failure says whether git started: one whose output files or process could not be made
    /// never ran, and one that ran out of time did.
    #[test]
    fn a_run_tells_a_git_that_never_started_from_one_that_did() {
        let (scratch, _) = crate::testing::scratch();
        let tmp = scratch.path().to_path_buf();
        let nowhere = [(OsString::from("PATH"), OsString::from("/nonexistent"))];
        let unstarted = [
            env_at(None, scratch.path().join("no-tmp-here")),
            env_at(Some(scratch.path().join("deleted-worktree")), tmp.clone()),
            Env::new(nowhere, None, tmp.clone()).unwrap(),
        ];
        for env in &unstarted {
            let stopped = env.git(["--version"]).launch().unwrap_err();
            assert!(
                matches!(stopped, Stopped::Unstarted(Error::Io(_))),
                "{stopped:?}"
            );
        }
        let stopped = env_at(None, tmp)
            .git(["-c", "alias.stall=!sleep 5", "stall"])
            .timeout(Duration::from_millis(100))
            .launch()
            .unwrap_err();
        assert!(
            matches!(stopped, Stopped::Started(Error::Timeout { .. })),
            "{stopped:?}"
        );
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
        let shell = Env::new(
            [(OsString::from("PATH"), OsString::from("/usr/bin:/bin"))],
            None,
            std::env::temp_dir(),
        )
        .unwrap();
        let error = shell
            .git(["-c", "alias.die=!kill -9 $$", "die"])
            .check()
            .unwrap_err();
        let Error::Failed { said, .. } = error else {
            panic!("{error:?}");
        };
        // git reports its alias's death itself, or dies of the same signal.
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
        // wait statuses: a signal in the low bits, an exit code in the next byte
        let killed = finished(ExitStatus::from_raw(libc::SIGKILL), &out, &err, &tmp).unwrap();
        assert!(killed.killed() && !killed.success());
        let exited = finished(ExitStatus::from_raw(128 << 8), &out, &err, &tmp).unwrap();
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

    /// Output git wrote that cannot be read back is a failure after git started, so a caller
    /// keeps what a push that may have landed needs; it names the capture directory.
    #[test]
    fn a_failed_output_read_names_the_capture_directory() {
        let (scratch, _) = crate::testing::scratch();
        let tmp = scratch.path().join("capture-tmp");
        std::fs::create_dir(&tmp).unwrap();
        let path = scratch.path().join("write-only-out");
        std::fs::write(&path, b"stdout").unwrap();
        let write_only = File::options().write(true).open(&path).unwrap();
        let err = tempfile::tempfile_in(&tmp).unwrap();
        let stopped = collected(ExitStatus::from_raw(0), &write_only, &err, &tmp).unwrap_err();
        let Stopped::Started(Error::Io(io_error)) = stopped else {
            panic!("{stopped:?}");
        };
        assert_eq!(io_error.path.as_deref(), Some(tmp.as_path()));
    }
}

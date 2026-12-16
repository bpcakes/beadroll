use std::ffi::OsStr;
use std::io::{BufRead as _, BufReader, ErrorKind, Write as _};
use std::os::fd::AsFd;
use std::process::{Child, ChildStdin, ChildStdout, Stdio};

use rustix::event::PollFlags;
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};

use crate::cancel::{Limits, spawn_guard};
use crate::runner::{Env, kill};
use crate::{Error, KillScope};

const LINE_LIMIT: usize = 4096;
const WRITE_CHUNK: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SessionError {
    #[error("the git helper could not start or its reply was incomplete or malformed")]
    Broken,
    #[error("operation deadline expired")]
    Timeout,
    #[error("operation cancelled")]
    Cancelled,
}

impl From<Error> for SessionError {
    fn from(error: Error) -> Self {
        match error {
            Error::Cancelled => Self::Cancelled,
            Error::DeadlineExceeded | Error::Timeout { .. } => Self::Timeout,
            _ => Self::Broken,
        }
    }
}

macro_rules! git_client {
    ($name:ident, $($arg:literal),+ $(,)?) => {
        #[derive(Debug)]
        pub struct $name {
            session: $crate::session::Session,
        }

        impl $name {
            pub fn new(env: &$crate::Env) -> Self {
                Self {
                    session: $crate::session::Session::new(env, &[$($arg),+]),
                }
            }

            pub fn start(&mut self) -> Result<(), $crate::SessionError> {
                self.session.start()
            }

            pub fn stop(&mut self) {
                self.session.stop();
            }
        }
    };
}

pub(crate) use git_client;

#[derive(Debug)]
pub(crate) struct Session {
    env: Env,
    args: &'static [&'static str],
    process: Option<Process>,
}

impl Session {
    pub(crate) fn new(env: &Env, args: &'static [&'static str]) -> Self {
        Self {
            env: env.clone(),
            args,
            process: None,
        }
    }

    pub(crate) fn check(&mut self) -> Result<(), SessionError> {
        if let Err(error) = self.env.check() {
            self.stop();
            return Err(error.into());
        }
        Ok(())
    }

    fn process(&mut self) -> Result<&mut Process, SessionError> {
        self.check()?;
        match &mut self.process {
            Some(process) => Ok(process),
            slot @ None => Ok(slot.insert(Process::start(&self.env, self.args)?)),
        }
    }

    pub(crate) fn start(&mut self) -> Result<(), SessionError> {
        self.process().map(|_| ())
    }

    pub(crate) fn stop(&mut self) {
        self.process = None;
    }

    pub(crate) fn tmp(&self) -> &std::path::Path {
        self.env.tmp()
    }

    pub(crate) fn request<T>(
        &mut self,
        ask: impl FnOnce(&mut Process) -> Result<T, SessionError>,
    ) -> Result<T, SessionError> {
        let reply = ask(self.process()?);
        if reply.is_err() {
            self.stop();
            self.check()?;
        }
        reply
    }

    #[cfg(test)]
    pub(crate) fn pid(&self) -> Option<rustix::process::Pid> {
        self.process
            .as_ref()
            .map(|process| rustix::process::Pid::from_child(&process.child))
    }

    #[cfg(test)]
    pub(crate) fn use_process(&mut self, process: Process) {
        self.process = Some(process);
    }
}

#[derive(Debug)]
pub(crate) struct Process {
    limits: Limits,
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

enum Reply {
    Line,
    Bytes(usize),
}

fn nonblocking(fd: &impl AsFd) -> Result<(), SessionError> {
    let flags = fcntl_getfl(fd).map_err(|_| SessionError::Broken)?;
    fcntl_setfl(fd, flags | OFlags::NONBLOCK).map_err(|_| SessionError::Broken)
}

impl Process {
    pub(crate) fn start<I, S>(env: &Env, args: I) -> Result<Self, SessionError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        env.check()?;
        let errors = tempfile::tempfile_in(env.tmp()).map_err(|_| SessionError::Broken)?;
        let mut command = env.command(args);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(errors);
        let mut child = {
            let _spawn = spawn_guard();
            env.check()?;
            command.spawn().map_err(|_| SessionError::Broken)?
        };
        let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
            end(&mut child);
            return Err(SessionError::Broken);
        };
        let process = Self {
            limits: env.limits.clone(),
            child,
            input,
            output: BufReader::new(output),
        };
        if !process.limits.is_unbounded() {
            nonblocking(&process.input)?;
            nonblocking(process.output.get_ref())?;
        }
        Ok(process)
    }

    pub(crate) fn send(&mut self, mut data: &[u8]) -> Result<(), SessionError> {
        while !data.is_empty() {
            self.limits.check()?;
            match self.input.write(&data[..data.len().min(WRITE_CHUNK)]) {
                Ok(0) => return Err(SessionError::Broken),
                Ok(written) => data = &data[written..],
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    self.limits.wait(&self.input, PollFlags::OUT)?;
                }
                Err(_) => return Err(SessionError::Broken),
            }
        }
        Ok(())
    }

    pub(crate) fn line(&mut self) -> Result<Vec<u8>, SessionError> {
        self.receive(Reply::Line)
    }

    pub(crate) fn exact(&mut self, size: u64) -> Result<Vec<u8>, SessionError> {
        self.receive(Reply::Bytes(
            size.try_into().map_err(|_| SessionError::Broken)?,
        ))
    }

    fn receive(&mut self, reply: Reply) -> Result<Vec<u8>, SessionError> {
        let limit = match reply {
            Reply::Line => LINE_LIMIT,
            Reply::Bytes(size) => size,
        };
        let mut data = Vec::new();
        while data.len() < limit {
            self.limits.check()?;
            let buffer = match self.output.fill_buf() {
                Ok([]) => return Err(SessionError::Broken),
                Ok(buffer) => buffer,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    self.limits.wait(self.output.get_ref(), PollFlags::IN)?;
                    continue;
                }
                Err(_) => return Err(SessionError::Broken),
            };
            let count = buffer.len().min(limit - data.len());
            let part = &buffer[..count];
            if let Reply::Line = reply
                && let Some(at) = part.iter().position(|byte| *byte == b'\n')
            {
                data.extend_from_slice(&part[..at]);
                self.output.consume(at + 1);
                return Ok(data);
            }
            data.extend_from_slice(part);
            self.output.consume(count);
        }
        match reply {
            Reply::Bytes(_) => Ok(data),
            Reply::Line => Err(SessionError::Broken),
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        end(&mut self.child);
    }
}

fn end(child: &mut Child) {
    kill(child.id(), KillScope::ProcessGroup);
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use beadroll_test_support::{alongside, wait_until};

    use super::*;
    use crate::testing::{assert_reaped, git_script};
    use crate::{Cancel, Deadline};

    #[test]
    fn a_full_input_pipe_can_be_cancelled_mid_request() {
        let home = tempfile::tempdir().unwrap();
        let env = git_script(home.path(), "read -r header; : > ready; kill -STOP $$");
        let cancel = Arc::new(Cancel::new().unwrap());
        let env = env.with_deadline(
            Deadline::after(Duration::from_secs(30)),
            Arc::clone(&cancel),
        );
        let mut session = Session::new(&env, &["mktree", "--batch"]);
        session.start().unwrap();
        let pid = session.pid().unwrap();
        let data = vec![b'x'; 4 * 1024 * 1024];
        let sending = std::sync::atomic::AtomicBool::new(false);
        let (result, ()) = alongside(
            || {
                session.request(|process| {
                    process.send(b"header\n")?;
                    wait_until("git to stop reading", Duration::from_secs(10), || {
                        home.path().join("ready").exists()
                    });
                    sending.store(true, std::sync::atomic::Ordering::Release);
                    process.send(&data)
                })
            },
            |finished| {
                wait_until("writer to enter send", Duration::from_secs(10), || {
                    finished() || sending.load(std::sync::atomic::Ordering::Acquire)
                });
                std::thread::sleep(Duration::from_millis(50));
                cancel.cancel();
            },
        );
        assert_eq!(result, Err(SessionError::Cancelled));
        assert!(session.pid().is_none());
        assert_reaped(pid);
        assert_eq!(session.start(), Err(SessionError::Cancelled));
    }

    #[test]
    fn a_full_nonblocking_pipe_reports_broken_when_the_child_exits() {
        let home = tempfile::tempdir().unwrap();
        let env = git_script(home.path(), "read -r header; exit 0");
        let cancel = Arc::new(Cancel::new().unwrap());
        let env = env.with_deadline(Deadline::after(Duration::from_secs(30)), cancel);
        let mut session = Session::new(&env, &["mktree", "--batch"]);
        session.start().unwrap();
        let pid = session.pid().unwrap();
        let data = vec![b'x'; 4 * 1024 * 1024];
        let result = session.request(|process| {
            process.send(b"header\n")?;
            process.send(&data)
        });
        assert_eq!(result, Err(SessionError::Broken));
        assert!(session.pid().is_none());
        assert_reaped(pid);
    }

    #[test]
    fn an_incomplete_reply_times_out_and_reaps_the_helper() {
        let home = tempfile::tempdir().unwrap();
        let env = git_script(home.path(), "printf 'first\\npar'; read -r more");
        let cancel = Arc::new(Cancel::new().unwrap());
        let warm = env.with_deadline(
            Deadline::after(Duration::from_secs(30)),
            Arc::clone(&cancel),
        );
        let mut session = Session::new(&warm, &["cat-file", "--batch-command"]);
        assert_eq!(session.request(Process::line).unwrap(), b"first");
        let pid = session.pid().unwrap();
        let short = Deadline::after(Duration::from_millis(200));
        session.env = env.with_deadline(short, cancel);
        if let Some(process) = session.process.as_mut() {
            process.limits = session.env.limits.clone();
        }
        assert_eq!(
            session.request(|process| process.exact(7)),
            Err(SessionError::Timeout)
        );
        assert!(session.pid().is_none());
        assert_reaped(pid);
        assert_eq!(session.start(), Err(SessionError::Timeout));
    }

    #[test]
    fn a_completed_reply_is_preserved_even_if_cancelled_before_returning() {
        let home = tempfile::tempdir().unwrap();
        let env = git_script(home.path(), "printf 'done\\n'; read -r more");
        let cancel = Arc::new(Cancel::new().unwrap());
        let limited = env.with_deadline(
            Deadline::after(Duration::from_secs(30)),
            Arc::clone(&cancel),
        );
        let mut session = Session::new(&limited, &["cat-file", "--batch-command"]);
        let reply = session.request(|process| {
            let line = process.line()?;
            cancel.cancel();
            Ok(line)
        });
        assert_eq!(reply, Ok(b"done".to_vec()));
        assert_eq!(session.request(Process::line), Err(SessionError::Cancelled));
    }

    #[test]
    fn a_session_answers_question_after_question_and_is_reaped_when_dropped() {
        let (_dir, scratch) = crate::testing::scratch();
        let mut session = Session::new(&scratch, &["hash-object", "--stdin-paths"]);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("hello");
        std::fs::write(&file, b"hello\n").unwrap();
        let mut request = file.as_os_str().as_encoded_bytes().to_vec();
        request.push(b'\n');
        for _ in 0..3 {
            let reply = session.request(|process| {
                process.send(&request)?;
                process.line()
            });
            assert_eq!(reply.unwrap(), b"ce013625030ba8dba906f756967f9e9ca394464a");
        }
        let pid = session.pid().unwrap();
        drop(session);
        crate::testing::assert_reaped(pid);
    }

    #[test]
    fn a_git_that_dies_answers_nothing() {
        let (_dir, scratch) = crate::testing::scratch();
        let mut session = Session::new(&scratch, &["hash-object", "--stdin-paths"]);
        session.start().unwrap();
        let pid = session.pid().unwrap();
        let reply = session.request(|process| {
            process.send(b"/nonexistent/bead/file\n")?;
            process.line()
        });
        assert_eq!(reply, Err(SessionError::Broken));
        assert!(session.pid().is_none());
        crate::testing::assert_reaped(pid);
        session.start().unwrap();
        assert!(session.pid().is_some());
    }

    #[test]
    fn an_oversized_line_poisons_and_reaps_the_session() {
        let (_dir, scratch) = crate::testing::scratch();
        let long = "a".repeat(LINE_LIMIT + 128);
        let mut session = Session::new(&scratch, &["--version"]);
        session.use_process(
            Process::start(&scratch, ["rev-parse", "--sq-quote", long.as_str()]).unwrap(),
        );
        let pid = session.pid().unwrap();
        assert_eq!(session.request(Process::line), Err(SessionError::Broken));
        assert!(session.pid().is_none());
        crate::testing::assert_reaped(pid);
        assert!(
            session
                .request(Process::line)
                .unwrap()
                .starts_with(b"git version ")
        );
    }

    #[test]
    fn a_git_that_cannot_start_is_a_broken_session() {
        let empty = Env::new(
            [(
                std::ffi::OsString::from("PATH"),
                std::ffi::OsString::from("/nonexistent"),
            )],
            None,
            std::env::temp_dir(),
        )
        .unwrap();
        let mut session = Session::new(&empty, &["cat-file", "--batch"]);
        assert_eq!(session.start(), Err(SessionError::Broken));
        assert_eq!(session.request(Process::line), Err(SessionError::Broken));
        assert!(session.pid().is_none());
    }
}

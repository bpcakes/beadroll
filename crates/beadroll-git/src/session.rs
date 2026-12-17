use std::ffi::OsStr;
use std::io::{BufRead as _, BufReader, ErrorKind, Read as _, Write as _};
use std::os::fd::AsFd;
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
#[cfg(test)]
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use rustix::event::PollFlags;
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};

use crate::cancel::{Limits, spawn_guard};
use crate::runner::{Env, kill};
use crate::{Error, KillScope};

const LINE_LIMIT: usize = 4096;
const READ_CHUNK: usize = 64 * 1024;
const PREALLOC_LIMIT: usize = 1024 * 1024;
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
        if self.process.is_none() {
            match Process::start(&self.env, self.args) {
                Ok(process) => self.process = Some(process),
                Err(error) => {
                    self.check()?;
                    return Err(error);
                }
            }
        }
        self.process.as_mut().ok_or(SessionError::Broken)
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
        let reply = self.process().and_then(ask);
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
    #[cfg(test)]
    blocked_writes: Option<Arc<AtomicUsize>>,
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
            #[cfg(test)]
            blocked_writes: None,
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
                    #[cfg(test)]
                    if let Some(counter) = &self.blocked_writes {
                        counter.fetch_add(1, Ordering::Release);
                    }
                    self.limits.wait(&self.input, PollFlags::OUT)?;
                }
                Err(_) => return Err(SessionError::Broken),
            }
        }
        Ok(())
    }

    pub(crate) fn line(&mut self) -> Result<Vec<u8>, SessionError> {
        let mut data = Vec::new();
        while data.len() < LINE_LIMIT {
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
            let count = buffer.len().min(LINE_LIMIT - data.len());
            let part = &buffer[..count];
            if let Some(at) = part.iter().position(|byte| *byte == b'\n') {
                data.extend_from_slice(&part[..at]);
                self.output.consume(at + 1);
                return Ok(data);
            }
            data.extend_from_slice(part);
            self.output.consume(count);
        }
        Err(SessionError::Broken)
    }

    pub(crate) fn exact(&mut self, size: u64) -> Result<Vec<u8>, SessionError> {
        let size: usize = size.try_into().map_err(|_| SessionError::Broken)?;
        let mut data = Vec::with_capacity(size.min(PREALLOC_LIMIT));
        let mut filled = 0;
        while filled < size {
            self.limits.check()?;
            let target = (filled + READ_CHUNK).min(size);
            if data.len() < target {
                data.resize(target, 0);
            }
            match self.output.read(&mut data[filled..target]) {
                Ok(0) => return Err(SessionError::Broken),
                Ok(read) => filled += read,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    self.limits.wait(self.output.get_ref(), PollFlags::IN)?;
                }
                Err(_) => return Err(SessionError::Broken),
            }
        }
        Ok(data)
    }

    pub(crate) fn stream_exact(
        &mut self,
        mut remaining: u64,
        mut sink: impl FnMut(&[u8]),
    ) -> Result<(), SessionError> {
        let mut buf = vec![0u8; READ_CHUNK];
        while remaining > 0 {
            self.limits.check()?;
            let want = usize::try_from(remaining.min(READ_CHUNK as u64)).unwrap_or(READ_CHUNK);
            match self.output.read(&mut buf[..want]) {
                Ok(0) => return Err(SessionError::Broken),
                Ok(read) => {
                    sink(&buf[..read]);
                    remaining -= read as u64;
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    self.limits.wait(self.output.get_ref(), PollFlags::IN)?;
                }
                Err(_) => return Err(SessionError::Broken),
            }
        }
        Ok(())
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
mod tests;

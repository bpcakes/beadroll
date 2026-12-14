use std::ffi::OsStr;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};

use crate::KillScope;
use crate::runner::{Env, kill};

const LINE_LIMIT: u64 = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the git helper could not start or its reply was incomplete or malformed")]
pub struct BrokenSession;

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

            pub fn start(&mut self) -> Result<(), $crate::BrokenSession> {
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

    fn process(&mut self) -> Result<&mut Process, BrokenSession> {
        match &mut self.process {
            Some(process) => Ok(process),
            slot @ None => Ok(slot.insert(Process::start(&self.env, self.args)?)),
        }
    }

    pub(crate) fn start(&mut self) -> Result<(), BrokenSession> {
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
        ask: impl FnOnce(&mut Process) -> Result<T, BrokenSession>,
    ) -> Result<T, BrokenSession> {
        let reply = ask(self.process()?);
        if reply.is_err() {
            self.stop();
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
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Process {
    pub(crate) fn start<I, S>(env: &Env, args: I) -> Result<Self, BrokenSession>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let errors = tempfile::tempfile_in(env.tmp()).map_err(|_| BrokenSession)?;
        let mut command = env.command(args);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(errors);
        let mut child = command.spawn().map_err(|_| BrokenSession)?;
        match (child.stdin.take(), child.stdout.take()) {
            (Some(input), Some(output)) => Ok(Self {
                child,
                input,
                output: BufReader::new(output),
            }),
            _ => {
                end(&mut child);
                Err(BrokenSession)
            }
        }
    }

    pub(crate) fn send(&mut self, data: &[u8]) -> Result<(), BrokenSession> {
        self.input
            .write_all(data)
            .and_then(|()| self.input.flush())
            .map_err(|_| BrokenSession)
    }

    pub(crate) fn line(&mut self) -> Result<Vec<u8>, BrokenSession> {
        let mut line = Vec::new();
        (&mut self.output)
            .take(LINE_LIMIT)
            .read_until(b'\n', &mut line)
            .map_err(|_| BrokenSession)?;
        if line.pop() != Some(b'\n') {
            return Err(BrokenSession);
        }
        Ok(line)
    }

    pub(crate) fn exact(&mut self, size: u64) -> Result<Vec<u8>, BrokenSession> {
        let mut data = Vec::new();
        (&mut self.output)
            .take(size)
            .read_to_end(&mut data)
            .map_err(|_| BrokenSession)?;
        if data.len() as u64 != size {
            return Err(BrokenSession);
        }
        Ok(data)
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
    use super::*;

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
        assert_eq!(reply, Err(BrokenSession));
        assert!(session.pid().is_none());
        crate::testing::assert_reaped(pid);
        session.start().unwrap();
        assert!(session.pid().is_some());
    }

    #[test]
    fn an_oversized_line_poisons_and_reaps_the_session() {
        let (_dir, scratch) = crate::testing::scratch();
        let long = "a".repeat(usize::try_from(LINE_LIMIT).unwrap() + 128);
        let mut session = Session::new(&scratch, &["--version"]);
        session.use_process(
            Process::start(&scratch, ["rev-parse", "--sq-quote", long.as_str()]).unwrap(),
        );
        let pid = session.pid().unwrap();
        assert_eq!(session.request(Process::line), Err(BrokenSession));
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
        assert_eq!(session.start(), Err(BrokenSession));
        assert_eq!(session.request(Process::line), Err(BrokenSession));
        assert!(session.pid().is_none());
    }
}

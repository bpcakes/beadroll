//! A persistent git process (`crates/beadroll-git/AGENTS.md`), started in an explicit Env with its
//! own session and default SIGXFSZ. Stdin and stdout are pipes; stderr is an unlinked file so it
//! cannot fill an unread pipe. Local calls have no timeout and read only the protocol-announced
//! answer. Dropping the session kills and reaps it and its helpers. If bead exits abruptly, pipe
//! closure gives git EOF.

use std::ffi::OsStr;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use crate::KillScope;
use crate::runner::{Env, detach, kill};

/// The longest line a protocol answer may have: an object's header, a name, `commit: ok`.
const LINE_LIMIT: u64 = 4096;

/// A persistent git could not start, exited or violated its protocol. The caller falls back to a
/// standalone git invocation and returns that command's result.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the long-lived git gave no usable answer")]
pub struct NoAnswer;

/// Live vs poisoned state of a [`Session`]'s child pipes.
#[derive(Debug)]
enum PipeState {
    Ready {
        child: Child,
        input: ChildStdin,
        output: BufReader<ChildStdout>,
    },
    /// A write, read or protocol check failed: the child has been killed and reaped so no unread
    /// bytes can desynchronise a later call.
    Broken,
}

/// One long-lived git, spoken to through its standard input and output.
#[derive(Debug)]
pub(crate) struct Session {
    state: PipeState,
}

impl Session {
    /// `git ARGS` started in `env`, waiting for its first question.
    pub(crate) fn start<I, S>(env: &Env, args: I) -> Result<Session, NoAnswer>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let errors = tempfile::tempfile_in(env.tmp()).map_err(|_| NoAnswer)?;
        let mut command = Command::new("git");
        command
            .args(args)
            .env_clear()
            .envs(env.vars())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(errors);
        if let Some(dir) = env.dir() {
            command.current_dir(dir);
        }
        detach(&mut command);
        let mut child = command.spawn().map_err(|_| NoAnswer)?;
        drop(command); // our copy of its standard error goes now
        match (child.stdin.take(), child.stdout.take()) {
            (Some(input), Some(output)) => Ok(Session {
                state: PipeState::Ready {
                    child,
                    input,
                    output: BufReader::new(output),
                },
            }),
            _ => {
                end(&mut child);
                Err(NoAnswer)
            }
        }
    }

    /// Marks the session broken, killing and reaping the child immediately so unread output from a
    /// failed or desynchronised request can never answer a later call.
    pub(crate) fn poison(&mut self) {
        if let PipeState::Ready {
            mut child,
            input,
            output,
        } = std::mem::replace(&mut self.state, PipeState::Broken)
        {
            drop(input);
            drop(output);
            end(&mut child);
        }
    }

    #[cfg(test)]
    pub(crate) fn pid(&self) -> Option<rustix::process::Pid> {
        match &self.state {
            PipeState::Ready { child, .. } => Some(rustix::process::Pid::from_child(child)),
            PipeState::Broken => None,
        }
    }

    /// Writes `data` to git and flushes it. Any error poisons the session.
    pub(crate) fn send(&mut self, data: &[u8]) -> Result<(), NoAnswer> {
        let PipeState::Ready { input, .. } = &mut self.state else {
            return Err(NoAnswer);
        };
        if input.write_all(data).and_then(|()| input.flush()).is_err() {
            self.poison();
            return Err(NoAnswer);
        }
        Ok(())
    }

    /// The next line git writes, without its newline. EOF, an I/O error or a line past
    /// [`LINE_LIMIT`] poisons the session.
    pub(crate) fn line(&mut self) -> Result<Vec<u8>, NoAnswer> {
        let PipeState::Ready { output, .. } = &mut self.state else {
            return Err(NoAnswer);
        };
        let mut line = Vec::new();
        let read = output.take(LINE_LIMIT).read_until(b'\n', &mut line);
        if read.is_err() || line.pop() != Some(b'\n') {
            self.poison();
            return Err(NoAnswer); // gone, or a line longer than any answer
        }
        Ok(line)
    }

    /// The next `size` bytes git writes, read as they come: never more than git has sent. A short
    /// read or I/O error poisons the session.
    pub(crate) fn exact(&mut self, size: u64) -> Result<Vec<u8>, NoAnswer> {
        let PipeState::Ready { output, .. } = &mut self.state else {
            return Err(NoAnswer);
        };
        let mut data = Vec::new();
        let read = output.take(size).read_to_end(&mut data);
        if read.is_err() || data.len() as u64 != size {
            self.poison();
            return Err(NoAnswer);
        }
        Ok(data)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.poison();
    }
}

/// Kills git with every helper it started (its own session is its process group) and reaps it.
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
        let mut session = Session::start(&scratch, ["hash-object", "--stdin-paths"]).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("hello");
        std::fs::write(&file, b"hello\n").unwrap();
        for _ in 0..3 {
            let mut request = file.as_os_str().as_encoded_bytes().to_vec();
            request.push(b'\n');
            session.send(&request).unwrap();
            assert_eq!(
                session.line().unwrap(),
                b"ce013625030ba8dba906f756967f9e9ca394464a"
            );
        }
        let pid = session.pid().unwrap();
        drop(session);
        crate::testing::assert_reaped(pid);
    }

    #[test]
    fn a_git_that_dies_answers_nothing() {
        let (_dir, scratch) = crate::testing::scratch();
        let mut session = Session::start(&scratch, ["hash-object", "--stdin-paths"]).unwrap();
        session.send(b"/nonexistent/bead/file\n").unwrap();
        assert_eq!(session.line(), Err(NoAnswer));
        assert!(session.pid().is_none(), "poisoned and reaped on EOF");
        assert_eq!(session.exact(1), Err(NoAnswer));
    }

    /// A line longer than `LINE_LIMIT` leaves its unread tail in the pipe: `line()` poisons and
    /// reaps the child immediately so a later read cannot see the truncated suffix as a new line.
    #[test]
    fn an_oversized_line_poisons_and_reaps_the_session() {
        let (_dir, scratch) = crate::testing::scratch();
        let long = "a".repeat(usize::try_from(LINE_LIMIT).unwrap() + 128);
        let mut session =
            Session::start(&scratch, ["rev-parse", "--sq-quote", long.as_str()]).unwrap();
        let pid = session.pid().unwrap();
        assert_eq!(session.line(), Err(NoAnswer));
        assert!(session.pid().is_none(), "session marked broken");
        crate::testing::assert_reaped(pid);
        assert_eq!(session.line(), Err(NoAnswer));
    }

    #[test]
    fn a_git_that_cannot_start_is_no_answer() {
        let empty = Env::new(
            [(
                std::ffi::OsString::from("PATH"),
                std::ffi::OsString::from("/nonexistent"),
            )],
            None,
            std::env::temp_dir(),
        )
        .unwrap();
        assert_eq!(
            Session::start(&empty, ["cat-file", "--batch"]).err(),
            Some(NoAnswer)
        );
    }
}

use std::ffi::OsStr;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use crate::KillScope;
use crate::runner::{Env, detach, kill};

const LINE_LIMIT: u64 = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the long-lived git gave no usable answer")]
pub struct NoAnswer;

#[derive(Debug)]
enum PipeState {
    Ready {
        child: Child,
        input: ChildStdin,
        output: BufReader<ChildStdout>,
    },
    Broken,
}

#[derive(Debug)]
pub(crate) struct Session {
    state: PipeState,
}

impl Session {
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
        drop(command);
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

    pub(crate) fn line(&mut self) -> Result<Vec<u8>, NoAnswer> {
        let PipeState::Ready { output, .. } = &mut self.state else {
            return Err(NoAnswer);
        };
        let mut line = Vec::new();
        let read = output.take(LINE_LIMIT).read_until(b'\n', &mut line);
        if read.is_err() || line.pop() != Some(b'\n') {
            self.poison();
            return Err(NoAnswer);
        }
        Ok(line)
    }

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

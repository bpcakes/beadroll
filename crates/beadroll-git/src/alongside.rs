use std::fs::File;
use std::io;
use std::path::PathBuf;
use std::process::Child;

use crate::KillScope;
use crate::error::{Error, IoError};
use crate::runner::{Git, Output, finished, kill, spawn_error};

impl Git<'_> {
    pub(crate) fn run_alongside<const N: usize>(
        self,
        others: [Git<'_>; N],
    ) -> (Result<Output, Error>, [Result<Output, Error>; N]) {
        if self.has_timeout() || others.iter().any(Git::has_timeout) {
            return (self.run(), others.map(Git::run));
        }
        let started = others.map(|other| Running::start(&other));
        (
            self.run(),
            started.map(|other| other.and_then(Running::finish)),
        )
    }
}

struct Running {
    child: Option<Child>,
    out: File,
    err: File,
    tmp: PathBuf,
}

impl Running {
    fn start(git: &Git<'_>) -> Result<Running, Error> {
        let mut prepared = git.prepare()?;
        let child = prepared
            .command
            .spawn()
            .map_err(|e| spawn_error(&prepared.command, &e))?;
        Ok(Running {
            child: Some(child),
            out: prepared.stdout,
            err: prepared.stderr,
            tmp: git.tmp().to_path_buf(),
        })
    }

    fn finish(mut self) -> Result<Output, Error> {
        let status = match self.child.take() {
            Some(mut child) => child.wait(),
            None => Err(io::Error::other("the git was already waited for")),
        };
        let status = status.map_err(|e| Error::Io(IoError::bare(&e)))?;
        finished(status, &self.out, &self.err, &self.tmp)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            kill(child.id(), KillScope::ProcessGroup);
            let _ = child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use crate::runner::Env;

    #[test]
    fn gits_run_alongside_answer_as_each_run_alone() {
        let (_dir, env) = crate::testing::scratch();
        let first = ["hash-object", "--stdin"];
        let second = ["rev-parse", "--verify", "refs/nothing/here"];
        let third = ["hash-object", "--stdin", "-t", "blob"];
        let (a, [b, c]) = env
            .git(first)
            .input(b"hello\n".to_vec())
            .run_alongside([env.git(second), env.git(third).input(b"other\n".to_vec())]);
        let alone = env.git(first).input(b"hello\n".to_vec()).run();
        assert_eq!(a.unwrap(), alone.unwrap());
        assert_eq!(b.unwrap(), env.git(second).run().unwrap());
        let alone = env.git(third).input(b"other\n".to_vec()).run();
        assert_eq!(c.unwrap(), alone.unwrap());
        let empty = Env::new(
            [(OsString::from("PATH"), OsString::from("/nonexistent"))],
            None,
            std::env::temp_dir(),
        )
        .unwrap();
        let (a, [b]) = empty
            .git(["--version"])
            .run_alongside([empty.git(["--version"])]);
        assert_eq!(a.unwrap_err().to_string(), "No such file or directory: git");
        assert_eq!(b.unwrap_err().to_string(), "No such file or directory: git");

        let gone = _dir.path().join("deleted-worktree");
        let missing_dir = env.with_dir(gone);
        let (a, [b]) = missing_dir
            .git(["--version"])
            .run_alongside([missing_dir.git(["--version"])]);
        assert!(a.unwrap_err().to_string().contains("deleted-worktree"));
        assert!(b.unwrap_err().to_string().contains("deleted-worktree"));
    }
}

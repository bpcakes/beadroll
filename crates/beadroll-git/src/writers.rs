use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::Oid;
use crate::session::{Process, SessionError, git_client};

const PATHS_AT_A_TIME: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum WriteError {
    #[error("the git writer rejected the request before sending it")]
    Rejected,
    #[error("the git writer could not start or gave an invalid reply")]
    BrokenSession,
    #[error("operation deadline expired")]
    Timeout,
    #[error("operation cancelled")]
    Cancelled,
}

impl From<SessionError> for WriteError {
    fn from(error: SessionError) -> Self {
        match error {
            SessionError::Broken => Self::BrokenSession,
            SessionError::Timeout => Self::Timeout,
            SessionError::Cancelled => Self::Cancelled,
        }
    }
}

git_client!(Hasher, "hash-object", "-w", "--no-filters", "--stdin-paths");

impl Hasher {
    /// Returns the input for paths that passed the preflight in [Self::hash].
    pub fn path_lines(paths: &[&Path]) -> Vec<u8> {
        let mut input = Vec::new();
        for path in paths {
            input.extend_from_slice(path.as_os_str().as_bytes());
            input.push(b'\n');
        }
        input
    }

    pub fn hash(&mut self, paths: &[&Path]) -> Result<Vec<Oid>, WriteError> {
        self.session.check()?;
        for path in paths {
            let bytes = path.as_os_str().as_bytes();
            if bytes.is_empty()
                || bytes.contains(&b'\n')
                || bytes.contains(&0)
                || bytes.starts_with(b"\"")
            {
                return Err(WriteError::Rejected);
            }
        }
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        self.session
            .request(|process| {
                let mut names = Vec::with_capacity(paths.len());
                for chunk in paths.chunks(PATHS_AT_A_TIME) {
                    process.send(&Self::path_lines(chunk))?;
                    for _ in chunk {
                        names.push(read_object_name(process)?);
                    }
                }
                Ok(names)
            })
            .map_err(Into::into)
    }

    pub fn hash_data(&mut self, data: &[u8]) -> Result<Oid, WriteError> {
        self.session.check()?;
        let mut file = tempfile::NamedTempFile::new_in(self.session.tmp())
            .map_err(|_| WriteError::Rejected)?;
        file.write_all(data)
            .and_then(|()| file.flush())
            .map_err(|_| WriteError::Rejected)?;
        let names = self.hash(&[file.path()])?;
        names.into_iter().next().ok_or(WriteError::BrokenSession)
    }
}

git_client!(Trees, "mktree", "--batch");

impl Trees {
    pub fn make(&mut self, entries: &[u8]) -> Result<Oid, WriteError> {
        self.session.check()?;
        let blank = entries.starts_with(b"\n") || entries.windows(2).any(|w| w == b"\n\n");
        if blank || entries.contains(&0) || !(entries.is_empty() || entries.ends_with(b"\n")) {
            return Err(WriteError::Rejected);
        }
        let mut request = entries.to_vec();
        request.push(b'\n');
        self.session
            .request(|process| {
                process.send(&request)?;
                read_object_name(process)
            })
            .map_err(Into::into)
    }
}

git_client!(Refs, "update-ref", "--stdin");

impl Refs {
    pub fn apply(&mut self, commands: &[String]) -> Result<(), WriteError> {
        self.session.check()?;
        let mut request = String::from("start\n");
        for command in commands {
            if command.is_empty() || command.contains(['\n', '\r', '\0']) {
                return Err(WriteError::Rejected);
            }
            request.push_str(command);
            request.push('\n');
        }
        request.push_str("commit\n");
        self.session
            .request(|process| {
                process.send(request.as_bytes())?;
                for expected in [&b"start: ok"[..], b"commit: ok"] {
                    if process.line()? != expected {
                        return Err(SessionError::Broken);
                    }
                }
                Ok(())
            })
            .map_err(Into::into)
    }
}

fn read_object_name(process: &mut Process) -> Result<Oid, SessionError> {
    let line = process.line()?;
    Oid::from_bytes(&line).ok_or(SessionError::Broken)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Env;

    fn repository() -> (tempfile::TempDir, Env) {
        crate::testing::bare("sha1")
    }

    fn echo_lines(env: &Env) -> Process {
        Process::start(env, ["-c", "alias.echo-lines=!cat", "echo-lines"]).unwrap()
    }

    #[test]
    fn blobs_trees_and_refs_are_written_as_the_one_shot_commands_write_them() {
        let (dir, env) = repository();
        let file = dir.path().join("hello");
        std::fs::write(&file, b"hello\n").unwrap();
        let mut hasher = Hasher::new(&env);
        let paths: Vec<&Path> = std::iter::repeat_n(file.as_path(), 70).collect();
        let names = hasher.hash(&paths).unwrap();
        assert_eq!(names.len(), 70);
        assert!(
            names
                .iter()
                .all(|n| n.as_str() == "ce013625030ba8dba906f756967f9e9ca394464a")
        );
        let blob = hasher.hash_data(b"hello\n").unwrap();
        assert_eq!(blob, names[0]);
        let mut trees = Trees::new(&env);
        let entry = format!("100644 blob {blob}\thello\n");
        let tree = trees.make(entry.as_bytes()).unwrap();
        let once = env.git(["mktree"]).input(entry).string().unwrap();
        assert_eq!(tree.as_str(), once);
        assert_eq!(
            trees.make(b"").unwrap().as_str(),
            "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
        );
        assert_eq!(trees.make(b"x\n\ny\n"), Err(WriteError::Rejected));
        let commit = env
            .git((crate::testing::IDENTITY.into_iter()).chain([
                "commit-tree",
                tree.as_str(),
                "-m",
                "m",
            ]))
            .string()
            .unwrap();
        let mut refs = Refs::new(&env);
        refs.apply(&[format!("update refs/beads/remote {commit}")])
            .unwrap();
        refs.apply(&["delete refs/beads/nothing-here".to_owned()])
            .unwrap();
        let tip = env
            .git(["rev-parse", "refs/beads/remote"])
            .string()
            .unwrap();
        assert_eq!(tip, commit);
        let pid = refs.session.pid().unwrap();
        assert_eq!(
            refs.apply(&[format!("update refs/beads/remote {blob} {blob}")]),
            Err(WriteError::BrokenSession)
        );
        crate::testing::assert_reaped(pid);
        refs.apply(&["delete refs/beads/x".to_owned()]).unwrap();
    }

    #[test]
    fn hash_input_keeps_raw_names_in_request_order() {
        let name = std::ffi::OsStr::from_bytes(b"subdir/\xff ");
        let paths = [Path::new(name), Path::new("a b"), Path::new(name)];
        assert_eq!(
            Hasher::path_lines(&paths),
            b"subdir/\xff \na b\nsubdir/\xff \n"
        );
    }

    #[test]
    fn an_invalid_path_after_a_full_chunk_leaves_its_blob_unwritten() {
        let (dir, env) = repository();
        let file = dir.path().join("blob");
        let content = "first chunk\n";
        std::fs::write(&file, content).unwrap();
        let oid = env
            .git(["hash-object", "--stdin"])
            .input(content)
            .string()
            .unwrap();
        let mut paths = vec![file.as_path(); PATHS_AT_A_TIME];
        paths.push(Path::new("bad\npath"));

        let mut hasher = Hasher::new(&env);
        assert_eq!(hasher.hash(&paths), Err(WriteError::Rejected));
        let found = env
            .git(["cat-file", "--batch-check"])
            .input(format!("{oid}\n"))
            .string()
            .unwrap();
        assert_eq!(found, format!("{oid} missing"));
        assert_eq!(hasher.hash(&[&file]).unwrap(), [Oid::parse(&oid).unwrap()]);
    }

    #[test]
    fn a_malformed_acknowledgement_reaps_the_ref_writer_before_retry() {
        let (_dir, env) = repository();
        let commands = [String::from("delete refs/beads/test")];
        let ok = "start: ok\ncommit: ok\n";
        for malformed in ["unexpected\n", "start: ok\nunexpected\n"] {
            let mut process = echo_lines(&env);
            process
                .send(format!("{ok}{malformed}{ok}").as_bytes())
                .unwrap();
            let mut refs = Refs::new(&env);
            refs.session.use_process(process);
            let pid = refs.session.pid().unwrap();
            assert_eq!(refs.apply(&commands), Ok(()));
            assert_eq!(refs.apply(&commands), Err(WriteError::BrokenSession));
            crate::testing::assert_reaped(pid);
            assert_eq!(refs.apply(&commands), Ok(()));
            refs.stop();
        }
    }

    #[test]
    fn a_malformed_batch_reply_cannot_answer_a_later_hash() {
        let (dir, env) = repository();
        let mut hasher = Hasher::new(&env);
        hasher.session.use_process(echo_lines(&env));
        let pid = hasher.session.pid().unwrap();
        let oid = "ce013625030ba8dba906f756967f9e9ca394464a";
        let valid = Path::new(oid);
        assert_eq!(hasher.hash(&[valid]).unwrap(), [Oid::parse(oid).unwrap()]);
        assert_eq!(
            hasher.hash(&[Path::new("malformed"), valid]),
            Err(WriteError::BrokenSession)
        );
        crate::testing::assert_reaped(pid);
        let file = dir.path().join("later");
        std::fs::write(&file, b"").unwrap();
        assert_eq!(
            hasher.hash(&[&file]).unwrap(),
            [Oid::parse("e69de29bb2d1d6434b8b29ae775ad8c2e48c5391").unwrap()]
        );
    }

    #[test]
    fn a_broken_tree_writer_discards_unread_replies_before_starting_again() {
        let (_dir, env) = repository();
        let mut trees = Trees::new(&env);
        trees.session.use_process(echo_lines(&env));
        let pid = trees.session.pid().unwrap();
        assert_eq!(trees.make(b"bad\n"), Err(WriteError::BrokenSession));
        crate::testing::assert_reaped(pid);
        assert_eq!(
            trees.make(b"").unwrap().as_str(),
            "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
        );
    }

    #[test]
    fn preflight_rejections_keep_each_writer_and_stop_reaps_it() {
        let (_dir, env) = repository();
        let mut hasher = Hasher::new(&env);
        assert_eq!(hasher.hash(&[Path::new("")]), Err(WriteError::Rejected));
        assert!(hasher.session.pid().is_none());
        hasher.start().unwrap();
        let pid = hasher.session.pid().unwrap();
        assert_eq!(
            hasher.hash(&[Path::new("bad\npath")]),
            Err(WriteError::Rejected)
        );
        hasher.hash_data(b"").unwrap();
        assert_eq!(hasher.session.pid(), Some(pid));
        hasher.stop();
        crate::testing::assert_reaped(pid);
        hasher.hash_data(b"again").unwrap();

        let mut trees = Trees::new(&env);
        trees.start().unwrap();
        let pid = trees.session.pid().unwrap();
        assert_eq!(trees.make(b"\n"), Err(WriteError::Rejected));
        trees.make(b"").unwrap();
        assert_eq!(trees.session.pid(), Some(pid));
        trees.stop();
        crate::testing::assert_reaped(pid);
        trees.make(b"").unwrap();

        let mut refs = Refs::new(&env);
        refs.start().unwrap();
        let pid = refs.session.pid().unwrap();
        assert_eq!(refs.apply(&["not\none".into()]), Err(WriteError::Rejected));
        refs.apply(&[]).unwrap();
        assert_eq!(refs.session.pid(), Some(pid));
        refs.stop();
        crate::testing::assert_reaped(pid);
        refs.apply(&[]).unwrap();
    }
}

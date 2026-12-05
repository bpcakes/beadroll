use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::runner::Env;
use crate::session::{NoAnswer, Session};

const PATHS_AT_A_TIME: usize = 32;

#[derive(Debug)]
pub struct Hasher {
    session: Session,
}

impl Hasher {
    pub fn start(env: &Env) -> Result<Hasher, NoAnswer> {
        let args = ["hash-object", "-w", "--no-filters", "--stdin-paths"];
        Ok(Hasher {
            session: Session::start(env, args)?,
        })
    }

    pub fn hash(&mut self, paths: &[&Path]) -> Result<Vec<String>, NoAnswer> {
        for path in paths {
            let bytes = path.as_os_str().as_bytes();
            if bytes.is_empty() || bytes.contains(&b'\n') || bytes.starts_with(b"\"") {
                return Err(NoAnswer);
            }
        }
        let mut names = Vec::with_capacity(paths.len());
        for chunk in paths.chunks(PATHS_AT_A_TIME) {
            let mut request = Vec::new();
            for path in chunk {
                request.extend_from_slice(path.as_os_str().as_bytes());
                request.push(b'\n');
            }
            self.session.send(&request)?;
            for _ in chunk {
                names.push(read_object_name(&mut self.session)?);
            }
        }
        Ok(names)
    }

    pub fn hash_data(&mut self, data: &[u8], tmp: &Path) -> Result<String, NoAnswer> {
        let mut file = tempfile::NamedTempFile::new_in(tmp).map_err(|_| NoAnswer)?;
        file.write_all(data)
            .and_then(|()| file.flush())
            .map_err(|_| NoAnswer)?;
        let names = self.hash(&[file.path()])?;
        names.into_iter().next().ok_or(NoAnswer)
    }
}

#[derive(Debug)]
pub struct Trees {
    session: Session,
}

impl Trees {
    pub fn start(env: &Env) -> Result<Trees, NoAnswer> {
        Ok(Trees {
            session: Session::start(env, ["mktree", "--batch"])?,
        })
    }

    pub fn make(&mut self, entries: &[u8]) -> Result<String, NoAnswer> {
        let blank = entries.starts_with(b"\n") || entries.windows(2).any(|w| w == b"\n\n");
        if blank || !(entries.is_empty() || entries.ends_with(b"\n")) {
            return Err(NoAnswer);
        }
        let mut request = entries.to_vec();
        request.push(b'\n');
        self.session.send(&request)?;
        read_object_name(&mut self.session)
    }
}

#[derive(Debug)]
pub struct Refs {
    session: Session,
}

impl Refs {
    pub fn start(env: &Env) -> Result<Refs, NoAnswer> {
        Ok(Refs {
            session: Session::start(env, ["update-ref", "--stdin"])?,
        })
    }

    pub fn apply(&mut self, commands: &[String]) -> Result<(), NoAnswer> {
        let mut request = String::from("start\n");
        for command in commands {
            if command.is_empty() || command.contains(['\n', '\r']) {
                return Err(NoAnswer);
            }
            request.push_str(command);
            request.push('\n');
        }
        request.push_str("commit\n");
        self.session.send(request.as_bytes())?;
        for expected in [&b"start: ok"[..], b"commit: ok"] {
            if self.session.line()? != expected {
                self.session.poison();
                return Err(NoAnswer);
            }
        }
        Ok(())
    }
}

fn read_object_name(session: &mut Session) -> Result<String, NoAnswer> {
    let line = session.line()?;
    if let Ok(name) = String::from_utf8(line)
        && crate::objects::is_object_name(name.as_bytes())
    {
        Ok(name)
    } else {
        session.poison();
        Err(NoAnswer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repository() -> (tempfile::TempDir, Env) {
        crate::testing::bare("sha1")
    }

    fn echo_lines(env: &Env) -> Session {
        Session::start(env, ["-c", "alias.echo-lines=!cat", "echo-lines"]).unwrap()
    }

    #[test]
    fn blobs_trees_and_refs_are_written_as_the_one_shot_commands_write_them() {
        let (dir, env) = repository();
        let file = dir.path().join("hello");
        std::fs::write(&file, b"hello\n").unwrap();
        let mut hasher = Hasher::start(&env).unwrap();
        let paths: Vec<&Path> = std::iter::repeat_n(file.as_path(), 70).collect();
        let names = hasher.hash(&paths).unwrap();
        assert_eq!(names.len(), 70);
        assert!(
            names
                .iter()
                .all(|n| n == "ce013625030ba8dba906f756967f9e9ca394464a")
        );
        let blob = hasher.hash_data(b"hello\n", &std::env::temp_dir()).unwrap();
        assert_eq!(blob, names[0]);
        let mut trees = Trees::start(&env).unwrap();
        let entry = format!("100644 blob {blob}\thello\n");
        let tree = trees.make(entry.as_bytes()).unwrap();
        let once = env.git(["mktree"]).input(entry).string().unwrap();
        assert_eq!(tree, once);
        assert_eq!(
            trees.make(b"").unwrap(),
            "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
        );
        assert_eq!(trees.make(b"x\n\ny\n"), Err(NoAnswer));
        let commit = env
            .git((crate::testing::IDENTITY.into_iter()).chain([
                "commit-tree",
                tree.as_str(),
                "-m",
                "m",
            ]))
            .string()
            .unwrap();
        let mut refs = Refs::start(&env).unwrap();
        refs.apply(&[format!("update refs/beads/remote {commit}")])
            .unwrap();
        refs.apply(&["delete refs/beads/nothing-here".to_owned()])
            .unwrap();
        let tip = env
            .git(["rev-parse", "refs/beads/remote"])
            .string()
            .unwrap();
        assert_eq!(tip, commit);
        refs.apply(&[format!("update refs/beads/remote {blob} {blob}")])
            .unwrap_err();
        assert_eq!(
            refs.apply(&["delete refs/beads/x".to_owned()]),
            Err(NoAnswer)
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

        let mut hasher = Hasher::start(&env).unwrap();
        assert_eq!(hasher.hash(&paths), Err(NoAnswer));
        let found = env
            .git(["cat-file", "--batch-check"])
            .input(format!("{oid}\n"))
            .string()
            .unwrap();
        assert_eq!(found, format!("{oid} missing"));
        assert_eq!(hasher.hash(&[&file]).unwrap(), [oid]);
    }

    #[test]
    fn a_malformed_acknowledgement_reaps_the_ref_writer_before_retry() {
        let (_dir, env) = crate::testing::scratch();
        let commands = [String::from("delete refs/beads/test")];
        let ok = "start: ok\ncommit: ok\n";
        for malformed in ["unexpected\n", "start: ok\nunexpected\n"] {
            let mut session = echo_lines(&env);
            let pid = session.pid().unwrap();
            session
                .send(format!("{ok}{malformed}{ok}").as_bytes())
                .unwrap();
            let mut refs = Refs { session };
            assert_eq!(refs.apply(&commands), Ok(()));
            assert_eq!(refs.apply(&commands), Err(NoAnswer));
            crate::testing::assert_reaped(pid);
            assert_eq!(refs.apply(&commands), Err(NoAnswer));
        }
    }

    #[test]
    fn a_malformed_batch_reply_cannot_answer_a_later_hash() {
        let (_dir, env) = crate::testing::scratch();
        let session = echo_lines(&env);
        let pid = session.pid().unwrap();
        let mut hasher = Hasher { session };
        let oid = "ce013625030ba8dba906f756967f9e9ca394464a";
        let valid = Path::new(oid);
        assert_eq!(hasher.hash(&[valid]).unwrap(), [oid]);
        assert_eq!(hasher.hash(&[Path::new("malformed"), valid]), Err(NoAnswer));
        crate::testing::assert_reaped(pid);
        assert_eq!(hasher.hash(&[Path::new("later")]), Err(NoAnswer));
    }
}

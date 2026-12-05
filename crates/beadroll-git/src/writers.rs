//! Persistent git writers: hash-object for blobs, mktree for trees and update-ref transactions
//! for ref bookkeeping. Results match standalone commands. An unrepresentable request, such as an
//! empty path or one with a NUL, returns [`NoAnswer`] before sending anything; invalid responses
//! do likewise, allowing the caller to use the standalone command.

use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::runner::Env;
use crate::session::{NoAnswer, Session};
use crate::text::c_quoted;

/// The line by which `--stdin-paths` names `path`, its newline included: the path as it is, or
/// quoted ([`c_quoted`]) where git would read another name from it. A newline would end the line
/// early, a carriage return at its end is taken off with the newline, and a name beginning with a
/// double quote is unquoted. `None` for a path with a NUL, which no file's name holds: git ends a
/// name there, raw or unquoted, and would hash another file.
pub fn path_line(path: &Path) -> Option<Vec<u8>> {
    let bytes = path.as_os_str().as_bytes();
    if bytes.contains(&0) {
        return None;
    }
    let mut line = Vec::with_capacity(bytes.len() + 1);
    put_path_line(bytes, &mut line);
    Some(line)
}

/// Appends the [`path_line`] of a name without a NUL to `request`.
fn put_path_line(bytes: &[u8], request: &mut Vec<u8>) {
    if bytes.starts_with(b"\"") || bytes.iter().any(|b| matches!(b, b'\n' | b'\r')) {
        request.extend_from_slice(c_quoted(bytes).as_bytes());
    } else {
        request.extend_from_slice(bytes);
    }
    request.push(b'\n');
}

/// Paths asked of `hash-object` at a time: their answers (one name a line) always fit in a pipe's
/// buffer, so git never waits for bead to read while bead waits for git to read.
const PATHS_AT_A_TIME: usize = 32;

/// `git hash-object -w --no-filters --stdin-paths`: each file named becomes a blob, written into
/// the repository unless it is there already, as the one-shot command writes it. A `hash-object`
/// sees the packs present when it first looks for an object; one kept across a fetch would write
/// loose copies of what the fetch brought, which a fresh one does not, so a caller keeps one only
/// between fetches.
#[derive(Debug)]
pub struct Hasher {
    session: Session,
}

impl Hasher {
    /// A `hash-object` in the repository `env` runs git in.
    pub fn start(env: &Env) -> Result<Hasher, NoAnswer> {
        let args = ["hash-object", "-w", "--no-filters", "--stdin-paths"];
        Ok(Hasher {
            session: Session::start(env, args)?,
        })
    }

    /// The blob names of the files at `paths`, in order: what `hash-object -w --no-filters
    /// --stdin-paths` prints for them, one a line, each named by its [`path_line`]. Pre-send
    /// validation (no path is empty or holds a NUL) leaves the session usable; any post-send
    /// failure poisons and reaps it so unread answers cannot shift a later call. Only the lines of
    /// the batch being sent are held at a time.
    pub fn hash(&mut self, paths: &[&Path]) -> Result<Vec<String>, NoAnswer> {
        let unnameable = |path: &&Path| {
            let bytes = path.as_os_str().as_bytes();
            bytes.is_empty() || bytes.contains(&0)
        };
        if paths.iter().any(unnameable) {
            return Err(NoAnswer);
        }
        let mut names = Vec::with_capacity(paths.len());
        let mut request = Vec::new();
        for chunk in paths.chunks(PATHS_AT_A_TIME) {
            request.clear();
            for path in chunk {
                put_path_line(path.as_os_str().as_bytes(), &mut request);
            }
            self.session.send(&request)?;
            for _ in chunk {
                names.push(read_object_name(&mut self.session)?);
            }
        }
        Ok(names)
    }

    /// The blob name of `data`, written as `hash-object -w --stdin` writes it: through a file of its
    /// own in `tmp`, removed once git has read it.
    pub fn hash_data(&mut self, data: &[u8], tmp: &Path) -> Result<String, NoAnswer> {
        let mut file = tempfile::NamedTempFile::new_in(tmp).map_err(|_| NoAnswer)?;
        file.write_all(data)
            .and_then(|()| file.flush())
            .map_err(|_| NoAnswer)?;
        let names = self.hash(&[file.path()])?;
        names.into_iter().next().ok_or(NoAnswer)
    }
}

/// `git mktree -z --batch`: the trees of one publish, each written as one-shot `mktree -z` writes
/// it. Entries end in NUL, so a name reaches the tree byte for byte: newline-ended input would
/// unquote a name that begins with a double quote, and could not hold one with a newline. A
/// `mktree` looks objects up without looking for packs again, so one is started after the fetch
/// whose packs its trees name.
#[derive(Debug)]
pub struct Trees {
    session: Session,
}

impl Trees {
    /// A `mktree -z --batch` in the repository `env` runs git in.
    pub fn start(env: &Env) -> Result<Trees, NoAnswer> {
        Ok(Trees {
            session: Session::start(env, ["mktree", "-z", "--batch"])?,
        })
    }

    /// The name of the tree `entries` make (`mktree -z`'s input: `MODE TYPE OID\tNAME`, each
    /// ending in a NUL; none for the empty tree), written.
    pub fn make(&mut self, entries: &[u8]) -> Result<String, NoAnswer> {
        // an empty entry ends a tree in batch mode, where one-shot mktree refuses it
        let empty = entries.starts_with(b"\0") || entries.windows(2).any(|w| w == b"\0\0");
        if empty || !(entries.is_empty() || entries.ends_with(b"\0")) {
            return Err(NoAnswer);
        }
        let mut request = entries.to_vec();
        request.push(b'\0');
        self.session.send(&request)?;
        read_object_name(&mut self.session)
    }
}

/// `git update-ref --stdin`: ref updates made as transactions, one after another in one git, each
/// confirmed before the next.
#[derive(Debug)]
pub struct Refs {
    session: Session,
}

impl Refs {
    /// An `update-ref --stdin` in the repository `env` runs git in.
    pub fn start(env: &Env) -> Result<Refs, NoAnswer> {
        Ok(Refs {
            session: Session::start(env, ["update-ref", "--stdin"])?,
        })
    }

    /// Applies `commands` (`update-ref --stdin` lines such as `update REF NEW` and `delete REF`) as
    /// one transaction: all of them, or none and no answer. git ends at a transaction it could not
    /// commit; this one cannot be used again.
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

/// The next object name from a writer. Once Git has answered outside the protocol, no
/// later request may read another line from this session.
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

    /// A bare repository in a temporary directory, and the environment git runs in there.
    fn repository() -> (tempfile::TempDir, Env) {
        crate::testing::bare("sha1")
    }

    /// A live helper that echoes each input line and waits for the next one.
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
        let entry = format!("100644 blob {blob}\thello\0");
        let tree = trees.make(entry.as_bytes()).unwrap();
        let once = env.git(["mktree", "-z"]).input(entry).string().unwrap();
        assert_eq!(tree, once);
        assert_eq!(
            trees.make(b"").unwrap(),
            "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
        );
        assert_eq!(trees.make(b"x\0\0y\0"), Err(NoAnswer));
        // names as they are, a leading quote and a newline included
        let odd = format!("100644 blob {blob}\t\"q\"\0100644 blob {blob}\tn\nl\0");
        let tree = trees.make(odd.as_bytes()).unwrap();
        let listed = env
            .git(["ls-tree", "-z", "--name-only", &tree])
            .run()
            .unwrap();
        assert_eq!(listed.stdout, b"\"q\"\0n\nl\0");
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
        // a transaction git cannot commit ends that git: no answer, and none after it
        refs.apply(&[format!("update refs/beads/remote {blob} {blob}")])
            .unwrap_err();
        assert_eq!(
            refs.apply(&["delete refs/beads/x".to_owned()]),
            Err(NoAnswer)
        );
    }

    /// AW18. An unrepresentable path in a later chunk rejects the whole request before Git
    /// writes any blob: an empty one, or one with a NUL, which git would end there and so hash
    /// the file its first part names. The same helper can still accept a valid request.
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
        let truncated = [file.as_os_str().as_bytes(), b"\0tail\nline"].concat();
        let truncated = Path::new(std::ffi::OsStr::from_bytes(&truncated));
        assert_eq!(path_line(truncated), None);
        let mut hasher = Hasher::start(&env).unwrap();
        for invalid in [Path::new(""), truncated] {
            let mut paths = vec![file.as_path(); PATHS_AT_A_TIME];
            paths.push(invalid);
            assert_eq!(hasher.hash(&paths), Err(NoAnswer), "{invalid:?}");
            let found = env
                .git(["cat-file", "--batch-check"])
                .input(format!("{oid}\n"))
                .string()
                .unwrap();
            assert_eq!(found, format!("{oid} missing"), "{invalid:?}");
        }
        assert_eq!(hasher.hash(&[&file]).unwrap(), [oid]);
    }

    /// A path git would read another name from (a newline in it, a carriage return at its end, a
    /// leading double quote) is named quoted, and hashed as the file it names: by the session, and
    /// by a standalone `--stdin-paths` given the same lines.
    #[test]
    fn a_path_git_would_misread_is_hashed_as_the_file_it_names() {
        let (dir, env) = repository();
        let names = ["n\nl", "cr\r", "b\\s", "\"q"];
        let files: Vec<std::path::PathBuf> =
            names.iter().map(|name| dir.path().join(name)).collect();
        let mut expected = Vec::new();
        for (file, name) in files.iter().zip(names) {
            std::fs::write(file, name).unwrap();
            let blob = env.git(["hash-object", "--stdin"]).input(name);
            expected.push(blob.string().unwrap());
        }
        let paths: Vec<&Path> = files.iter().map(|file| file.as_path()).collect();
        let mut hasher = Hasher::start(&env).unwrap();
        assert_eq!(hasher.hash(&paths).unwrap(), expected);
        let lines: Vec<u8> = paths
            .iter()
            .flat_map(|path| path_line(path).unwrap())
            .collect();
        let once = env.git(["hash-object", "--stdin-paths"]).input(lines);
        assert_eq!(once.string().unwrap().lines().collect::<Vec<_>>(), expected);
        assert_eq!(path_line(Path::new("\"q")).unwrap(), b"\"\\\"q\"\n");
        assert_eq!(path_line(Path::new("plain")).unwrap(), b"plain\n");
    }

    /// AW17. A bad start or commit acknowledgement reaps the live ref writer immediately.
    /// A later transaction cannot use the complete acknowledgement pair queued behind it.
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

    /// A malformed complete answer reaps the helper before returning, even if nobody retries.
    /// A later hash cannot consume the valid answer queued behind it (AW11, AW13).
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

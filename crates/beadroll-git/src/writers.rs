use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::Oid;
use crate::error::Error;
use crate::objects::ObjectKind;
use crate::runner::Env;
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

git_client!(RawTrees, "mktree", "-z", "--batch");

impl RawTrees {
    pub fn make(&mut self, entries: &[u8]) -> Result<Oid, WriteError> {
        self.session.check()?;
        validate_raw_tree_entries(entries)?;
        let mut request = Vec::with_capacity(entries.len() + 1);
        request.extend_from_slice(entries);
        request.push(0);
        self.session
            .request(|process| {
                process.send(&request)?;
                read_object_name(process)
            })
            .map_err(Into::into)
    }
}

pub fn mktree_z_entry(
    mode: &str,
    kind: ObjectKind,
    oid: &Oid,
    name: &[u8],
) -> Result<Vec<u8>, WriteError> {
    let valid_mode = match kind {
        ObjectKind::Tree => matches!(mode, "040000" | "40000"),
        ObjectKind::Blob => matches!(mode, "100644" | "100755" | "120000"),
        ObjectKind::Commit => mode == "160000",
        ObjectKind::Tag => false,
    };
    let forbidden_name = name.is_empty()
        || name == b"."
        || name == b".."
        || name.eq_ignore_ascii_case(b".git")
        || name.contains(&0)
        || name.contains(&b'/');
    if !valid_mode || forbidden_name {
        return Err(WriteError::Rejected);
    }
    let header = format!("{mode} {} {oid}\t", kind.as_str());
    let mut out = Vec::with_capacity(header.len() + name.len() + 1);
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(name);
    out.push(0);
    Ok(out)
}

pub fn mktree_z(env: &Env, entries: &[u8]) -> Result<Oid, Error> {
    env.check()?;
    if validate_raw_tree_entries(entries).is_err() {
        return Err(Error::Failed {
            command: "mktree".to_owned(),
            said: "invalid NUL-delimited tree input".to_owned(),
        });
    }
    let oid = env.git(["mktree", "-z"]).input(entries.to_vec()).string()?;
    Oid::parse(&oid).ok_or_else(|| Error::Failed {
        command: "mktree".to_owned(),
        said: format!("unexpected mktree output: {oid:?}"),
    })
}

fn validate_raw_tree_entries(entries: &[u8]) -> Result<(), WriteError> {
    let blank = entries.starts_with(&[0]) || entries.windows(2).any(|w| w == [0, 0]);
    if blank || !(entries.is_empty() || entries.ends_with(&[0])) {
        return Err(WriteError::Rejected);
    }
    Ok(())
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
mod tests;

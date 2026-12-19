use std::ffi::OsStr;
use std::path::Path;

use beadroll_git::{
    EndpointCheck, EndpointError, IoError, ObjectFormat, board_local_damage,
    verify_detached_endpoint,
};
use beadroll_store::{Settings, hex_token, layout};

use super::board_publish::ensure_bare_repo;
use crate::error::Error;

pub(crate) fn check_sync_git_real_dir(git_dir: &Path) -> Result<(), Error> {
    let existed = match std::fs::symlink_metadata(git_dir) {
        Ok(meta) if meta.file_type().is_dir() => true,
        Ok(_) => {
            return Err(Error::SyncRepoDamaged(format!(
                "board sync cache {} is not a real directory",
                git_dir.display()
            )));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => return Err(IoError::at(&err, git_dir).into()),
    };
    if !existed {
        return Ok(());
    }
    // Check directories strictly parent-before-child so a regular file at a parent path (e.g.
    // `refs` or `refs/beads`) reports SyncRepoDamaged instead of ENOTDIR on nested children.
    for dir_part in [
        "info",
        "objects",
        "objects/pack",
        "objects/info",
        "refs",
        "refs/beads",
        "refs/beads/fetch",
    ] {
        let child = git_dir.join(dir_part);
        match std::fs::symlink_metadata(&child) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => {
                return Err(Error::SyncRepoDamaged(format!(
                    "board sync cache entry {} is not a real directory",
                    child.display()
                )));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotADirectory => {
                return Err(Error::SyncRepoDamaged(format!(
                    "board sync cache entry {} has a non-directory parent",
                    child.display()
                )));
            }
            Err(err) => return Err(IoError::at(&err, &child).into()),
        }
    }
    for forbidden in [
        "commondir",
        "gitdir",
        "shallow",
        "info/grafts",
        "objects/info/alternates",
        "objects/info/http-alternates",
    ] {
        let entry = git_dir.join(forbidden);
        match std::fs::symlink_metadata(&entry) {
            Ok(_) => {
                return Err(Error::SyncRepoDamaged(format!(
                    "board sync cache contains unexpected redirect file {}",
                    entry.display()
                )));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotADirectory => {
                return Err(Error::SyncRepoDamaged(format!(
                    "board sync cache entry {} has a non-directory parent",
                    entry.display()
                )));
            }
            Err(err) => return Err(IoError::at(&err, &entry).into()),
        }
    }
    check_sync_git_object_fanout(&git_dir.join("objects"))?;
    for file_part in [
        "HEAD",
        "config",
        "packed-refs",
        layout::JOURNAL_MEMO,
        "refs/beads/remote",
    ] {
        let child = git_dir.join(file_part);
        match std::fs::symlink_metadata(&child) {
            Ok(meta) if meta.file_type().is_file() => {}
            Ok(_) => {
                return Err(Error::SyncRepoDamaged(format!(
                    "board sync cache entry {} is not a regular file",
                    child.display()
                )));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotADirectory => {
                return Err(Error::SyncRepoDamaged(format!(
                    "board sync cache entry {} has a non-directory parent",
                    child.display()
                )));
            }
            Err(err) => return Err(IoError::at(&err, &child).into()),
        }
    }
    Ok(())
}

fn check_sync_git_object_fanout(objects_dir: &Path) -> Result<(), Error> {
    let entries = match std::fs::read_dir(objects_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(IoError::at(&err, objects_dir).into()),
    };
    for entry in entries {
        let entry = entry.map_err(|err| IoError::at(&err, objects_dir))?;
        let name = entry.file_name();
        let bytes = name.as_encoded_bytes();
        if bytes.len() == 2 && bytes.iter().all(u8::is_ascii_hexdigit) {
            let ft = entry
                .file_type()
                .map_err(|err| IoError::at(&err, entry.path()))?;
            if !ft.is_dir() {
                return Err(Error::SyncRepoDamaged(format!(
                    "board sync cache entry {} is not a real directory",
                    entry.path().display()
                )));
            }
        }
    }
    Ok(())
}

pub(crate) fn map_endpoint_error(error: EndpointError) -> Error {
    match error {
        EndpointError::Rejected(message) => Error::Store(beadroll_store::Error::Config(message)),
        EndpointError::Git(error) => error.into(),
    }
}

pub(super) fn map_board_endpoint_error(git_dir: &Path, error: EndpointError) -> Error {
    match error {
        EndpointError::Git(git_err) => {
            let msg = git_err.to_string();
            if super::board::is_board_local_fs_error(git_dir, &msg) {
                return map_endpoint_error(EndpointError::Git(git_err));
            }
            let sync_config = git_dir.join("config");
            let sync_packed = git_dir.join("packed-refs");
            if board_local_damage(&msg)
                || msg.contains(sync_config.to_string_lossy().as_ref())
                || msg.contains(sync_packed.to_string_lossy().as_ref())
                || msg.contains("--local can only be used inside a git repository")
                || msg.contains("not a git repository")
            {
                Error::SyncRepoDamaged(format!(
                    "this machine's sync repository {} is damaged; it holds nothing that is not \
                     also in events/ or on the remote, so bead makes it again (the damaged one is \
                     kept beside it as sync.git.damaged-<time>); if this persists, delete it and \
                     run the command again. git said: {msg}",
                    git_dir.display()
                ))
            } else if matches!(git_err, beadroll_git::Error::Timeout { .. }) {
                Error::GitError(format!("endpoint validation timed out: {git_err}"))
            } else {
                map_endpoint_error(EndpointError::Git(git_err))
            }
        }
        other => map_endpoint_error(other),
    }
}

fn quarantine_board_sync_git(git_dir: &Path, stamp_ns: i128) -> Result<(), Error> {
    let aside = git_dir.with_file_name(format!("sync.git.damaged-{stamp_ns}"));
    match std::fs::rename(git_dir, &aside) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(IoError::at(&err, &aside).into()),
    }
}

pub(crate) fn verify_or_rebuild_board_sync_git(
    settings: &Settings,
    sync_git: &Path,
    object_format: ObjectFormat,
    remote_raw: &str,
    expected_endpoint: &str,
    ssh_command: Option<&str>,
) -> Result<(), Error> {
    let mut rebuilt = false;
    loop {
        let attempt = ensure_bare_repo(&settings.git, sync_git, object_format).and_then(|()| {
            verify_detached_endpoint(
                &settings.git,
                &hex_token(16),
                sync_git,
                OsStr::new(remote_raw),
                EndpointCheck::Pinned { expected_endpoint },
                ssh_command.map(OsStr::new),
            )
            .map(|verified| {
                let _ = verified.finish();
            })
            .map_err(|error| map_board_endpoint_error(sync_git, error))
        });
        match attempt {
            Ok(()) => return Ok(()),
            Err(Error::SyncRepoDamaged(_)) if !rebuilt => {
                rebuilt = true;
                quarantine_board_sync_git(sync_git, settings.clock.real_ns())?;
            }
            Err(err) => return Err(err),
        }
    }
}

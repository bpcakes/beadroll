use std::path::{Path, PathBuf};

use beadroll_git::IoError;
use beadroll_store::layout::SYNC_GIT_DAMAGED_PREFIX;
use beadroll_store::{Clock, hex_token};

use crate::error::Error;

/// Moves a damaged `sync.git` aside and keeps it, under the name `bead info` lists.
pub(super) fn keep_damaged(git_dir: &Path, clock: &Clock) -> Result<PathBuf, Error> {
    let aside = git_dir.with_file_name(format!("{SYNC_GIT_DAMAGED_PREFIX}{}", clock.real_ns()));
    move_aside(git_dir, &aside)?;
    Ok(aside)
}

/// Removes a `sync.git` of another object format. It is renamed first, so that a removal cut short
/// leaves no part of it under the name git is given; what is left then costs only space.
pub(super) fn discard(git_dir: &Path) -> Result<(), Error> {
    let stale = git_dir.with_file_name(format!(".sync.{}.stale", hex_token(32)));
    move_aside(git_dir, &stale)?;
    let _ = std::fs::remove_dir_all(&stale);
    Ok(())
}

fn move_aside(git_dir: &Path, aside: &Path) -> Result<(), Error> {
    match std::fs::rename(git_dir, aside) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(IoError::at(&error, aside).into())
        }
        _ => Ok(()),
    }
}

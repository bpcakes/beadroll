use std::io::{self, Read as _};
use std::os::fd::OwnedFd;
use std::path::Path;

use beadroll_core::id::ReplicaId;
use beadroll_git::IoError;
use rustix::fs::{AtFlags, FileType};

use super::super::BoardWsLock;
use super::super::io::{
    PreparedBoardFile, dir_entry_names_at, open_existing_dir_nofollow, open_existing_subdir_at,
    open_or_create_private_subdir_nofollow, open_pinned_regular_at,
};
use super::manifest::{
    REKEY_QUARANTINE_DIR, REKEY_SEGMENTS_DIR, RekeyClearUncertain, RekeyManifest,
};
use super::{RekeyRecoveryReport, remove_stage_dir_nofollow};
use crate::error::Error;
use crate::failpoint::{Failpoints, Fired};
use crate::fs::flush_dir;
use crate::layout;

fn check_rekey_failpoint(failpoints: &Failpoints, point: &'static str) -> Result<(), Error> {
    if let Some(Fired::Error(_)) = failpoints.hit(point) {
        return Err(Error::io_message(format!(
            "injected failure at failpoint {point}"
        )));
    }
    Ok(())
}

/// Complete or abort any leftover `.rekey-<replica>/` staging directories under `ws.lock`.
/// Promotes staged work when `binding.replica == <replica>` and deletes uncommitted staging dirs
/// when `binding.replica != <replica>`.
pub fn recover_rekey_locked(ws_lock: &BoardWsLock<'_>) -> Result<RekeyRecoveryReport, Error> {
    let store_dir = ws_lock.store().dir();
    let store_fd = open_existing_dir_nofollow(store_dir)?;
    let entries = dir_entry_names_at(&store_fd, store_dir)?;
    let failpoints = &ws_lock.workspace().settings.failpoints;
    let mut report = RekeyRecoveryReport::default();

    for name in entries {
        let Some(suffix) = name.strip_prefix(layout::BOARD_REKEY_PREFIX) else {
            continue;
        };
        let stage_path = store_dir.join(&name);
        let stat = rustix::fs::statat(&store_fd, &name, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|err| IoError::at(&io::Error::from(err), &stage_path))?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
            return Err(Error::io_message(format!(
                "rekey staging path is not a real directory: {}",
                stage_path.display()
            )));
        }
        let Some(dir_replica) = ReplicaId::parse(suffix) else {
            return Err(Error::Config(format!(
                "invalid rekey staging directory name {name:?} in {}",
                store_dir.display()
            )));
        };

        if dir_replica == ws_lock.binding().replica {
            promote_committed_rekey(ws_lock, &store_fd, &name, &stage_path, failpoints)?;
            report.promoted += 1;
        } else {
            remove_stage_dir_nofollow(&store_fd, store_dir, &name)?;
            flush_dir(store_dir, Some(&store_fd), &stage_path, failpoints)?;
            report.cleaned_uncommitted += 1;
        }
    }

    Ok(report)
}

fn promote_committed_rekey(
    ws_lock: &BoardWsLock<'_>,
    store_fd: &OwnedFd,
    stage_name: &str,
    stage_dir: &Path,
    failpoints: &Failpoints,
) -> Result<(), Error> {
    let manifest = RekeyManifest::read(stage_dir)?;
    let binding = ws_lock.binding();
    if manifest.new_replica != binding.replica || manifest.binding_epoch != binding.binding_epoch {
        return Err(Error::Config(format!(
            "rekey manifest in {} does not match binding (replica {}, epoch {})",
            stage_dir.display(),
            binding.replica,
            binding.binding_epoch
        )));
    }
    let stage_fd = open_existing_dir_nofollow(stage_dir)?;
    let store_dir = ws_lock.store().dir();

    if !manifest.segments.is_empty() {
        let (events_fd, events_path) =
            open_or_create_private_subdir_nofollow(store_dir, layout::EVENTS, failpoints)?;
        let (dst_fd, dst_path) = open_or_create_private_subdir_nofollow(
            &events_path,
            manifest.new_replica.as_str(),
            failpoints,
        )?;
        promote_file_list(
            &stage_fd,
            stage_dir,
            REKEY_SEGMENTS_DIR,
            &dst_fd,
            &dst_path,
            &manifest.segments,
            failpoints,
        )?;
        flush_dir(&events_path, Some(&events_fd), &dst_path, failpoints)?;
    }

    check_rekey_failpoint(failpoints, "rekey.after-promote-segments")?;

    if !manifest.quarantine.is_empty() {
        let (events_fd, events_path) =
            open_or_create_private_subdir_nofollow(store_dir, layout::EVENTS, failpoints)?;
        let (dst_fd, dst_path) = open_or_create_private_subdir_nofollow(
            &events_path,
            manifest.old_replica.as_str(),
            failpoints,
        )?;
        promote_file_list(
            &stage_fd,
            stage_dir,
            REKEY_QUARANTINE_DIR,
            &dst_fd,
            &dst_path,
            &manifest.quarantine,
            failpoints,
        )?;
        flush_dir(&events_path, Some(&events_fd), &dst_path, failpoints)?;
    }

    if !manifest.truncate_old.is_empty() || !manifest.remove_old.is_empty() {
        apply_old_replica_cleanup(ws_lock, &manifest, failpoints)?;
    }

    if manifest.clear_uncertain_push == RekeyClearUncertain::Clear {
        ws_lock.clear_uncertain_push()?;
    }

    check_rekey_failpoint(failpoints, "rekey.before-cleanup")?;

    drop(stage_fd);
    remove_stage_dir_nofollow(store_fd, store_dir, stage_name)?;
    flush_dir(store_dir, Some(store_fd), stage_dir, failpoints)
}

fn promote_file_list(
    stage_fd: &OwnedFd,
    stage_dir: &Path,
    sub_name: &str,
    dst_fd: &OwnedFd,
    dst_dir: &Path,
    files: &[String],
    failpoints: &Failpoints,
) -> Result<(), Error> {
    let src_opt = open_existing_subdir_at(stage_fd, stage_dir, sub_name)?;
    for name in files {
        let dst_path = dst_dir.join(name);
        let dst_present = match rustix::fs::statat(dst_fd, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::RegularFile => true,
            Ok(_) => {
                return Err(Error::io_message(format!(
                    "rekey destination is not a regular file: {}",
                    dst_path.display()
                )));
            }
            Err(rustix::io::Errno::NOENT) => false,
            Err(err) => return Err(IoError::at(&io::Error::from(err), &dst_path).into()),
        };

        let Some((src_fd, src_dir)) = src_opt.as_ref() else {
            if dst_present {
                continue;
            }
            return Err(Error::Config(format!(
                "committed rekey is missing staged file {}",
                stage_dir.join(sub_name).join(name).display()
            )));
        };
        let src_path = src_dir.join(name);
        match rustix::fs::statat(src_fd, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::RegularFile => {
                if !dst_present {
                    rustix::fs::renameat(src_fd, name, dst_fd, name)
                        .map_err(|err| IoError::at(&io::Error::from(err), &dst_path))?;
                } else {
                    rustix::fs::unlinkat(src_fd, name, AtFlags::empty())
                        .map_err(|err| IoError::at(&io::Error::from(err), &src_path))?;
                }
            }
            Ok(_) => {
                return Err(Error::io_message(format!(
                    "rekey staged entry is not a regular file: {}",
                    src_path.display()
                )));
            }
            Err(rustix::io::Errno::NOENT) => {
                if !dst_present {
                    return Err(Error::Config(format!(
                        "committed rekey lost staged file {}",
                        src_path.display()
                    )));
                }
            }
            Err(err) => return Err(IoError::at(&io::Error::from(err), &src_path).into()),
        }
    }
    flush_dir(dst_dir, Some(dst_fd), dst_dir, failpoints)
}

fn apply_old_replica_cleanup(
    ws_lock: &BoardWsLock<'_>,
    manifest: &RekeyManifest,
    failpoints: &Failpoints,
) -> Result<(), Error> {
    let old_dir = ws_lock
        .workspace()
        .events_dir
        .join(manifest.old_replica.as_str());
    let old_fd = open_existing_dir_nofollow(&old_dir)?;
    let stamp = &manifest.archive_stamp;

    for file_name in manifest.remove_old.iter().rev() {
        let file_path = old_dir.join(file_name);
        let archive_name = format!("{file_name}.fork-{stamp}");
        match open_pinned_regular_at(&old_fd, file_name) {
            Ok(mut file) => {
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)
                    .map_err(|err| IoError::at(&err, &file_path))?;
                drop(file);
                ensure_archive_file(&old_fd, &old_dir, &archive_name, &bytes, failpoints)?;
                rustix::fs::unlinkat(&old_fd, file_name, AtFlags::empty())
                    .map_err(|err| IoError::at(&io::Error::from(err), &file_path))?;
                flush_dir(&old_dir, Some(&old_fd), &file_path, failpoints)?;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                verify_regular_present(&old_fd, &old_dir, &archive_name)?;
            }
            Err(err) => return Err(IoError::at(&err, &file_path).into()),
        }
    }

    for trunc in &manifest.truncate_old {
        let file_path = old_dir.join(&trunc.file);
        let archive_name = format!("{}.fork-{stamp}", trunc.file);
        let mut file = open_pinned_regular_at(&old_fd, &trunc.file)
            .map_err(|err| IoError::at(&err, &file_path))?;
        let len = file
            .metadata()
            .map_err(|err| IoError::at(&err, &file_path))?
            .len();
        if len == trunc.keep_len {
            continue;
        }
        if len != trunc.orig_len {
            return Err(Error::Config(format!(
                "rekey recovery found unexpected length {len} for {} (expected {} or {})",
                file_path.display(),
                trunc.orig_len,
                trunc.keep_len
            )));
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|err| IoError::at(&err, &file_path))?;
        drop(file);
        let keep = usize::try_from(trunc.keep_len).map_err(|_| {
            Error::io_message(format!(
                "rekey keep_len exceeds addressable size: {}",
                file_path.display()
            ))
        })?;
        ensure_archive_file(&old_fd, &old_dir, &archive_name, &bytes[keep..], failpoints)?;
        let prepared = PreparedBoardFile::prepare(
            &old_dir,
            &trunc.file,
            &bytes[..keep],
            u64::MAX,
            failpoints,
        )?;
        let committed = prepared.commit_rename(failpoints)?;
        committed.flush(failpoints)?;
    }

    Ok(())
}

fn verify_regular_present(dir_fd: &OwnedFd, dir: &Path, name: &str) -> Result<(), Error> {
    let path = dir.join(name);
    let stat = rustix::fs::statat(dir_fd, name, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|err| IoError::at(&io::Error::from(err), &path))?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(Error::io_message(format!(
            "rekey archive entry is not a regular file: {}",
            path.display()
        )));
    }
    Ok(())
}

fn ensure_archive_file(
    dir_fd: &OwnedFd,
    dir: &Path,
    archive_name: &str,
    bytes: &[u8],
    failpoints: &Failpoints,
) -> Result<(), Error> {
    let archive_path = dir.join(archive_name);
    match rustix::fs::statat(dir_fd, archive_name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::RegularFile => Ok(()),
        Ok(_) => Err(Error::io_message(format!(
            "rekey archive path is not a regular file: {}",
            archive_path.display()
        ))),
        Err(rustix::io::Errno::NOENT) => {
            let prepared =
                PreparedBoardFile::prepare(dir, archive_name, bytes, u64::MAX, failpoints)?;
            let committed = prepared.commit_rename(failpoints)?;
            committed.flush(failpoints)
        }
        Err(err) => Err(IoError::at(&io::Error::from(err), &archive_path).into()),
    }
}

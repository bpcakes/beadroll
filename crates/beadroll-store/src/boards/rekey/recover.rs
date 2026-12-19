use std::io;
use std::os::fd::OwnedFd;
use std::path::Path;

use beadroll_core::id::ReplicaId;
use beadroll_git::IoError;
use rustix::fs::{AtFlags, FileType};

use super::super::BoardWsLock;
use super::super::io::{
    dir_entry_names_at, open_existing_dir_nofollow, open_existing_subdir_at,
    open_or_create_private_subdir_nofollow,
};
use super::manifest::{
    InstallOldSpec, REKEY_OLD_SEGMENTS_DIR, REKEY_QUARANTINE_DIR, REKEY_SEGMENTS_DIR,
    RekeyClearUncertain, RekeyManifest, StagedFileDigest,
};
use super::old_cleanup::{
    apply_old_replica_cleanup, inspect_install_old_destination, remove_stage_dir_nofollow,
    verify_file_matches_digest,
};
use super::{RekeyRecoveryReport, rekey_cleanup_dir_name};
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

/// Complete or abort any leftover `.rekey-<replica>/` and `.rekey-done-<replica>/` staging
/// directories under `ws.lock`. Sweeps retired `.rekey-done-*` directories first without reading
/// manifests, then promotes active `.rekey-<R>` when `binding.replica == R` or retires uncommitted
/// staging dirs when `binding.replica != R`.
pub fn recover_rekey_locked(ws_lock: &BoardWsLock<'_>) -> Result<RekeyRecoveryReport, Error> {
    let store_dir = ws_lock.store().dir();
    let store_fd = open_existing_dir_nofollow(store_dir)?;
    let entries = dir_entry_names_at(&store_fd, store_dir)?;
    let failpoints = &ws_lock.workspace().settings.failpoints;
    let mut report = RekeyRecoveryReport::default();

    // Pass 1: sweep any already-retired tombstone directories (restartable even if manifest.json
    // was already deleted before a crash). Only match strict `.rekey-done-<ReplicaId>` names so
    // unrelated operator directories are never touched.
    for name in &entries {
        super::super::sweep::remove_store_temp(&store_fd, name);
        let Some(suffix) = name.strip_prefix(layout::BOARD_REKEY_CLEANUP_PREFIX) else {
            continue;
        };
        if ReplicaId::parse(suffix).is_none() {
            continue;
        }
        let done_path = store_dir.join(name);
        ensure_real_directory(&store_fd, name, &done_path)?;
        // Establish store-directory durability of the tombstone rename before deleting contents in
        // case a prior run crashed between `renameat` and `flush_dir`.
        flush_dir(store_dir, Some(&store_fd), &done_path, failpoints)?;
        remove_stage_dir_nofollow(&store_fd, store_dir, name, failpoints)?;
        flush_dir(store_dir, Some(&store_fd), &done_path, failpoints)?;
        report.swept_retired += 1;
    }

    // Pass 2: promote committed active stages or retire uncommitted ones.
    for name in &entries {
        if name.starts_with(layout::BOARD_REKEY_CLEANUP_PREFIX) {
            continue;
        }
        let Some(suffix) = name.strip_prefix(layout::BOARD_REKEY_PREFIX) else {
            continue;
        };
        let stage_path = store_dir.join(name);
        ensure_real_directory(&store_fd, name, &stage_path)?;
        let Some(dir_replica) = ReplicaId::parse(suffix) else {
            return Err(Error::Config(format!(
                "invalid rekey staging directory name {name:?} in {}",
                store_dir.display()
            )));
        };

        if dir_replica == ws_lock.binding().replica {
            promote_committed_rekey(
                ws_lock,
                &store_fd,
                name,
                &stage_path,
                dir_replica,
                failpoints,
            )?;
            report.promoted += 1;
        } else {
            retire_and_remove_stage(&store_fd, store_dir, name, dir_replica, failpoints)?;
            report.cleaned_uncommitted += 1;
        }
    }

    Ok(report)
}

fn ensure_real_directory(store_fd: &OwnedFd, name: &str, path: &Path) -> Result<(), Error> {
    let stat = rustix::fs::statat(store_fd, name, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|err| IoError::at(&io::Error::from(err), path))?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        return Err(Error::io_message(format!(
            "rekey staging path is not a real directory: {}",
            path.display()
        )));
    }
    Ok(())
}

fn retire_and_remove_stage(
    store_fd: &OwnedFd,
    store_dir: &Path,
    stage_name: &str,
    replica: ReplicaId,
    failpoints: &Failpoints,
) -> Result<(), Error> {
    let done_name = rekey_cleanup_dir_name(replica);
    let done_path = store_dir.join(&done_name);
    // Atomically move out of `.rekey-<R>` into `.rekey-done-<R>` BEFORE deleting any contents so
    // a crash mid-cleanup can never re-enter manifest promotion on the next open.
    rustix::fs::renameat(store_fd, stage_name, store_fd, &done_name)
        .map_err(|err| IoError::at(&io::Error::from(err), &done_path))?;
    flush_dir(store_dir, Some(store_fd), &done_path, failpoints)?;
    check_rekey_failpoint(failpoints, "rekey.after-retire-stage")?;
    remove_stage_dir_nofollow(store_fd, store_dir, &done_name, failpoints)?;
    flush_dir(store_dir, Some(store_fd), &done_path, failpoints)
}

fn promote_committed_rekey(
    ws_lock: &BoardWsLock<'_>,
    store_fd: &OwnedFd,
    stage_name: &str,
    stage_dir: &Path,
    dir_replica: ReplicaId,
    failpoints: &Failpoints,
) -> Result<(), Error> {
    let Some((stage_fd, _)) = open_existing_subdir_at(store_fd, ws_lock.store().dir(), stage_name)?
    else {
        return Ok(());
    };
    let manifest = RekeyManifest::read_at(&stage_fd, stage_dir)?;
    let binding = ws_lock.binding();
    if manifest.new_replica != binding.replica || manifest.binding_epoch != binding.binding_epoch {
        return Err(Error::Config(format!(
            "rekey manifest in {} does not match binding (replica {}, epoch {})",
            stage_dir.display(),
            binding.replica,
            binding.binding_epoch
        )));
    }
    let store_dir = ws_lock.store().dir();

    // Establish binding.json durability before performing any destructive promotion on restart.
    flush_dir(
        store_dir,
        Some(store_fd),
        &store_dir.join(layout::BOARD_BINDING),
        failpoints,
    )?;

    promote_file_list(
        ws_lock,
        &stage_fd,
        stage_dir,
        REKEY_SEGMENTS_DIR,
        manifest.new_replica,
        manifest.segments.iter().map(Promotion::File),
        failpoints,
    )?;

    check_rekey_failpoint(failpoints, "rekey.after-promote-segments")?;

    promote_file_list(
        ws_lock,
        &stage_fd,
        stage_dir,
        REKEY_QUARANTINE_DIR,
        manifest.old_replica,
        manifest.quarantine.iter().map(Promotion::File),
        failpoints,
    )?;

    if !manifest.truncate_old.is_empty() || !manifest.remove_old.is_empty() {
        apply_old_replica_cleanup(ws_lock, &manifest, failpoints)?;
    }

    promote_file_list(
        ws_lock,
        &stage_fd,
        stage_dir,
        REKEY_OLD_SEGMENTS_DIR,
        manifest.old_replica,
        manifest.install_old.iter().map(Promotion::OldSegment),
        failpoints,
    )?;

    if manifest.clear_uncertain_push == RekeyClearUncertain::Clear {
        ws_lock.clear_uncertain_push()?;
    }

    check_rekey_failpoint(failpoints, "rekey.before-cleanup")?;

    drop(stage_fd);
    retire_and_remove_stage(store_fd, store_dir, stage_name, dir_replica, failpoints)
}

enum Promotion<'a> {
    File(&'a StagedFileDigest),
    OldSegment(&'a InstallOldSpec),
}

impl Promotion<'_> {
    fn digest(&self) -> (&str, u64, &str) {
        match self {
            Self::File(item) => (&item.file, item.len, &item.sha256),
            Self::OldSegment(item) => (&item.file, item.len, &item.sha256),
        }
    }

    fn already_installed(
        &self,
        dst_fd: &OwnedFd,
        dst_dir: &Path,
        failpoints: &Failpoints,
    ) -> Result<bool, Error> {
        let item = match self {
            Self::OldSegment(old) => {
                return inspect_install_old_destination(dst_fd, dst_dir, old, failpoints);
            }
            Self::File(file) => file,
        };
        let dst_path = dst_dir.join(&item.file);
        match rustix::fs::statat(dst_fd, &item.file, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::RegularFile => {
                verify_file_matches_digest(
                    dst_fd,
                    dst_dir,
                    &item.file,
                    item.len,
                    &item.sha256,
                    "existing rekey destination",
                )?;
                Ok(true)
            }
            Ok(_) => Err(Error::io_message(format!(
                "rekey destination is not a regular file: {}",
                dst_path.display()
            ))),
            Err(rustix::io::Errno::NOENT) => Ok(false),
            Err(err) => Err(IoError::at(&io::Error::from(err), &dst_path).into()),
        }
    }
}

fn promote_file_list<'a>(
    ws_lock: &BoardWsLock<'_>,
    stage_fd: &OwnedFd,
    stage_dir: &Path,
    sub_name: &str,
    replica: ReplicaId,
    files: impl ExactSizeIterator<Item = Promotion<'a>>,
    failpoints: &Failpoints,
) -> Result<(), Error> {
    if files.len() == 0 {
        return Ok(());
    }

    let (events_fd, events_path) =
        open_or_create_private_subdir_nofollow(ws_lock.store().dir(), layout::EVENTS, failpoints)?;
    let (dst_fd, dst_dir) =
        open_or_create_private_subdir_nofollow(&events_path, replica.as_str(), failpoints)?;
    let src_opt = open_existing_subdir_at(stage_fd, stage_dir, sub_name)?;
    for item in files {
        let installed = item.already_installed(&dst_fd, &dst_dir, failpoints)?;
        let (name, len, sha256) = item.digest();
        let (description, entry, digest_label) = match item {
            Promotion::File(_) => ("file", "entry", "staged rekey file"),
            Promotion::OldSegment(_) => (
                "old-replica segment",
                "old-replica entry",
                "staged old-replica segment",
            ),
        };

        let Some((src_fd, src_dir)) = src_opt.as_ref() else {
            if installed {
                continue;
            }
            return Err(Error::Config(format!(
                "committed rekey is missing staged {description} {}",
                stage_dir.join(sub_name).join(name).display()
            )));
        };
        let src_path = src_dir.join(name);
        match rustix::fs::statat(src_fd, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::RegularFile => {
                if installed {
                    rustix::fs::unlinkat(src_fd, name, AtFlags::empty())
                        .map_err(|err| IoError::at(&io::Error::from(err), &src_path))?;
                } else {
                    verify_file_matches_digest(src_fd, src_dir, name, len, sha256, digest_label)?;
                    rustix::fs::renameat(src_fd, name, &dst_fd, name)
                        .map_err(|err| IoError::at(&io::Error::from(err), dst_dir.join(name)))?;
                }
            }
            Ok(_) => {
                return Err(Error::io_message(format!(
                    "rekey staged {entry} is not a regular file: {}",
                    src_path.display()
                )));
            }
            Err(rustix::io::Errno::NOENT) => {
                if !installed {
                    return Err(Error::Config(format!(
                        "committed rekey lost staged {description} {}",
                        src_path.display()
                    )));
                }
            }
            Err(err) => return Err(IoError::at(&io::Error::from(err), &src_path).into()),
        }
    }

    flush_dir(&dst_dir, Some(&dst_fd), &dst_dir, failpoints)?;
    flush_dir(&events_path, Some(&events_fd), &dst_dir, failpoints)
}

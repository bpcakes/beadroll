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
    REKEY_QUARANTINE_DIR, REKEY_SEGMENTS_DIR, RekeyClearUncertain, RekeyManifest, StagedFileDigest,
    sha256_hex,
};
use super::{RekeyRecoveryReport, rekey_cleanup_dir_name, remove_stage_dir_nofollow};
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
        let Some(suffix) = name.strip_prefix(layout::BOARD_REKEY_CLEANUP_PREFIX) else {
            continue;
        };
        if ReplicaId::parse(suffix).is_none() {
            continue;
        }
        let done_path = store_dir.join(name);
        ensure_real_directory(&store_fd, name, &done_path)?;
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
    retire_and_remove_stage(store_fd, store_dir, stage_name, dir_replica, failpoints)
}

fn verify_file_matches_digest(
    dir_fd: &OwnedFd,
    dir: &Path,
    name: &str,
    expected_len: u64,
    expected_sha256: &str,
    label: &str,
) -> Result<(), Error> {
    let path = dir.join(name);
    let mut file = open_pinned_regular_at(dir_fd, name).map_err(|err| IoError::at(&err, &path))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|err| IoError::at(&err, &path))?;
    if bytes.len() as u64 != expected_len || sha256_hex(&bytes) != expected_sha256 {
        return Err(Error::Config(format!(
            "{label} {} does not match manifest digest (expected {} bytes, sha256 {}); refusing to promote, overwrite, or discard",
            path.display(),
            expected_len,
            expected_sha256
        )));
    }
    Ok(())
}

fn promote_file_list(
    stage_fd: &OwnedFd,
    stage_dir: &Path,
    sub_name: &str,
    dst_fd: &OwnedFd,
    dst_dir: &Path,
    files: &[StagedFileDigest],
    failpoints: &Failpoints,
) -> Result<(), Error> {
    let src_opt = open_existing_subdir_at(stage_fd, stage_dir, sub_name)?;
    for item in files {
        let dst_path = dst_dir.join(&item.file);
        let dst_present = match rustix::fs::statat(dst_fd, &item.file, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::RegularFile => {
                verify_file_matches_digest(
                    dst_fd,
                    dst_dir,
                    &item.file,
                    item.len,
                    &item.sha256,
                    "existing rekey destination",
                )?;
                true
            }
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
                stage_dir.join(sub_name).join(&item.file).display()
            )));
        };
        let src_path = src_dir.join(&item.file);
        match rustix::fs::statat(src_fd, &item.file, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::RegularFile => {
                if !dst_present {
                    verify_file_matches_digest(
                        src_fd,
                        src_dir,
                        &item.file,
                        item.len,
                        &item.sha256,
                        "staged rekey file",
                    )?;
                    rustix::fs::renameat(src_fd, &item.file, dst_fd, &item.file)
                        .map_err(|err| IoError::at(&io::Error::from(err), &dst_path))?;
                } else {
                    rustix::fs::unlinkat(src_fd, &item.file, AtFlags::empty())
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

    for rem in manifest.remove_old.iter().rev() {
        let file_path = old_dir.join(&rem.file);
        match open_pinned_regular_at(&old_fd, &rem.file) {
            Ok(mut file) => {
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)
                    .map_err(|err| IoError::at(&err, &file_path))?;
                drop(file);
                if bytes.len() as u64 != rem.orig_len || sha256_hex(&bytes) != rem.archive_sha256 {
                    return Err(Error::Config(format!(
                        "rekey segment {} changed before archival (expected {} bytes, sha256 {})",
                        file_path.display(),
                        rem.orig_len,
                        rem.archive_sha256
                    )));
                }
                ensure_archive_file_verified(
                    &old_fd,
                    &old_dir,
                    &rem.archive_name,
                    &bytes,
                    rem.orig_len,
                    &rem.archive_sha256,
                    failpoints,
                )?;
                rustix::fs::unlinkat(&old_fd, &rem.file, AtFlags::empty())
                    .map_err(|err| IoError::at(&io::Error::from(err), &file_path))?;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                verify_file_matches_digest(
                    &old_fd,
                    &old_dir,
                    &rem.archive_name,
                    rem.orig_len,
                    &rem.archive_sha256,
                    "rekey archive",
                )?;
            }
            Err(err) => return Err(IoError::at(&err, &file_path).into()),
        }
    }

    for trunc in &manifest.truncate_old {
        apply_truncate_old_entry(&old_fd, &old_dir, trunc, failpoints)?;
    }

    // Always re-establish parent directory durability even when restarting after already-finished
    // unlink/truncate branches so staging retirement never outruns directory persistence.
    flush_dir(&old_dir, Some(&old_fd), &old_dir, failpoints)
}

fn apply_truncate_old_entry(
    old_fd: &OwnedFd,
    old_dir: &Path,
    trunc: &super::manifest::TruncateOldSpec,
    failpoints: &Failpoints,
) -> Result<(), Error> {
    let file_path = old_dir.join(&trunc.file);
    let expected_archived_len = trunc.orig_len.saturating_sub(trunc.keep_len);
    let mut file =
        open_pinned_regular_at(old_fd, &trunc.file).map_err(|err| IoError::at(&err, &file_path))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|err| IoError::at(&err, &file_path))?;
    drop(file);
    if bytes.len() as u64 == trunc.keep_len {
        if sha256_hex(&bytes) != trunc.keep_sha256 {
            return Err(Error::Config(format!(
                "rekey truncated segment {} does not match manifest keep digest",
                file_path.display()
            )));
        }
        return verify_file_matches_digest(
            old_fd,
            old_dir,
            &trunc.archive_name,
            expected_archived_len,
            &trunc.archive_sha256,
            "rekey archive",
        );
    }
    if bytes.len() as u64 != trunc.orig_len {
        return Err(Error::Config(format!(
            "rekey recovery found unexpected length {} for {} (expected {} or {})",
            bytes.len(),
            file_path.display(),
            trunc.orig_len,
            trunc.keep_len
        )));
    }
    let keep = usize::try_from(trunc.keep_len).map_err(|_| {
        Error::io_message(format!(
            "rekey keep_len exceeds addressable size: {}",
            file_path.display()
        ))
    })?;
    let Some((kept, archived)) = bytes.split_at_checked(keep) else {
        return Err(Error::Config(format!(
            "rekey segment {} shorter than keep_len {}",
            file_path.display(),
            trunc.keep_len
        )));
    };
    if sha256_hex(kept) != trunc.keep_sha256 || sha256_hex(archived) != trunc.archive_sha256 {
        return Err(Error::Config(format!(
            "rekey segment {} content does not match manifest digests",
            file_path.display()
        )));
    }
    ensure_archive_file_verified(
        old_fd,
        old_dir,
        &trunc.archive_name,
        archived,
        expected_archived_len,
        &trunc.archive_sha256,
        failpoints,
    )?;
    let prepared = PreparedBoardFile::prepare(old_dir, &trunc.file, kept, u64::MAX, failpoints)?;
    let committed = prepared.commit_rename(failpoints)?;
    committed.flush(failpoints)
}

fn ensure_archive_file_verified(
    dir_fd: &OwnedFd,
    dir: &Path,
    archive_name: &str,
    bytes: &[u8],
    expected_len: u64,
    expected_sha256: &str,
    failpoints: &Failpoints,
) -> Result<(), Error> {
    let archive_path = dir.join(archive_name);
    match rustix::fs::statat(dir_fd, archive_name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::RegularFile => {
            verify_file_matches_digest(
                dir_fd,
                dir,
                archive_name,
                expected_len,
                expected_sha256,
                "rekey archive",
            )
        }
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

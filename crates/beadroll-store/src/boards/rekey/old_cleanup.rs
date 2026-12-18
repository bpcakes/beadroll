use std::collections::BTreeMap;
use std::io::{self, Read as _};
use std::os::fd::OwnedFd;
use std::path::Path;

use beadroll_git::IoError;
use rustix::fs::{AtFlags, FileType};

use super::super::BoardWsLock;
use super::super::io::{
    PreparedBoardFile, dir_entry_names_at, open_existing_dir_nofollow, open_existing_subdir_at,
    open_or_create_private_subdir_nofollow, open_pinned_regular_at,
};
use super::manifest::{
    InstallOldSpec, REKEY_OLD_SEGMENTS_DIR, RekeyManifest, TruncateOldSpec, sha256_hex,
};
use crate::error::Error;
use crate::failpoint::{Failpoints, Fired};
use crate::fs::flush_dir;
use crate::layout;

pub(super) fn verify_file_matches_digest(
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

pub(super) fn apply_old_replica_cleanup(
    ws_lock: &BoardWsLock<'_>,
    manifest: &RekeyManifest,
    failpoints: &Failpoints,
) -> Result<(), Error> {
    let old_dir = ws_lock
        .workspace()
        .events_dir
        .join(manifest.old_replica.as_str());
    let old_fd = open_existing_dir_nofollow(&old_dir)?;
    let install_map: BTreeMap<&str, &InstallOldSpec> = manifest
        .install_old
        .iter()
        .map(|item| (item.file.as_str(), item))
        .collect();

    for rem in manifest.remove_old.iter().rev() {
        let file_path = old_dir.join(&rem.file);
        match open_pinned_regular_at(&old_fd, &rem.file) {
            Ok(mut file) => {
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)
                    .map_err(|err| IoError::at(&err, &file_path))?;
                drop(file);
                let digest = sha256_hex(&bytes);
                if let Some(installed) = install_map.get(rem.file.as_str())
                    && bytes.len() as u64 == installed.len
                    && digest == installed.sha256
                {
                    verify_file_matches_digest(
                        &old_fd,
                        &old_dir,
                        &rem.archive_name,
                        rem.orig_len,
                        &rem.archive_sha256,
                        "rekey archive",
                    )?;
                    continue;
                }
                if bytes.len() as u64 != rem.orig_len || digest != rem.archive_sha256 {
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
        let installed = install_map.get(trunc.file.as_str()).copied();
        apply_truncate_old_entry(&old_fd, &old_dir, trunc, installed, failpoints)?;
    }

    // Always re-establish parent directory durability even when restarting after already-finished
    // unlink/truncate branches so staging retirement never outruns directory persistence.
    flush_dir(&old_dir, Some(&old_fd), &old_dir, failpoints)
}

pub(super) fn promote_old_replica_segments(
    ws_lock: &BoardWsLock<'_>,
    stage_fd: &OwnedFd,
    stage_dir: &Path,
    manifest: &RekeyManifest,
    failpoints: &Failpoints,
) -> Result<(), Error> {
    if manifest.install_old.is_empty() {
        return Ok(());
    }
    let store_dir = ws_lock.store().dir();
    let (events_fd, events_path) =
        open_or_create_private_subdir_nofollow(store_dir, layout::EVENTS, failpoints)?;
    let (dst_fd, dst_dir) = open_or_create_private_subdir_nofollow(
        &events_path,
        manifest.old_replica.as_str(),
        failpoints,
    )?;
    let src_opt = open_existing_subdir_at(stage_fd, stage_dir, REKEY_OLD_SEGMENTS_DIR)?;

    for item in &manifest.install_old {
        let dst_path = dst_dir.join(&item.file);
        let already_installed =
            inspect_install_old_destination(&dst_fd, &dst_dir, item, failpoints)?;

        let Some((src_fd, src_dir)) = src_opt.as_ref() else {
            if already_installed {
                continue;
            }
            return Err(Error::Config(format!(
                "committed rekey is missing staged old-replica segment {}",
                stage_dir
                    .join(REKEY_OLD_SEGMENTS_DIR)
                    .join(&item.file)
                    .display()
            )));
        };
        let src_path = src_dir.join(&item.file);
        match rustix::fs::statat(src_fd, &item.file, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::RegularFile => {
                if already_installed {
                    rustix::fs::unlinkat(src_fd, &item.file, AtFlags::empty())
                        .map_err(|err| IoError::at(&io::Error::from(err), &src_path))?;
                } else {
                    verify_file_matches_digest(
                        src_fd,
                        src_dir,
                        &item.file,
                        item.len,
                        &item.sha256,
                        "staged old-replica segment",
                    )?;
                    rustix::fs::renameat(src_fd, &item.file, &dst_fd, &item.file)
                        .map_err(|err| IoError::at(&io::Error::from(err), &dst_path))?;
                }
            }
            Ok(_) => {
                return Err(Error::io_message(format!(
                    "rekey staged old-replica entry is not a regular file: {}",
                    src_path.display()
                )));
            }
            Err(rustix::io::Errno::NOENT) => {
                if !already_installed {
                    return Err(Error::Config(format!(
                        "committed rekey lost staged old-replica segment {}",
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

fn inspect_install_old_destination(
    dst_fd: &OwnedFd,
    dst_dir: &Path,
    item: &InstallOldSpec,
    failpoints: &Failpoints,
) -> Result<bool, Error> {
    let dst_path = dst_dir.join(&item.file);
    match rustix::fs::statat(dst_fd, &item.file, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::RegularFile => {
            if let Some(Fired::Errno(errno)) = failpoints.hit("rekey.read-old-destination") {
                return Err(IoError::at(&io::Error::from_raw_os_error(errno), &dst_path).into());
            }
            let mut file = open_pinned_regular_at(dst_fd, &item.file)
                .map_err(|err| IoError::at(&err, &dst_path))?;
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)
                .map_err(|err| IoError::at(&err, &dst_path))?;
            let len = bytes.len() as u64;
            let digest = sha256_hex(&bytes);
            if len == item.len && digest == item.sha256 {
                return Ok(true);
            }
            if item.prior_len == Some(len) && item.prior_sha256.as_deref() == Some(digest.as_str())
            {
                return Ok(false);
            }
            let prior_desc = match (item.prior_len, item.prior_sha256.as_deref()) {
                (Some(plen), Some(psha)) => format!("{plen} bytes, sha256 {psha}"),
                _ => "absent".to_owned(),
            };
            Err(Error::Config(format!(
                "existing old-replica segment {} ({len} bytes, sha256 {digest}) does not match manifest target ({} bytes, sha256 {}) or expected prior ({prior_desc}); refusing to overwrite",
                dst_path.display(),
                item.len,
                item.sha256
            )))
        }
        Ok(_) => Err(Error::io_message(format!(
            "rekey old-replica destination is not a regular file: {}",
            dst_path.display()
        ))),
        Err(rustix::io::Errno::NOENT) => {
            if item.prior_len.is_some() {
                return Err(Error::Config(format!(
                    "expected prior old-replica segment {} is missing before promotion; refusing to overwrite",
                    dst_path.display()
                )));
            }
            Ok(false)
        }
        Err(err) => Err(IoError::at(&io::Error::from(err), &dst_path).into()),
    }
}

fn apply_truncate_old_entry(
    old_fd: &OwnedFd,
    old_dir: &Path,
    trunc: &TruncateOldSpec,
    installed: Option<&InstallOldSpec>,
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
    if let Some(inst) = installed
        && bytes.len() as u64 == inst.len
        && sha256_hex(&bytes) == inst.sha256
    {
        return verify_file_matches_digest(
            old_fd,
            old_dir,
            &trunc.archive_name,
            expected_archived_len,
            &trunc.archive_sha256,
            "rekey archive",
        );
    }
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
            )?;
            // Re-establish archive directory durability on retry before unlinking or overwriting
            // the original segment in case a prior run crashed after rename and before dir fsync.
            flush_dir(dir, Some(dir_fd), &archive_path, failpoints)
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

pub(super) fn remove_stage_dir_nofollow(
    parent_fd: &OwnedFd,
    parent: &Path,
    name: &str,
    failpoints: &Failpoints,
) -> Result<(), Error> {
    let stage_path = parent.join(name);
    let Some((stage_fd, _)) = open_existing_subdir_at(parent_fd, parent, name)? else {
        return Ok(());
    };
    remove_dir_contents_nofollow(&stage_fd, &stage_path, 0)?;
    drop(stage_fd);
    if let Some(Fired::Error(_)) = failpoints.hit("rekey.mid-cleanup") {
        return Err(Error::io_message(
            "injected failure at failpoint rekey.mid-cleanup".to_owned(),
        ));
    }
    rustix::fs::unlinkat(parent_fd, name, AtFlags::REMOVEDIR)
        .map_err(|err| IoError::at(&io::Error::from(err), &stage_path).into())
}

fn remove_dir_contents_nofollow(dir_fd: &OwnedFd, dir_path: &Path, depth: u8) -> Result<(), Error> {
    if depth > 4 {
        return Err(Error::io_message(format!(
            "rekey staging directory nested too deeply: {}",
            dir_path.display()
        )));
    }
    for entry in dir_entry_names_at(dir_fd, dir_path)? {
        let entry_path = dir_path.join(&entry);
        let stat = rustix::fs::statat(dir_fd, &entry, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|err| IoError::at(&io::Error::from(err), &entry_path))?;
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory => {
                if let Some((sub_fd, sub_path)) = open_existing_subdir_at(dir_fd, dir_path, &entry)?
                {
                    remove_dir_contents_nofollow(&sub_fd, &sub_path, depth + 1)?;
                    drop(sub_fd);
                    rustix::fs::unlinkat(dir_fd, &entry, AtFlags::REMOVEDIR)
                        .map_err(|err| IoError::at(&io::Error::from(err), &entry_path))?;
                }
            }
            FileType::RegularFile => {
                rustix::fs::unlinkat(dir_fd, &entry, AtFlags::empty())
                    .map_err(|err| IoError::at(&io::Error::from(err), &entry_path))?;
            }
            _ => {
                return Err(Error::io_message(format!(
                    "refusing to remove non-regular entry in rekey staging directory: {}",
                    entry_path.display()
                )));
            }
        }
    }
    Ok(())
}

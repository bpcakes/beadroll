use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read as _};
use std::os::fd::OwnedFd;
use std::path::Path;

use beadroll_core::board::SegmentData;
use beadroll_core::published::is_segment_file;
use beadroll_git::IoError;

use super::super::BoardWsLock;
use super::super::io::{
    open_existing_dir_if_present, open_existing_dir_nofollow, open_pinned_regular_at,
};
use super::manifest::{
    InstallOldSpec, MAX_ARCHIVE_NAME_BYTES, REKEY_OLD_SEGMENTS_DIR, RemoveOldSpec, TruncateOldSpec,
    sha256_hex,
};
use super::{
    RekeyStageSpec, allocate_unique_name, bounded_board_archive_base, create_private_dir_excl,
    write_private_file_at,
};
use crate::error::Error;
use crate::failpoint::Failpoints;
use crate::fs::flush_dir;

pub(super) fn build_old_cleanup_specs(
    ws_lock: &BoardWsLock<'_>,
    spec: &RekeyStageSpec<'_>,
    stamp_text: &str,
    used_old_names: &mut BTreeSet<String>,
) -> Result<(Vec<TruncateOldSpec>, Vec<RemoveOldSpec>), Error> {
    if spec.truncate_old.is_empty() && spec.remove_old.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let old_dir = ws_lock
        .workspace()
        .events_dir
        .join(ws_lock.binding().replica.as_str());
    let old_fd = open_existing_dir_nofollow(&old_dir)?;

    let mut seen_cleanup: BTreeSet<&str> = BTreeSet::new();
    let mut remove_specs = Vec::with_capacity(spec.remove_old.len());
    for file_name in spec.remove_old {
        if !is_segment_file(file_name) || file_name.len() > MAX_ARCHIVE_NAME_BYTES {
            return Err(Error::Config(format!(
                "invalid rekey remove_old segment filename {file_name:?}"
            )));
        }
        if !seen_cleanup.insert(file_name.as_str()) {
            return Err(Error::Config(format!(
                "duplicate rekey cleanup filename {file_name:?}"
            )));
        }
        let path = old_dir.join(file_name);
        let mut file =
            open_pinned_regular_at(&old_fd, file_name).map_err(|err| IoError::at(&err, &path))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|err| IoError::at(&err, &path))?;
        let base = bounded_board_archive_base(file_name, stamp_text, "");
        let archive_name = allocate_unique_name(used_old_names, &base)?;
        remove_specs.push(RemoveOldSpec {
            file: file_name.clone(),
            archive_name,
            orig_len: bytes.len() as u64,
            archive_sha256: sha256_hex(&bytes),
        });
    }

    let mut trunc_specs = Vec::with_capacity(spec.truncate_old.len());
    for trunc in spec.truncate_old {
        if !is_segment_file(&trunc.file) || trunc.file.len() > MAX_ARCHIVE_NAME_BYTES {
            return Err(Error::Config(format!(
                "invalid rekey truncate_old segment filename {:?}",
                trunc.file
            )));
        }
        if !seen_cleanup.insert(trunc.file.as_str()) {
            return Err(Error::Config(format!(
                "duplicate or overlapping rekey cleanup filename {:?}",
                trunc.file
            )));
        }
        let path = old_dir.join(&trunc.file);
        let mut file =
            open_pinned_regular_at(&old_fd, &trunc.file).map_err(|err| IoError::at(&err, &path))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|err| IoError::at(&err, &path))?;
        let keep = usize::try_from(trunc.keep_len).map_err(|_| {
            Error::Config(format!(
                "rekey keep_len exceeds addressable size for {}",
                path.display()
            ))
        })?;
        let Some((kept, archived)) = bytes.split_at_checked(keep) else {
            return Err(Error::Config(format!(
                "rekey segment {} is shorter ({}) than keep_len ({})",
                path.display(),
                bytes.len(),
                trunc.keep_len
            )));
        };
        if bytes.len() as u64 != trunc.orig_len {
            return Err(Error::Config(format!(
                "rekey segment {} changed size from {} to {} during staging",
                path.display(),
                trunc.orig_len,
                bytes.len()
            )));
        }
        let base = bounded_board_archive_base(&trunc.file, stamp_text, "-suffix");
        let archive_name = allocate_unique_name(used_old_names, &base)?;
        trunc_specs.push(TruncateOldSpec {
            file: trunc.file.clone(),
            archive_name,
            keep_len: trunc.keep_len,
            orig_len: trunc.orig_len,
            keep_sha256: sha256_hex(kept),
            archive_sha256: sha256_hex(archived),
        });
    }

    Ok((trunc_specs, remove_specs))
}

pub(super) fn stage_install_old_segments(
    old_dir: &Path,
    stage_fd: &OwnedFd,
    stage_dir: &Path,
    install_old: &[SegmentData],
    truncate_old: &[TruncateOldSpec],
    remove_old: &[RemoveOldSpec],
    failpoints: &Failpoints,
) -> Result<Vec<InstallOldSpec>, Error> {
    if install_old.is_empty() {
        return Ok(Vec::new());
    }
    let removed: BTreeMap<&str, &RemoveOldSpec> =
        remove_old.iter().map(|r| (r.file.as_str(), r)).collect();
    let truncated: BTreeMap<&str, &TruncateOldSpec> =
        truncate_old.iter().map(|t| (t.file.as_str(), t)).collect();
    let old_dir_fd = open_existing_dir_if_present(old_dir)?;
    let old_segs_dir = stage_dir.join(REKEY_OLD_SEGMENTS_DIR);
    let old_segs_fd = create_private_dir_excl(stage_fd, stage_dir, REKEY_OLD_SEGMENTS_DIR)?;
    let mut seen_install: BTreeSet<&str> = BTreeSet::new();
    let mut specs = Vec::with_capacity(install_old.len());
    for seg in install_old {
        if !is_segment_file(&seg.file) || seg.file.len() > MAX_ARCHIVE_NAME_BYTES {
            return Err(Error::Config(format!(
                "invalid rekey old-replica segment filename {:?}",
                seg.file
            )));
        }
        if !seen_install.insert(seg.file.as_str()) {
            return Err(Error::Config(format!(
                "duplicate rekey install_old segment filename {:?}",
                seg.file
            )));
        }
        let seg_len = seg.bytes.len() as u64;
        let seg_sha = sha256_hex(&seg.bytes);
        let (prior_len, prior_sha256) = if let Some(rem) = removed.get(seg.file.as_str()) {
            if rem.orig_len == seg_len && rem.archive_sha256 == seg_sha {
                return Err(Error::Config(format!(
                    "rekey old-replica segment {} already matches staged remote segment without archival; refusing to stage",
                    old_dir.join(&seg.file).display()
                )));
            }
            (None, None)
        } else if let Some(trunc) = truncated.get(seg.file.as_str()) {
            let keep = usize::try_from(trunc.keep_len).ok();
            let prefix_matches = keep
                .and_then(|k| seg.bytes.get(..k))
                .is_some_and(|prefix| sha256_hex(prefix) == trunc.keep_sha256);
            if !prefix_matches {
                return Err(Error::Config(format!(
                    "rekey old-replica segment {} retained prefix does not match staged remote segment; refusing to stage overwrite",
                    old_dir.join(&seg.file).display()
                )));
            }
            let already_equals_target = trunc.orig_len == seg_len
                && keep
                    .and_then(|k| seg.bytes.get(k..))
                    .is_some_and(|tail| sha256_hex(tail) == trunc.archive_sha256);
            if already_equals_target {
                return Err(Error::Config(format!(
                    "rekey old-replica segment {} already matches staged remote segment without archival; refusing to stage",
                    old_dir.join(&seg.file).display()
                )));
            }
            (Some(trunc.keep_len), Some(trunc.keep_sha256.clone()))
        } else if let Some(old_fd) = old_dir_fd.as_ref() {
            let local_path = old_dir.join(&seg.file);
            match open_pinned_regular_at(old_fd, &seg.file) {
                Ok(mut file) => {
                    let mut local_bytes = Vec::new();
                    file.read_to_end(&mut local_bytes)
                        .map_err(|err| IoError::at(&err, &local_path))?;
                    if !seg.bytes.starts_with(&local_bytes) {
                        return Err(Error::Config(format!(
                            "rekey old-replica segment {} is not a prefix of staged remote segment; refusing to stage overwrite",
                            local_path.display()
                        )));
                    }
                    (
                        Some(local_bytes.len() as u64),
                        Some(sha256_hex(&local_bytes)),
                    )
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => (None, None),
                Err(err) => return Err(IoError::at(&err, &local_path).into()),
            }
        } else {
            (None, None)
        };
        write_private_file_at(
            &old_segs_fd,
            &old_segs_dir,
            &seg.file,
            &seg.bytes,
            failpoints,
        )?;
        specs.push(InstallOldSpec {
            file: seg.file.clone(),
            len: seg_len,
            sha256: seg_sha,
            prior_len,
            prior_sha256,
        });
    }
    flush_dir(&old_segs_dir, Some(&old_segs_fd), &old_segs_dir, failpoints)?;
    Ok(specs)
}

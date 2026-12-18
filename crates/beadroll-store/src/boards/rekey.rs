mod history;
mod manifest;
mod old_cleanup;
mod recover;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use beadroll_core::board::{OldSegmentTruncate, SegmentData};
use beadroll_core::id::ReplicaId;
use beadroll_core::published::is_segment_file;
use beadroll_git::IoError;
use rustix::fs::{Mode, OFlags};

pub use history::{BoardForkHistoryScan, stream_board_fork_history};
pub use manifest::RekeyClearUncertain;
pub use recover::recover_rekey_locked;

use super::BoardWsLock;
use super::io::{
    PreparedBoardFile, dir_entry_names_at, open_existing_dir_if_present,
    open_existing_dir_nofollow, open_pinned_regular_at,
};
use crate::error::Error;
use crate::failpoint::Failpoints;
use crate::fs::flush_dir;
use crate::layout;
use manifest::{
    InstallOldSpec, MAX_ARCHIVE_NAME_BYTES, MAX_REKEY_MANIFEST_BYTES, REKEY_MANIFEST_FILE,
    REKEY_OLD_SEGMENTS_DIR, REKEY_QUARANTINE_DIR, REKEY_SEGMENTS_DIR, RekeyManifest, RemoveOldSpec,
    StagedFileDigest, TruncateOldSpec, sha256_hex,
};
use old_cleanup::remove_stage_dir_nofollow;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedQuarantineFile {
    pub source_segment: String,
    pub bytes: Vec<u8>,
}

#[derive(Debug)]
pub struct RekeyStageSpec<'a> {
    pub new_replica: ReplicaId,
    pub next_binding_epoch: u64,
    pub archive_stamp: i128,
    pub clear_uncertain_push: RekeyClearUncertain,
    pub reemitted_lines: &'a [Vec<u8>],
    pub install_old: &'a [SegmentData],
    pub quarantine: &'a [StagedQuarantineFile],
    pub truncate_old: &'a [OldSegmentTruncate],
    pub remove_old: &'a [String],
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RekeyRecoveryReport {
    pub promoted: usize,
    pub cleaned_uncommitted: usize,
    pub swept_retired: usize,
}

pub fn rekey_stage_dir_name(replica: ReplicaId) -> String {
    format!("{}{replica}", layout::BOARD_REKEY_PREFIX)
}

pub fn rekey_cleanup_dir_name(replica: ReplicaId) -> String {
    format!("{}{replica}", layout::BOARD_REKEY_CLEANUP_PREFIX)
}

pub fn has_pending_rekey_in_dir(store_dir: &Path) -> Result<bool, Error> {
    let store_fd = open_existing_dir_nofollow(store_dir)?;
    let entries = dir_entry_names_at(&store_fd, store_dir)?;
    Ok(entries.iter().any(|name| {
        if let Some(suffix) = name.strip_prefix(layout::BOARD_REKEY_CLEANUP_PREFIX) {
            ReplicaId::parse(suffix).is_some()
        } else {
            name.starts_with(layout::BOARD_REKEY_PREFIX)
        }
    }))
}

fn create_private_dir_excl(
    parent_fd: &OwnedFd,
    parent: &Path,
    name: &str,
) -> Result<OwnedFd, Error> {
    let path = parent.join(name);
    rustix::fs::mkdirat(parent_fd, name, Mode::RWXU)
        .map_err(|err| IoError::at(&io::Error::from(err), &path))?;
    let fd = rustix::fs::openat(
        parent_fd,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|err| IoError::at(&io::Error::from(err), &path))?;
    let stat = rustix::fs::fstat(&fd).map_err(|err| IoError::at(&io::Error::from(err), &path))?;
    if (stat.st_mode & 0o777) != 0o700 {
        rustix::fs::fchmod(&fd, Mode::RWXU)
            .map_err(|err| IoError::at(&io::Error::from(err), &path))?;
    }
    Ok(fd)
}

fn write_private_file_at(
    dir_fd: &OwnedFd,
    dir_path: &Path,
    name: &str,
    bytes: &[u8],
    failpoints: &Failpoints,
) -> Result<(), Error> {
    let path = dir_path.join(name);
    let fd = rustix::fs::openat(
        dir_fd,
        name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(|err| IoError::at(&io::Error::from(err), &path))?;
    let mut file = File::from(fd);
    let meta = file.metadata().map_err(|err| IoError::at(&err, &path))?;
    if (meta.mode() & 0o777) != 0o600 {
        rustix::fs::fchmod(&file, Mode::RUSR | Mode::WUSR)
            .map_err(|err| IoError::at(&io::Error::from(err), &path))?;
    }
    file.write_all(bytes)
        .map_err(|err| IoError::at(&err, &path))?;
    crate::fs::flush_atomic(&file, &path, failpoints)?;
    Ok(())
}

fn chunk_lines_for_segments(lines: &[Vec<u8>], rotate_bytes: i128) -> Vec<(String, Vec<u8>)> {
    if lines.is_empty() {
        return Vec::new();
    }
    let mut chunks: Vec<(String, Vec<u8>)> = Vec::new();
    let mut seg_num = 1u64;
    let mut current = Vec::new();
    for line in lines {
        if !current.is_empty() && i128::from(current.len() as u64) >= rotate_bytes {
            chunks.push((format!("{seg_num:06}.jsonl"), std::mem::take(&mut current)));
            seg_num += 1;
        }
        current.extend_from_slice(line);
    }
    if !current.is_empty() {
        chunks.push((format!("{seg_num:06}.jsonl"), current));
    }
    chunks
}

pub fn bounded_board_archive_base(source_file: &str, stamp_text: &str, suffix: &str) -> String {
    // Leave 21 bytes headroom for `-<u64>` disambiguation within POSIX NAME_MAX (255).
    const MAX_BASE_BYTES: usize = MAX_ARCHIVE_NAME_BYTES - 21;
    let preferred = format!("{source_file}.fork-{stamp_text}{suffix}");
    if preferred.len() <= MAX_BASE_BYTES {
        return preferred;
    }
    let digest = sha256_hex(source_file.as_bytes());
    format!("seg-{}.fork-{stamp_text}{suffix}", &digest[..16])
}

fn allocate_unique_name(used: &mut BTreeSet<String>, base: &str) -> Result<String, Error> {
    if base.len() <= MAX_ARCHIVE_NAME_BYTES && used.insert(base.to_owned()) {
        return Ok(base.to_owned());
    }
    for seq in 1u64..=u64::MAX {
        let candidate = format!("{base}-{seq}");
        if candidate.len() > MAX_ARCHIVE_NAME_BYTES {
            break;
        }
        if used.insert(candidate.clone()) {
            return Ok(candidate);
        }
    }
    Err(Error::Config(format!(
        "exhausted unique archive names within {MAX_ARCHIVE_NAME_BYTES} bytes for {base:?}"
    )))
}

pub fn stage_rekey_locked(
    ws_lock: &BoardWsLock<'_>,
    spec: &RekeyStageSpec<'_>,
) -> Result<Option<PathBuf>, Error> {
    let binding = ws_lock.binding();
    if spec.new_replica == binding.replica {
        return Err(Error::Config(
            "rekey new_replica must differ from current replica".to_owned(),
        ));
    }
    if spec.next_binding_epoch <= binding.binding_epoch {
        return Err(Error::Config(
            "rekey next_binding_epoch must strictly increase".to_owned(),
        ));
    }
    let needs_stage = !spec.reemitted_lines.is_empty()
        || !spec.install_old.is_empty()
        || !spec.quarantine.is_empty()
        || !spec.truncate_old.is_empty()
        || !spec.remove_old.is_empty()
        || spec.clear_uncertain_push == RekeyClearUncertain::Clear;
    if !needs_stage {
        return Ok(None);
    }

    let store_dir = ws_lock.store().dir();
    let new_events_dir = ws_lock
        .workspace()
        .events_dir
        .join(spec.new_replica.as_str());
    match std::fs::symlink_metadata(&new_events_dir) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Ok(_) => {
            return Err(Error::Config(format!(
                "rekey target replica directory already exists: {}",
                new_events_dir.display()
            )));
        }
        Err(err) => return Err(IoError::at(&err, &new_events_dir).into()),
    }

    let failpoints = &ws_lock.workspace().settings.failpoints;
    let stage_name = rekey_stage_dir_name(spec.new_replica);
    let stage_dir = store_dir.join(&stage_name);
    let store_fd = open_existing_dir_nofollow(store_dir)?;
    let stage_fd = create_private_dir_excl(&store_fd, store_dir, &stage_name)?;

    let staged = populate_stage_dir(ws_lock, &stage_fd, &stage_dir, spec, failpoints);
    if let Err(err) = staged {
        drop(stage_fd);
        let _ = remove_stage_dir_nofollow(&store_fd, store_dir, &stage_name, failpoints);
        return Err(err);
    }
    drop(stage_fd);
    flush_dir(store_dir, Some(&store_fd), &stage_dir, failpoints)?;
    Ok(Some(stage_dir))
}

fn build_old_cleanup_specs(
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

    let mut remove_specs = Vec::with_capacity(spec.remove_old.len());
    for file_name in spec.remove_old {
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
        let base = bounded_board_archive_base(&trunc.file, stamp_text, "");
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

fn stage_install_old_segments(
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
    let removed: BTreeSet<&str> = remove_old.iter().map(|r| r.file.as_str()).collect();
    let truncated: BTreeMap<&str, &TruncateOldSpec> =
        truncate_old.iter().map(|t| (t.file.as_str(), t)).collect();
    let old_dir_fd = open_existing_dir_if_present(old_dir)?;
    let old_segs_dir = stage_dir.join(REKEY_OLD_SEGMENTS_DIR);
    let old_segs_fd = create_private_dir_excl(stage_fd, stage_dir, REKEY_OLD_SEGMENTS_DIR)?;
    let mut specs = Vec::with_capacity(install_old.len());
    for seg in install_old {
        if !is_segment_file(&seg.file) || seg.file.len() > MAX_ARCHIVE_NAME_BYTES {
            return Err(Error::Config(format!(
                "invalid rekey old-replica segment filename {:?}",
                seg.file
            )));
        }
        let (prior_len, prior_sha256) = if removed.contains(seg.file.as_str()) {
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
            len: seg.bytes.len() as u64,
            sha256: sha256_hex(&seg.bytes),
            prior_len,
            prior_sha256,
        });
    }
    flush_dir(&old_segs_dir, Some(&old_segs_fd), &old_segs_dir, failpoints)?;
    Ok(specs)
}

fn populate_stage_dir(
    ws_lock: &BoardWsLock<'_>,
    stage_fd: &OwnedFd,
    stage_dir: &Path,
    spec: &RekeyStageSpec<'_>,
    failpoints: &Failpoints,
) -> Result<(), Error> {
    let old_dir = ws_lock
        .workspace()
        .events_dir
        .join(ws_lock.binding().replica.as_str());
    let mut used_old_names: BTreeSet<String> = match open_existing_dir_if_present(&old_dir)? {
        Some(old_fd) => dir_entry_names_at(&old_fd, &old_dir)?.into_iter().collect(),
        None => BTreeSet::new(),
    };

    let seg_chunks = chunk_lines_for_segments(
        spec.reemitted_lines,
        ws_lock.workspace().settings.rotate_bytes,
    );
    let mut segment_digests = Vec::with_capacity(seg_chunks.len());
    if !seg_chunks.is_empty() {
        let segs_dir = stage_dir.join(REKEY_SEGMENTS_DIR);
        let segs_fd = create_private_dir_excl(stage_fd, stage_dir, REKEY_SEGMENTS_DIR)?;
        for (name, bytes) in &seg_chunks {
            write_private_file_at(&segs_fd, &segs_dir, name, bytes, failpoints)?;
            segment_digests.push(StagedFileDigest {
                file: name.clone(),
                len: bytes.len() as u64,
                sha256: sha256_hex(bytes),
            });
        }
        flush_dir(&segs_dir, Some(&segs_fd), &segs_dir, failpoints)?;
    }

    let stamp_text = spec.archive_stamp.to_string();
    let (truncate_old, remove_old) =
        build_old_cleanup_specs(ws_lock, spec, &stamp_text, &mut used_old_names)?;

    let install_old_digests = stage_install_old_segments(
        &old_dir,
        stage_fd,
        stage_dir,
        spec.install_old,
        &truncate_old,
        &remove_old,
        failpoints,
    )?;

    let mut quarantine_digests = Vec::with_capacity(spec.quarantine.len());
    if !spec.quarantine.is_empty() {
        let q_dir = stage_dir.join(REKEY_QUARANTINE_DIR);
        let q_fd = create_private_dir_excl(stage_fd, stage_dir, REKEY_QUARANTINE_DIR)?;
        for item in spec.quarantine {
            if !is_segment_file(&item.source_segment) {
                return Err(Error::Config(format!(
                    "invalid rekey quarantine source segment {:?}",
                    item.source_segment
                )));
            }
            let base =
                bounded_board_archive_base(&item.source_segment, &stamp_text, "-quarantined");
            let file_name = allocate_unique_name(&mut used_old_names, &base)?;
            write_private_file_at(&q_fd, &q_dir, &file_name, &item.bytes, failpoints)?;
            quarantine_digests.push(StagedFileDigest {
                file: file_name,
                len: item.bytes.len() as u64,
                sha256: sha256_hex(&item.bytes),
            });
        }
        flush_dir(&q_dir, Some(&q_fd), &q_dir, failpoints)?;
    }

    let manifest = RekeyManifest {
        old_replica: ws_lock.binding().replica,
        new_replica: spec.new_replica,
        binding_epoch: spec.next_binding_epoch,
        clear_uncertain_push: spec.clear_uncertain_push,
        segments: segment_digests,
        install_old: install_old_digests,
        quarantine: quarantine_digests,
        truncate_old,
        remove_old,
    };
    let manifest_path = stage_dir.join(REKEY_MANIFEST_FILE);
    let manifest_text = manifest.serialize(&manifest_path)?;
    let prepared = PreparedBoardFile::prepare(
        stage_dir,
        REKEY_MANIFEST_FILE,
        manifest_text.as_bytes(),
        MAX_REKEY_MANIFEST_BYTES,
        failpoints,
    )?;
    let committed = prepared.commit_rename(failpoints)?;
    committed.flush(failpoints)?;
    flush_dir(stage_dir, Some(stage_fd), &manifest_path, failpoints)
}

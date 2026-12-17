mod history;
mod manifest;
mod recover;

use std::fs::File;
use std::io::{self, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use beadroll_core::board::OldSegmentTruncate;
use beadroll_core::id::ReplicaId;
use beadroll_git::IoError;
use rustix::fs::{AtFlags, FileType, Mode, OFlags};

pub use history::read_board_fork_history_files;
pub use manifest::RekeyClearUncertain;
pub use recover::recover_rekey_locked;

use super::BoardWsLock;
use super::io::{
    PreparedBoardFile, dir_entry_names_at, open_existing_dir_nofollow, open_existing_subdir_at,
};
use crate::error::Error;
use crate::failpoint::Failpoints;
use crate::fs::flush_dir;
use crate::layout;
use manifest::{
    MAX_REKEY_MANIFEST_BYTES, REKEY_MANIFEST_FILE, REKEY_QUARANTINE_DIR, REKEY_SEGMENTS_DIR,
    RekeyManifest, is_valid_quarantine_name,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedQuarantineFile {
    pub file_name: String,
    pub bytes: Vec<u8>,
}

#[derive(Debug)]
pub struct RekeyStageSpec<'a> {
    pub new_replica: ReplicaId,
    pub next_binding_epoch: u64,
    pub archive_stamp: i128,
    pub clear_uncertain_push: RekeyClearUncertain,
    pub reemitted_lines: &'a [Vec<u8>],
    pub quarantine: &'a [StagedQuarantineFile],
    pub truncate_old: &'a [OldSegmentTruncate],
    pub remove_old: &'a [String],
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RekeyRecoveryReport {
    pub promoted: usize,
    pub cleaned_uncommitted: usize,
}

pub fn rekey_stage_dir_name(replica: ReplicaId) -> String {
    format!("{}{replica}", layout::BOARD_REKEY_PREFIX)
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
        let _ = remove_stage_dir_nofollow(&store_fd, store_dir, &stage_name);
        return Err(err);
    }
    drop(stage_fd);
    flush_dir(store_dir, Some(&store_fd), &stage_dir, failpoints)?;
    Ok(Some(stage_dir))
}

fn populate_stage_dir(
    ws_lock: &BoardWsLock<'_>,
    stage_fd: &OwnedFd,
    stage_dir: &Path,
    spec: &RekeyStageSpec<'_>,
    failpoints: &Failpoints,
) -> Result<(), Error> {
    let seg_chunks = chunk_lines_for_segments(
        spec.reemitted_lines,
        ws_lock.workspace().settings.rotate_bytes,
    );
    let mut segment_names = Vec::with_capacity(seg_chunks.len());
    if !seg_chunks.is_empty() {
        let segs_dir = stage_dir.join(REKEY_SEGMENTS_DIR);
        let segs_fd = create_private_dir_excl(stage_fd, stage_dir, REKEY_SEGMENTS_DIR)?;
        for (name, bytes) in &seg_chunks {
            write_private_file_at(&segs_fd, &segs_dir, name, bytes, failpoints)?;
            segment_names.push(name.clone());
        }
        flush_dir(&segs_dir, Some(&segs_fd), &segs_dir, failpoints)?;
    }

    let stamp_text = spec.archive_stamp.to_string();
    let mut quarantine_names = Vec::with_capacity(spec.quarantine.len());
    if !spec.quarantine.is_empty() {
        let q_dir = stage_dir.join(REKEY_QUARANTINE_DIR);
        let q_fd = create_private_dir_excl(stage_fd, stage_dir, REKEY_QUARANTINE_DIR)?;
        for item in spec.quarantine {
            if !is_valid_quarantine_name(&item.file_name) {
                return Err(Error::Config(format!(
                    "invalid rekey quarantine filename {:?}",
                    item.file_name
                )));
            }
            let collides_archive = spec
                .truncate_old
                .iter()
                .map(|entry| entry.file.as_str())
                .chain(spec.remove_old.iter().map(String::as_str))
                .any(|file| item.file_name == format!("{file}.fork-{stamp_text}"));
            if collides_archive {
                return Err(Error::Config(format!(
                    "rekey quarantine filename {:?} collides with segment archive name",
                    item.file_name
                )));
            }
            write_private_file_at(&q_fd, &q_dir, &item.file_name, &item.bytes, failpoints)?;
            quarantine_names.push(item.file_name.clone());
        }
        flush_dir(&q_dir, Some(&q_fd), &q_dir, failpoints)?;
    }

    let manifest = RekeyManifest {
        old_replica: ws_lock.binding().replica,
        new_replica: spec.new_replica,
        binding_epoch: spec.next_binding_epoch,
        archive_stamp: stamp_text,
        clear_uncertain_push: spec.clear_uncertain_push,
        segments: segment_names,
        quarantine: quarantine_names,
        truncate_old: spec.truncate_old.to_vec(),
        remove_old: spec.remove_old.to_vec(),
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

pub(super) fn remove_stage_dir_nofollow(
    parent_fd: &OwnedFd,
    parent: &Path,
    name: &str,
) -> Result<(), Error> {
    let stage_path = parent.join(name);
    let Some((stage_fd, _)) = open_existing_subdir_at(parent_fd, parent, name)? else {
        return Ok(());
    };
    remove_dir_contents_nofollow(&stage_fd, &stage_path, 0)?;
    drop(stage_fd);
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

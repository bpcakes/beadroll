mod codec;
mod foreign;
mod readonly;

pub use readonly::{
    BoardLockStatus, BoardReadSnapshot, ColdReplayPolicy, board_lock_status,
    is_board_last_sync_fresh, is_board_pull_fresh, load_board_projection_readonly,
    load_board_snapshot_readonly, load_board_snapshot_readonly_reusing,
    load_board_snapshot_readonly_with_policy, load_board_snapshot_with_anchor_readonly,
    record_hook_pull_attempt,
};

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read as _};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use beadroll_core::board::{BoardJournal, BoardProjection, SegmentData};
use beadroll_core::id::ReplicaId;
use beadroll_core::published::is_segment_file;
use beadroll_git::IoError;
use rustix::fs::{AtFlags, FileType};

#[cfg(test)]
pub(super) use codec::encode_forged_cache_for_test;

use super::io::{
    dir_entry_names_at, open_existing_dir_if_present, open_existing_subdir_at,
    open_pinned_regular_at, open_verified_subdir_at, write_existing_cache_parts,
};
use super::sweep::SegmentTemps;
use super::{BoardStore, BoardWsLock};
use crate::error::Error;
use crate::fs::content_sum;
use crate::journal::{complete_board_prefix, repair_board_tail};
use crate::layout;
use crate::memo::FileKey;
use crate::workspace::Workspace;
use codec::{BoardMade, HeldSegment, encode_header, encode_made, read_cache_file};

pub fn board_projection_path(store: &BoardStore) -> PathBuf {
    store.dir().join(layout::BOARD_PROJECTION)
}

struct ReplicaSegments {
    replica: ReplicaId,
    name: String,
    folder: PathBuf,
    dir_dev: u64,
    dir_ino: u64,
    files: Vec<String>,
}

pub struct PinnedBoardEvents {
    forks: Vec<(ReplicaId, String)>,
    events_fd: Option<OwnedFd>,
    replicas: Vec<ReplicaSegments>,
    segment_count: usize,
}

/// Enumerate canonical `events/<replica>/NNNNNN.jsonl` segments in ascending replica and segment
/// order, rejecting symlink directories and non-regular segment files.
pub fn board_segment_files(ws: &Workspace) -> Result<Vec<PathBuf>, Error> {
    let pinned = pin_board_events(ws)?;
    let mut paths = Vec::with_capacity(pinned.segment_count);
    paths.extend(pinned.paths());
    Ok(paths)
}

/// Enumerate board segments holding strictly O(1) open FDs (one pinned `events/` fd plus at most
/// one replica fd at a time), recording each replica's `(dev, ino)` so reads detect replacement.
pub fn pin_board_events(ws: &Workspace) -> Result<PinnedBoardEvents, Error> {
    pin_events(ws, SegmentTemps::Keep)
}

fn pin_events(ws: &Workspace, temps: SegmentTemps) -> Result<PinnedBoardEvents, Error> {
    let Some(events_fd) = open_existing_dir_if_present(&ws.events_dir)? else {
        return Ok(PinnedBoardEvents {
            events_fd: None,
            replicas: Vec::new(),
            segment_count: 0,
            forks: Vec::new(),
        });
    };
    let mut replicas = Vec::new();
    let mut segment_count = 0usize;
    let mut forks = Vec::new();
    for replica_name in dir_entry_names_at(&events_fd, &ws.events_dir)? {
        let Some(replica) = ReplicaId::parse(&replica_name) else {
            continue;
        };
        let Some((replica_fd, folder)) =
            open_existing_subdir_at(&events_fd, &ws.events_dir, &replica_name)?
        else {
            continue;
        };
        let dir_stat = rustix::fs::fstat(&replica_fd)
            .map_err(|err| IoError::at(&io::Error::from(err), &folder))?;
        let files = segment_names_at(&replica_fd, &folder, temps, |name| {
            forks.push((replica, name))
        })?;
        if !files.is_empty() {
            segment_count += files.len();
            replicas.push(ReplicaSegments {
                replica,
                name: replica_name,
                folder,
                dir_dev: dir_stat.st_dev as u64,
                dir_ino: dir_stat.st_ino as u64,
                files,
            });
        }
    }
    Ok(PinnedBoardEvents {
        events_fd: Some(events_fd),
        replicas,
        segment_count,
        forks,
    })
}

fn segment_names_at(
    replica_fd: &OwnedFd,
    folder: &Path,
    temps: SegmentTemps,
    mut archive: impl FnMut(String),
) -> Result<Vec<String>, Error> {
    let mut files = Vec::new();
    for file_name in dir_entry_names_at(replica_fd, folder)? {
        if !is_segment_file(&file_name) {
            if file_name.contains(".fork-") && super::sweep::is_segment_archive(&file_name) {
                archive(file_name);
            } else {
                temps.remove_at(replica_fd, &file_name);
            }
            continue;
        }
        let path = folder.join(&file_name);
        match rustix::fs::statat(replica_fd, &file_name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => match FileType::from_raw_mode(stat.st_mode) {
                FileType::RegularFile => files.push(file_name),
                FileType::Symlink => {
                    return Err(Error::io_message(format!(
                        "cannot use {}: board segment files must be regular files, not symbolic links",
                        path.display()
                    )));
                }
                _ => {
                    return Err(Error::io_message(format!(
                        "cannot use {}: board segment files must be regular files",
                        path.display()
                    )));
                }
            },
            Err(rustix::io::Errno::NOENT) => {}
            Err(err) => return Err(IoError::at(&io::Error::from(err), &path).into()),
        }
    }
    Ok(files)
}

/// Read and repair all canonical `events/<replica>/NNNNNN.jsonl` board segments into a
/// caller-owned map using pinned `NOFOLLOW | NONBLOCK` directory-relative opens, so callers can
/// defer dropping partially read segments outside `ws.lock` even on mid-read errors.
pub fn read_board_segments_with_repair_nofollow_into(
    ws: &Workspace,
    out: &mut BTreeMap<ReplicaId, Vec<SegmentData>>,
) -> Result<(), Error> {
    let events = pin_events(ws, SegmentTemps::Sweep)?;
    let Some(events_fd) = events.events_fd.as_ref() else {
        return Ok(());
    };
    for rep in events.replicas {
        let replica_fd = open_verified_subdir_at(
            events_fd,
            &ws.events_dir,
            &rep.name,
            rep.dir_dev,
            rep.dir_ino,
        )?;
        let segments = out.entry(rep.replica).or_default();
        append_repaired_segments(ws, &replica_fd, &rep.folder, rep.files, segments)?;
        segments.sort_unstable_by(|a, b| a.file.cmp(&b.file));
    }
    Ok(())
}

/// Read and repair all canonical `events/<replica>/NNNNNN.jsonl` board segments for a single
/// replica into a caller-owned buffer using pinned `NOFOLLOW | NONBLOCK` opens, rejecting symlinks
/// and non-regular files.
pub fn read_board_replica_segments_with_repair_nofollow_into(
    ws: &Workspace,
    replica: ReplicaId,
    segments: &mut Vec<SegmentData>,
) -> Result<(), Error> {
    let Some(events_fd) = open_existing_dir_if_present(&ws.events_dir)? else {
        return Ok(());
    };
    let name = replica.as_str();
    let Some((replica_fd, folder)) = open_existing_subdir_at(&events_fd, &ws.events_dir, name)?
    else {
        return Ok(());
    };
    let files = segment_names_at(&replica_fd, &folder, SegmentTemps::Sweep, |_| {})?;
    append_repaired_segments(ws, &replica_fd, &folder, files, segments)
}

fn append_repaired_segments(
    ws: &Workspace,
    replica_fd: &OwnedFd,
    folder: &Path,
    files: Vec<String>,
    segments: &mut Vec<SegmentData>,
) -> Result<(), Error> {
    segments.reserve(files.len());
    for file_name in files {
        ws.settings.git.check()?;
        let path = folder.join(&file_name);
        repair_board_tail(&path, &ws.settings.clock, &ws.settings.failpoints)?;
        let mut file = open_pinned_regular_at(replica_fd, &file_name)
            .map_err(|err| IoError::at(&err, &path))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|err| IoError::at(&err, &path))?;
        segments.push(SegmentData {
            file: file_name,
            bytes,
        });
    }
    Ok(())
}

/// Read and repair all canonical `events/<replica>/NNNNNN.jsonl` board segments for a single
/// replica using pinned `NOFOLLOW | NONBLOCK` opens, rejecting symlinks and non-regular files.
pub fn read_board_replica_segments_with_repair_nofollow(
    ws: &Workspace,
    replica: ReplicaId,
) -> Result<Vec<SegmentData>, Error> {
    let mut segments = Vec::new();
    read_board_replica_segments_with_repair_nofollow_into(ws, replica, &mut segments)?;
    Ok(segments)
}

/// Read and repair all canonical `events/<replica>/NNNNNN.jsonl` board segments using pinned
/// `NOFOLLOW | NONBLOCK` directory-relative opens, rejecting symlinks and non-regular files.
pub fn read_board_segments_with_repair_nofollow(
    ws: &Workspace,
) -> Result<BTreeMap<ReplicaId, Vec<SegmentData>>, Error> {
    let mut by_replica: BTreeMap<ReplicaId, Vec<SegmentData>> = BTreeMap::new();
    read_board_segments_with_repair_nofollow_into(ws, &mut by_replica)?;
    Ok(by_replica)
}

/// Load the current cached projection or replay into the caller's empty journal. Retain the
/// journal until after releasing `ws.lock`, including on a partial read. Cache write failures
/// are returned separately so callers can keep the replayed projection.
pub fn load_board_projection_locked_into(
    lock: &BoardWsLock<'_>,
    journal: &mut BoardJournal,
) -> Result<(BoardProjection, Option<Error>), Error> {
    if !journal.is_empty() {
        return Err(Error::Validation(
            "load_board_projection_locked_into requires an empty BoardJournal".to_owned(),
        ));
    }
    let store = lock.store();
    let ws = lock.workspace();
    let events = pin_events(ws, SegmentTemps::Sweep)?;
    let build = ws.settings.build.as_deref();
    if let Some(build) = build
        && let Some(hit) = try_read_cache(store, ws, &events, build)
    {
        return Ok((hit.projection, None));
    }
    let segments = read_segments_into(ws, &events, journal)?;
    let projection = journal.replay();
    let cache_error = if let Some(build) = build
        && segments.whole
        && !segments.files.is_empty()
        && ws.events_dir.is_dir()
    {
        let made = BoardMade {
            build: build.to_owned(),
            files: segments.files,
        };
        save_board_cache(lock, &made, &projection).err()
    } else {
        None
    };
    Ok((projection, cache_error))
}

struct ReadSegments {
    whole: bool,
    files: Vec<HeldSegment>,
}

fn read_segments_into(
    ws: &Workspace,
    events: &PinnedBoardEvents,
    journal: &mut BoardJournal,
) -> Result<ReadSegments, Error> {
    let mut whole = true;
    let mut files = Vec::with_capacity(events.segment_count);
    let Some(events_fd) = events.events_fd.as_ref() else {
        return Ok(ReadSegments { whole, files });
    };

    for rep in &events.replicas {
        let replica_fd = open_verified_subdir_at(
            events_fd,
            &ws.events_dir,
            &rep.name,
            rep.dir_dev,
            rep.dir_ino,
        )?;
        for file_name in &rep.files {
            ws.settings.git.check()?;
            ws.settings.failpoints.hit("journal.before-read");
            let path = rep.folder.join(file_name);
            let mut file = open_pinned_regular_at(&replica_fd, file_name)
                .map_err(|err| IoError::at(&err, &path))?;
            let before = file_key_of(&file);
            let mut data = Vec::new();
            file.read_to_end(&mut data)
                .map_err(|err| IoError::at(&err, &path))?;
            let key = before.filter(|b| Some(*b) == file_key_of(&file));
            let ended_with_lf = data.last().is_none_or(|&byte| byte == b'\n');
            whole &= ended_with_lf;

            let origin = path.display().to_string();
            if ended_with_lf {
                journal.add_segment(&data, rep.replica, &origin);
            } else {
                let trimmed = complete_board_prefix(&data);
                journal.add_segment(&trimmed, rep.replica, &origin);
            }

            if let Some(key) = key {
                files.push(HeldSegment {
                    rel_path: format!("{}/{file_name}", rep.name),
                    key,
                    sum: content_sum(&data),
                });
            } else {
                whole = false;
            }
        }
    }

    files.sort_unstable_by(|a, b| a.rel_path.cmp(&b.rel_path));
    ws.settings.git.check()?;
    Ok(ReadSegments { whole, files })
}

struct ProjectionRead {
    projection: BoardProjection,
    sources: ReadSegments,
    written: Option<i128>,
}

fn try_read_cache(
    store: &BoardStore,
    ws: &Workspace,
    events: &PinnedBoardEvents,
    build: &str,
) -> Option<ProjectionRead> {
    let mut stored = read_cache_file(&board_projection_path(store))?;
    if stored.made.build != build {
        return None;
    }
    let written = Some(stored.written);
    verify_sources(ws, events, &stored.made.files, written)?;
    Some(ProjectionRead {
        projection: stored.decode_payload()?,
        sources: ReadSegments {
            whole: true,
            files: stored.made.files,
        },
        written,
    })
}

fn verify_sources(
    ws: &Workspace,
    events: &PinnedBoardEvents,
    files: &[HeldSegment],
    written: Option<i128>,
) -> Option<()> {
    if files.len() != events.segment_count {
        return None;
    }
    let Some(events_fd) = events.events_fd.as_ref() else {
        return Some(());
    };

    let mut expected = files.iter();
    let mut data = Vec::new();
    for rep in &events.replicas {
        let replica_fd = open_verified_subdir_at(
            events_fd,
            &ws.events_dir,
            &rep.name,
            rep.dir_dev,
            rep.dir_ino,
        )
        .ok()?;
        for file_name in &rep.files {
            ws.settings.git.check().ok()?;
            let was = expected.next()?;
            if was.rel_path.split_once('/') != Some((rep.name.as_str(), file_name.as_str())) {
                return None;
            }
            let mut file = open_pinned_regular_at(&replica_fd, file_name).ok()?;
            let now_key = file_key_of(&file)?;
            if now_key != was.key {
                return None;
            }
            if written.is_none_or(|stamp| !was.key.settled_before(stamp)) {
                data.clear();
                let limit = now_key.len().checked_add(1)?;
                data.try_reserve_exact(usize::try_from(limit).ok()?).ok()?;
                file.by_ref().take(limit).read_to_end(&mut data).ok()?;
                if data.len() as u64 != now_key.len()
                    || file_key_of(&file) != Some(now_key)
                    || content_sum(&data) != was.sum
                {
                    return None;
                }
            }
        }
    }

    Some(())
}

fn file_key_of(file: &File) -> Option<FileKey> {
    file.metadata()
        .ok()
        .and_then(|meta| FileKey::of_meta(&meta))
}

fn save_board_cache(
    lock: &BoardWsLock<'_>,
    made: &BoardMade,
    projection: &BoardProjection,
) -> Result<(), Error> {
    lock.workspace()
        .settings
        .failpoints
        .hit("projection.before-save");
    let made_bytes = encode_made(made);
    let payload = projection.encode();
    let header = encode_header(&made_bytes, &payload);
    write_existing_cache_parts(
        lock.store().dir(),
        layout::BOARD_PROJECTION,
        &[&header, &made_bytes, &payload],
        &lock.workspace().settings.failpoints,
    )
}

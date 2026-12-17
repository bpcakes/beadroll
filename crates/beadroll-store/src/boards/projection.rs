use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read as _};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beadroll_core::board::{BOARD_PROJECTION_ENCODING, BoardJournal, BoardProjection};
use beadroll_core::id::ReplicaId;
use beadroll_core::projection::{ContentSum, sum};
use beadroll_core::published::is_segment_file;
use beadroll_git::IoError;
use rustix::fs::{AtFlags, FileType, Mode, OFlags};

use super::io::{
    dir_entry_names_at, open_existing_dir_if_present, open_existing_dir_nofollow,
    open_existing_subdir_at, write_existing_cache_parts,
};
use super::{BoardStore, BoardWsLock};
use crate::error::Error;
use crate::fs::content_sum;
use crate::journal::complete_board_prefix;
use crate::layout;
use crate::memo::FileKey;
use crate::workspace::Workspace;

const MAGIC: &[u8; 16] = b"bead board proj\n";
const LAYOUT: u32 = 1;
const HEADER_LEN: usize = 16 + 4 + 4 + 2 * 8 + 2 * 16;

#[derive(Clone, Debug, PartialEq, Eq)]
struct HeldSegment {
    rel_path: String,
    key: FileKey,
    sum: ContentSum,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct BoardMade {
    build: String,
    files: Vec<HeldSegment>,
}

struct StoredBoardCache {
    made: BoardMade,
    written: i128,
    file: File,
    payload_len: u64,
    payload_sum: ContentSum,
}

impl StoredBoardCache {
    fn decode_payload(mut self) -> Option<BoardProjection> {
        let payload = read_part(&mut self.file, self.payload_len, self.payload_sum)?;
        BoardProjection::decode(&payload).ok()
    }
}

pub fn board_projection_path(store: &BoardStore) -> PathBuf {
    store.dir().join(layout::BOARD_PROJECTION)
}

struct PinnedSegment {
    replica: ReplicaId,
    replica_dir: Arc<OwnedFd>,
    file_name: String,
    rel_path: String,
    path: PathBuf,
}

/// Enumerate canonical `events/<replica>/NNNNNN.jsonl` segments in ascending replica and segment
/// order, rejecting symlink directories and non-regular segment files.
pub fn board_segment_files(ws: &Workspace) -> Result<Vec<PathBuf>, Error> {
    Ok(pin_board_segments(ws)?
        .into_iter()
        .map(|seg| seg.path)
        .collect())
}

fn pin_board_segments(ws: &Workspace) -> Result<Vec<PinnedSegment>, Error> {
    let Some(events_fd) = open_existing_dir_if_present(&ws.events_dir)? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for replica_name in dir_entry_names_at(&events_fd, &ws.events_dir)? {
        let Some(replica) = ReplicaId::parse(&replica_name) else {
            continue;
        };
        let Some((replica_fd, folder)) =
            open_existing_subdir_at(&events_fd, &ws.events_dir, &replica_name)?
        else {
            continue;
        };
        let replica_dir = Arc::new(replica_fd);
        for file_name in dir_entry_names_at(&replica_dir, &folder)? {
            if !is_segment_file(&file_name) {
                continue;
            }
            let path = folder.join(&file_name);
            match rustix::fs::statat(&replica_dir, &file_name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => match FileType::from_raw_mode(stat.st_mode) {
                    FileType::RegularFile => out.push(PinnedSegment {
                        replica,
                        replica_dir: Arc::clone(&replica_dir),
                        rel_path: format!("{replica_name}/{file_name}"),
                        file_name,
                        path,
                    }),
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
    }
    Ok(out)
}

fn open_pinned_segment(seg: &PinnedSegment) -> Result<File, io::Error> {
    let fd = rustix::fs::openat(
        &seg.replica_dir,
        &seg.file_name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(io::Error::from)?;
    let file = File::from(fd);
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "board segment is not a regular file",
        ));
    }
    Ok(file)
}

/// Load a board projection strictly read-only: uses a validated `board-projection` snapshot cache
/// when current, otherwise replays segments in memory without ever writing to disk.
pub fn load_board_projection_readonly(store: &BoardStore) -> Result<BoardProjection, Error> {
    let ws = store.workspace();
    let segments = pin_board_segments(ws)?;
    if let Some(build) = ws.settings.build.as_deref()
        && let Some(hit) = try_read_cache(store, &segments, build)
    {
        return Ok(hit);
    }
    let (projection, _) = replay_segments(ws, &segments)?;
    Ok(projection)
}

/// Load a board projection while holding `ws.lock`: uses a validated `board-projection` snapshot
/// cache when current, otherwise replays segments and atomically refreshes `board-projection`
/// without fsync.
pub fn load_board_projection_locked(lock: &BoardWsLock<'_>) -> Result<BoardProjection, Error> {
    let store = lock.store();
    let ws = lock.workspace();
    let segments = pin_board_segments(ws)?;
    let Some(build) = ws.settings.build.as_deref() else {
        let (projection, _) = replay_segments(ws, &segments)?;
        return Ok(projection);
    };
    if let Some(hit) = try_read_cache(store, &segments, build) {
        return Ok(hit);
    }
    let (projection, replayed) = replay_segments(ws, &segments)?;
    if replayed.whole && !replayed.files.is_empty() && ws.events_dir.is_dir() {
        let made = BoardMade {
            build: build.to_owned(),
            files: replayed.files,
        };
        save_board_cache(lock, &made, &projection);
    }
    Ok(projection)
}

struct ReplayedSegments {
    whole: bool,
    files: Vec<HeldSegment>,
}

fn replay_segments(
    ws: &Workspace,
    segments: &[PinnedSegment],
) -> Result<(BoardProjection, ReplayedSegments), Error> {
    let mut journal = BoardJournal::new();
    let mut whole = true;
    let mut files = Vec::with_capacity(segments.len());

    for seg in segments {
        ws.settings.failpoints.hit("journal.before-read");
        let mut file = open_pinned_segment(seg).map_err(|err| IoError::at(&err, &seg.path))?;
        let before = file
            .metadata()
            .ok()
            .and_then(|meta| FileKey::of_meta(&meta));
        let mut data = Vec::new();
        file.read_to_end(&mut data)
            .map_err(|err| IoError::at(&err, &seg.path))?;
        let after = file
            .metadata()
            .ok()
            .and_then(|meta| FileKey::of_meta(&meta));
        let key = before.filter(|b| Some(*b) == after);
        let ended_with_lf = data.last().is_none_or(|&byte| byte == b'\n');
        whole &= ended_with_lf;

        let origin = seg.path.display().to_string();
        if ended_with_lf {
            journal.add_segment(&data, seg.replica, &origin);
        } else {
            let trimmed = complete_board_prefix(&data);
            journal.add_segment(&trimmed, seg.replica, &origin);
        }

        if let Some(key) = key {
            files.push(HeldSegment {
                rel_path: seg.rel_path.clone(),
                key,
                sum: content_sum(&data),
            });
        } else {
            whole = false;
        }
    }

    files.sort_unstable_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok((journal.replay(), ReplayedSegments { whole, files }))
}

fn try_read_cache(
    store: &BoardStore,
    segments: &[PinnedSegment],
    build: &str,
) -> Option<BoardProjection> {
    let stored = read_cache_file(&board_projection_path(store))?;
    if stored.made.build != build || stored.made.files.len() != segments.len() {
        return None;
    }
    let expected: BTreeMap<&str, &HeldSegment> = stored
        .made
        .files
        .iter()
        .map(|held| (held.rel_path.as_str(), held))
        .collect();
    if expected.len() != segments.len() {
        return None;
    }

    for seg in segments {
        let was = expected.get(seg.rel_path.as_str())?;
        let mut file = open_pinned_segment(seg).ok()?;
        let meta = file.metadata().ok()?;
        let now_key = FileKey::of_meta(&meta)?;
        if now_key != was.key {
            return None;
        }
        if !was.key.settled_before(stored.written) {
            let mut data = Vec::new();
            file.read_to_end(&mut data).ok()?;
            let after_key = file.metadata().ok().and_then(|m| FileKey::of_meta(&m));
            if after_key != Some(now_key) || content_sum(&data) != was.sum {
                return None;
            }
        }
    }

    stored.decode_payload()
}

fn sweep_stale_cache_temps(dir: &Path) {
    let Ok(dir_fd) = open_existing_dir_nofollow(dir) else {
        return;
    };
    let Ok(entries) = dir_entry_names_at(&dir_fd, dir) else {
        return;
    };
    let prefix = format!(".{}.", layout::BOARD_PROJECTION);
    for name in entries {
        if !name.starts_with(&prefix) || !name.ends_with(".tmp") {
            continue;
        }
        if let Ok(stat) = rustix::fs::statat(&dir_fd, &name, AtFlags::SYMLINK_NOFOLLOW)
            && FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
        {
            let _ = rustix::fs::unlinkat(&dir_fd, &name, AtFlags::empty());
        }
    }
}

fn save_board_cache(lock: &BoardWsLock<'_>, made: &BoardMade, projection: &BoardProjection) {
    sweep_stale_cache_temps(lock.store().dir());
    lock.workspace()
        .settings
        .failpoints
        .hit("projection.before-save");
    let made_bytes = encode_made(made);
    let payload = projection.encode();
    let header = encode_header(&made_bytes, &payload);
    let _ = write_existing_cache_parts(
        lock.store().dir(),
        layout::BOARD_PROJECTION,
        &[&header, &made_bytes, &payload],
        &lock.workspace().settings.failpoints,
    );
}

fn read_part(file: &mut File, len: u64, expected: ContentSum) -> Option<Vec<u8>> {
    let len = usize::try_from(len).ok()?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len).ok()?;
    bytes.resize(len, 0);
    file.read_exact(&mut bytes).ok()?;
    (sum(&bytes) == expected).then_some(bytes)
}

fn read_cache_file(path: &Path) -> Option<StoredBoardCache> {
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .ok()?;
    let mut file = File::from(fd);
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let size = meta.len();
    let written = FileKey::of_meta(&meta)?.written();
    let mut header = [0u8; HEADER_LEN];
    file.read_exact(&mut header).ok()?;
    let mut at = Fields(&header, 0);
    let ok = at.take::<16>()? == *MAGIC
        && u32::from_le_bytes(at.take()?) == BOARD_PROJECTION_ENCODING
        && u32::from_le_bytes(at.take()?) == LAYOUT;
    if !ok {
        return None;
    }
    let made_len = at.u64()?;
    let payload_len = at.u64()?;
    let made_sum = ContentSum::from_bytes(at.take()?);
    let payload_sum = ContentSum::from_bytes(at.take()?);
    let expected_size = (HEADER_LEN as u64)
        .checked_add(made_len)?
        .checked_add(payload_len)?;
    if expected_size != size {
        return None;
    }
    let made_bytes = read_part(&mut file, made_len, made_sum)?;
    let made = decode_made(&made_bytes)?;
    Some(StoredBoardCache {
        made,
        written,
        file,
        payload_len,
        payload_sum,
    })
}

fn encode_header(made: &[u8], payload: &[u8]) -> [u8; HEADER_LEN] {
    let mut out = [0u8; HEADER_LEN];
    out[0..16].copy_from_slice(MAGIC);
    out[16..20].copy_from_slice(&BOARD_PROJECTION_ENCODING.to_le_bytes());
    out[20..24].copy_from_slice(&LAYOUT.to_le_bytes());
    out[24..32].copy_from_slice(&(made.len() as u64).to_le_bytes());
    out[32..40].copy_from_slice(&(payload.len() as u64).to_le_bytes());
    out[40..56].copy_from_slice(sum(made).as_bytes());
    out[56..72].copy_from_slice(sum(payload).as_bytes());
    out
}

fn encode_made(made: &BoardMade) -> Vec<u8> {
    let mut out = Vec::new();
    let write_text = |out: &mut Vec<u8>, text: &str| {
        out.extend_from_slice(&(text.len() as u64).to_le_bytes());
        out.extend_from_slice(text.as_bytes());
    };
    write_text(&mut out, &made.build);
    out.extend_from_slice(&(made.files.len() as u64).to_le_bytes());
    for held in &made.files {
        write_text(&mut out, &held.rel_path);
        out.extend_from_slice(held.sum.as_bytes());
        out.extend_from_slice(&held.key.bytes());
    }
    out
}

fn decode_made(bytes: &[u8]) -> Option<BoardMade> {
    let mut at = Fields(bytes, 0);
    let build = at.text()?;
    let count = usize::try_from(at.u64()?).ok()?;
    let mut files = Vec::with_capacity(count.min(bytes.len()));
    for _ in 0..count {
        let rel_path = at.text()?;
        let sum = ContentSum::from_bytes(at.take::<16>()?);
        let key = FileKey::from_bytes(at.take()?);
        files.push(HeldSegment { rel_path, key, sum });
    }
    (at.1 == bytes.len()).then_some(BoardMade { build, files })
}

struct Fields<'a>(&'a [u8], usize);

impl Fields<'_> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let end = self.1.checked_add(N)?;
        let taken = self.0.get(self.1..end)?.try_into().ok()?;
        self.1 = end;
        Some(taken)
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take()?))
    }

    fn text(&mut self) -> Option<String> {
        let len = usize::try_from(self.u64()?).ok()?;
        let end = self.1.checked_add(len)?;
        let text = std::str::from_utf8(self.0.get(self.1..end)?)
            .ok()?
            .to_owned();
        self.1 = end;
        Some(text)
    }
}

#[cfg(test)]
pub(super) fn encode_forged_cache_for_test(
    build: &str,
    rel_path: &str,
    key: FileKey,
    sum: ContentSum,
    projection: &BoardProjection,
) -> Vec<u8> {
    let made = BoardMade {
        build: build.to_owned(),
        files: vec![HeldSegment {
            rel_path: rel_path.to_owned(),
            key,
            sum,
        }],
    };
    let made_bytes = encode_made(&made);
    let payload = projection.encode();
    let header = encode_header(&made_bytes, &payload);
    let mut out = Vec::with_capacity(header.len() + made_bytes.len() + payload.len());
    out.extend_from_slice(&header);
    out.extend_from_slice(&made_bytes);
    out.extend_from_slice(&payload);
    out
}

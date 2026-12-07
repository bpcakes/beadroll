use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufRead as _, BufReader};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use beadroll_core::journal::{AttemptLine, classify_attempt_line, is_retained_segment_line};
use beadroll_git::IoError;

use crate::error::Error;
use crate::memo::FileKey;

pub(super) const MAX_INSPECT_LINE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FileStamp {
    key: FileKey,
    mode: u32,
    uid: u32,
    gid: u32,
}

impl FileStamp {
    pub(crate) fn of_meta(meta: &std::fs::Metadata) -> Option<Self> {
        Some(Self {
            key: FileKey::of_meta(meta)?,
            mode: meta.mode(),
            uid: meta.uid(),
            gid: meta.gid(),
        })
    }
}

#[derive(Debug, Default)]
pub(crate) struct UnrelatedFiles {
    by_dir: HashMap<PathBuf, HashMap<PathBuf, FileStamp>>,
}

impl UnrelatedFiles {
    pub(crate) fn get(&self, dir: &Path, path: &Path) -> Option<FileStamp> {
        self.by_dir
            .get(dir)
            .and_then(|entries| entries.get(path))
            .copied()
    }

    pub(crate) fn update(
        &mut self,
        dir: &Path,
        path: &Path,
        previous: Option<FileStamp>,
        next: Option<FileStamp>,
    ) {
        if previous == next {
            return;
        }
        match next {
            Some(stamp) => {
                self.by_dir
                    .entry(dir.to_path_buf())
                    .or_default()
                    .insert(path.to_path_buf(), stamp);
            }
            None => self.remove(dir, path),
        }
    }

    pub(crate) fn remove(&mut self, dir: &Path, path: &Path) {
        let empty = if let Some(entries) = self.by_dir.get_mut(dir) {
            entries.remove(path);
            entries.is_empty()
        } else {
            false
        };
        if empty {
            self.by_dir.remove(dir);
        }
    }

    pub(crate) fn prune_dir(&mut self, dir: &Path, present_paths: &[&PathBuf]) {
        let Some(entries) = self.by_dir.get_mut(dir) else {
            return;
        };
        if present_paths.is_empty() {
            self.by_dir.remove(dir);
            return;
        }
        let present: HashSet<&Path> = present_paths.iter().map(|path| path.as_path()).collect();
        entries.retain(|cached, _| present.contains(cached.as_path()));
        if entries.is_empty() {
            self.by_dir.remove(dir);
        }
    }

    pub(crate) fn retain_dirs(&mut self, present_dirs: &[PathBuf]) {
        if self.by_dir.is_empty() {
            return;
        }
        if present_dirs.is_empty() {
            self.by_dir.clear();
            return;
        }
        let present: HashSet<&Path> = present_dirs.iter().map(PathBuf::as_path).collect();
        self.by_dir.retain(|dir, _| present.contains(dir.as_path()));
    }

    pub(crate) fn clear(&mut self) {
        self.by_dir.clear();
    }

    #[cfg(test)]
    pub(crate) fn contains(&self, dir: &Path, path: &Path) -> bool {
        self.by_dir
            .get(dir)
            .is_some_and(|entries| entries.contains_key(path))
    }

    #[cfg(test)]
    pub(crate) fn dir_count(&self) -> usize {
        self.by_dir.len()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SourceKind {
    RegularFile,
    Symlink,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum SegmentOutcome {
    Unrelated,
    Events { count: usize, kind: SourceKind },
    TooLarge { kind: SourceKind },
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum AttemptOutcome {
    Unrelated,
    Canonical {
        id: String,
        kind: SourceKind,
    },
    MultiEvent {
        first_id: String,
        count: usize,
        kind: SourceKind,
    },
    MixedReplica {
        own_count: usize,
        kind: SourceKind,
    },
    Damaged {
        own_count: usize,
        kind: SourceKind,
    },
    TooLarge {
        kind: SourceKind,
    },
}

enum OpenedSource {
    Skip,
    CachedUnrelated,
    Open {
        file: File,
        kind: SourceKind,
        before: Option<FileStamp>,
    },
}

fn current_regular_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    meta.file_type()
        .is_file()
        .then(|| FileStamp::of_meta(&meta))
        .flatten()
}

fn open_symlink_target(
    path: &Path,
    open: impl FnOnce(&Path) -> io::Result<File>,
) -> Result<OpenedSource, Error> {
    let target = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(OpenedSource::Skip),
        Err(error) => return Err(IoError::at(&error, path).into()),
    };
    if !target.is_file() {
        return Ok(OpenedSource::Skip);
    }
    match open(path) {
        Ok(file) => Ok(OpenedSource::Open {
            file,
            kind: SourceKind::Symlink,
            before: None,
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(OpenedSource::Skip),
        Err(error) => Err(IoError::at(&error, path).into()),
    }
}

fn open_for_inspection_with(
    path: &Path,
    cached: Option<FileStamp>,
    open: impl FnOnce(&Path) -> io::Result<File>,
) -> Result<OpenedSource, Error> {
    let lmeta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(OpenedSource::Skip),
        Err(error) => return Err(IoError::at(&error, path).into()),
    };
    if lmeta.file_type().is_symlink() {
        return open_symlink_target(path, open);
    }
    if !lmeta.file_type().is_file() {
        return Ok(OpenedSource::Skip);
    }
    let before = FileStamp::of_meta(&lmeta);
    if before.is_some() && cached == before {
        return Ok(OpenedSource::CachedUnrelated);
    }
    let file = match open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(OpenedSource::Skip),
        Err(error) => return Err(IoError::at(&error, path).into()),
    };
    let fmeta = file.metadata().map_err(|error| IoError::at(&error, path))?;
    if !fmeta.is_file() {
        return Ok(OpenedSource::Skip);
    }
    let opened = FileStamp::of_meta(&fmeta);
    let kind = if opened == before {
        SourceKind::RegularFile
    } else if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        SourceKind::Symlink
    } else {
        SourceKind::RegularFile
    };
    let cacheable =
        before.filter(|stamp| kind == SourceKind::RegularFile && opened == Some(*stamp));
    Ok(OpenedSource::Open {
        file,
        kind,
        before: cacheable,
    })
}

enum CandidateLine {
    Eof,
    Empty,
    NotJsonObject,
    Object,
    TooLarge,
}

fn skip_to_newline(reader: &mut BufReader<File>, path: &Path) -> Result<(), Error> {
    loop {
        let buf = reader
            .fill_buf()
            .map_err(|error| IoError::at(&error, path))?;
        if buf.is_empty() {
            return Ok(());
        }
        if let Some(pos) = buf.iter().position(|b| *b == b'\n') {
            reader.consume(pos + 1);
            return Ok(());
        }
        let len = buf.len();
        reader.consume(len);
    }
}

fn scan_leading_bytes(reader: &mut BufReader<File>, path: &Path) -> Result<CandidateLine, Error> {
    let mut saw_any = false;
    let mut saw_non_json_ws = false;
    loop {
        let buf = reader
            .fill_buf()
            .map_err(|error| IoError::at(&error, path))?;
        if buf.is_empty() {
            return Ok(if saw_any {
                CandidateLine::Empty
            } else {
                CandidateLine::Eof
            });
        }
        let mut consumed = 0;
        let mut found_object = false;
        let mut found_other = false;
        let mut found_newline = false;
        for (idx, &byte) in buf.iter().enumerate() {
            saw_any = true;
            match byte {
                b'\n' => {
                    consumed = idx + 1;
                    found_newline = true;
                    break;
                }
                b' ' | b'\t' | b'\r' => consumed = idx + 1,
                b'\x0b' | b'\x0c' => {
                    saw_non_json_ws = true;
                    consumed = idx + 1;
                }
                b'{' if !saw_non_json_ws => {
                    consumed = idx;
                    found_object = true;
                    break;
                }
                _ => {
                    consumed = idx + 1;
                    found_other = true;
                    break;
                }
            }
        }
        reader.consume(consumed);
        if found_newline {
            return Ok(CandidateLine::Empty);
        }
        if found_other {
            skip_to_newline(reader, path)?;
            return Ok(CandidateLine::NotJsonObject);
        }
        if found_object {
            return Ok(CandidateLine::Object);
        }
    }
}

fn read_candidate_line(
    reader: &mut BufReader<File>,
    path: &Path,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<CandidateLine, Error> {
    out.clear();
    match scan_leading_bytes(reader, path)? {
        CandidateLine::Object => {}
        other => return Ok(other),
    }
    loop {
        let buf = reader
            .fill_buf()
            .map_err(|error| IoError::at(&error, path))?;
        if buf.is_empty() {
            return Ok(CandidateLine::Object);
        }
        if let Some(pos) = buf.iter().position(|b| *b == b'\n') {
            if max_bytes.saturating_sub(out.len()) < pos {
                return Ok(CandidateLine::TooLarge);
            }
            out.extend_from_slice(&buf[..pos]);
            reader.consume(pos + 1);
            return Ok(CandidateLine::Object);
        }
        if max_bytes.saturating_sub(out.len()) < buf.len() {
            return Ok(CandidateLine::TooLarge);
        }
        out.extend_from_slice(buf);
        let len = buf.len();
        reader.consume(len);
    }
}

pub(super) fn inspect_segment(
    path: &Path,
    replica: &str,
    max_bytes: usize,
    cached: Option<FileStamp>,
) -> Result<(SegmentOutcome, Option<FileStamp>), Error> {
    inspect_segment_with(path, replica, max_bytes, cached, |p| File::open(p))
}

pub(super) fn inspect_segment_with(
    path: &Path,
    replica: &str,
    max_bytes: usize,
    cached: Option<FileStamp>,
    open: impl FnOnce(&Path) -> io::Result<File>,
) -> Result<(SegmentOutcome, Option<FileStamp>), Error> {
    let (file, kind, before) = match open_for_inspection_with(path, cached, open)? {
        OpenedSource::CachedUnrelated => return Ok((SegmentOutcome::Unrelated, cached)),
        OpenedSource::Skip => return Ok((SegmentOutcome::Unrelated, None)),
        OpenedSource::Open { file, kind, before } => (file, kind, before),
    };
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut count = 0;
    loop {
        match read_candidate_line(&mut reader, path, &mut line, max_bytes)? {
            CandidateLine::Eof => break,
            CandidateLine::Empty | CandidateLine::NotJsonObject => {}
            CandidateLine::TooLarge => return Ok((SegmentOutcome::TooLarge { kind }, None)),
            CandidateLine::Object => {
                if is_retained_segment_line(&line, replica) {
                    count += 1;
                }
            }
        }
    }
    if count == 0 {
        let stable = before.filter(|stamp| current_regular_stamp(path) == Some(*stamp));
        return Ok((SegmentOutcome::Unrelated, stable));
    }
    Ok((SegmentOutcome::Events { count, kind }, None))
}

pub(super) fn inspect_attempt(
    path: &Path,
    replica: &str,
    max_bytes: usize,
    cached: Option<FileStamp>,
) -> Result<(AttemptOutcome, Option<FileStamp>), Error> {
    inspect_attempt_with(path, replica, max_bytes, cached, |p| File::open(p))
}

pub(super) fn inspect_attempt_with(
    path: &Path,
    replica: &str,
    max_bytes: usize,
    cached: Option<FileStamp>,
    open: impl FnOnce(&Path) -> io::Result<File>,
) -> Result<(AttemptOutcome, Option<FileStamp>), Error> {
    let (file, kind, before) = match open_for_inspection_with(path, cached, open)? {
        OpenedSource::CachedUnrelated => return Ok((AttemptOutcome::Unrelated, cached)),
        OpenedSource::Skip => return Ok((AttemptOutcome::Unrelated, None)),
        OpenedSource::Open { file, kind, before } => (file, kind, before),
    };
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut first_own_id = None;
    let mut own_count = 0;
    let mut saw_other_replica = false;
    let mut saw_damaged_record = false;
    let mut saw_non_attempt_line = false;
    loop {
        match read_candidate_line(&mut reader, path, &mut line, max_bytes)? {
            CandidateLine::Eof => break,
            CandidateLine::Empty => {}
            CandidateLine::NotJsonObject => saw_non_attempt_line = true,
            CandidateLine::TooLarge => return Ok((AttemptOutcome::TooLarge { kind }, None)),
            CandidateLine::Object => match classify_attempt_line(&line) {
                AttemptLine::Empty => {}
                AttemptLine::Other => saw_non_attempt_line = true,
                AttemptLine::Damaged => saw_damaged_record = true,
                AttemptLine::Valid {
                    id,
                    replica: line_replica,
                } => {
                    if line_replica == replica {
                        own_count += 1;
                        if first_own_id.is_none() {
                            first_own_id = Some(id);
                        }
                    } else {
                        saw_other_replica = true;
                    }
                }
            },
        }
    }
    if saw_damaged_record || ((own_count > 0 || saw_other_replica) && saw_non_attempt_line) {
        return Ok((AttemptOutcome::Damaged { own_count, kind }, None));
    }
    if own_count == 0 {
        let stable = before.filter(|stamp| current_regular_stamp(path) == Some(*stamp));
        return Ok((AttemptOutcome::Unrelated, stable));
    }
    if saw_other_replica {
        return Ok((AttemptOutcome::MixedReplica { own_count, kind }, None));
    }
    match first_own_id {
        Some(first_id) if own_count > 1 => Ok((
            AttemptOutcome::MultiEvent {
                first_id,
                count: own_count,
                kind,
            },
            None,
        )),
        Some(id) => Ok((AttemptOutcome::Canonical { id, kind }, None)),
        None => {
            let stable = before.filter(|stamp| current_regular_stamp(path) == Some(*stamp));
            Ok((AttemptOutcome::Unrelated, stable))
        }
    }
}

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use beadroll_core::journal::{AttemptLine, classify_attempt_line, is_retained_segment_line};
use beadroll_git::IoError;
use rustix::fs::{Mode, OFlags};

use crate::error::Error;
use crate::memo::FileKey;

pub(super) const MAX_INSPECT_LINE_BYTES: usize = 8 * 1024 * 1024;

pub(super) const SETTLE_MARGIN_NS: i128 = 2_000_000_000;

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

    pub(crate) fn settled_before(&self, moment: i128) -> bool {
        self.key.settled_before(moment)
    }

    #[cfg(test)]
    pub(super) fn written(&self) -> i128 {
        self.key.written()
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
pub(super) enum SegmentOutcome {
    Unrelated,
    Events(usize),
    TooLarge,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AttemptOutcome {
    Unrelated,
    Candidate,
    Damaged,
    TooLarge,
}

enum OpenedSource {
    Skip,
    CachedUnrelated,
    Open {
        file: File,
        limit: u64,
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
    let file = match open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(OpenedSource::Skip),
        Err(error) => return Err(IoError::at(&error, path).into()),
    };
    let fmeta = file.metadata().map_err(|error| IoError::at(&error, path))?;
    if !fmeta.is_file() {
        return Ok(OpenedSource::Skip);
    }
    Ok(OpenedSource::Open {
        file,
        limit: fmeta.len(),
        before: None,
    })
}

fn open_for_inspection_with(
    path: &Path,
    cached: Option<FileStamp>,
    settled_before: i128,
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
    if before.is_some_and(|stamp| cached == Some(stamp) && stamp.settled_before(settled_before)) {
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
    let cacheable = before.filter(|stamp| {
        FileStamp::of_meta(&fmeta) == Some(*stamp) && stamp.settled_before(settled_before)
    });
    Ok(OpenedSource::Open {
        file,
        limit: fmeta.len(),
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

fn skip_to_newline(reader: &mut impl BufRead, path: &Path) -> Result<(), Error> {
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

fn scan_leading_bytes(reader: &mut impl BufRead, path: &Path) -> Result<CandidateLine, Error> {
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
    reader: &mut impl BufRead,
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

pub(super) fn open_nonblocking(path: &Path) -> io::Result<File> {
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(io::Error::from)?;
    Ok(File::from(fd))
}

pub(super) fn inspect_segment(
    path: &Path,
    max_bytes: usize,
    cached: Option<FileStamp>,
    settled_before: i128,
) -> Result<(SegmentOutcome, Option<FileStamp>), Error> {
    inspect_segment_with(path, max_bytes, cached, settled_before, open_nonblocking)
}

pub(super) fn inspect_segment_with(
    path: &Path,
    max_bytes: usize,
    cached: Option<FileStamp>,
    settled_before: i128,
    open: impl FnOnce(&Path) -> io::Result<File>,
) -> Result<(SegmentOutcome, Option<FileStamp>), Error> {
    let (file, limit, before) = match open_for_inspection_with(path, cached, settled_before, open)?
    {
        OpenedSource::CachedUnrelated => return Ok((SegmentOutcome::Unrelated, cached)),
        OpenedSource::Skip => return Ok((SegmentOutcome::Unrelated, None)),
        OpenedSource::Open {
            file,
            limit,
            before,
        } => (file, limit, before),
    };
    let mut reader = BufReader::new(file.take(limit));
    let outcome = inspect_segment_reader(&mut reader, path, max_bytes)?;
    if outcome == SegmentOutcome::Unrelated {
        let stable = before.filter(|stamp| current_regular_stamp(path) == Some(*stamp));
        return Ok((SegmentOutcome::Unrelated, stable));
    }
    Ok((outcome, None))
}

pub(super) fn inspect_segment_reader(
    reader: &mut impl BufRead,
    path: &Path,
    max_bytes: usize,
) -> Result<SegmentOutcome, Error> {
    let mut line = Vec::new();
    let mut count = 0;
    loop {
        match read_candidate_line(reader, path, &mut line, max_bytes)? {
            CandidateLine::Eof => break,
            CandidateLine::Empty | CandidateLine::NotJsonObject => {}
            CandidateLine::TooLarge => return Ok(SegmentOutcome::TooLarge),
            CandidateLine::Object => {
                if is_retained_segment_line(&line) {
                    count += 1;
                }
            }
        }
    }
    Ok(if count == 0 {
        SegmentOutcome::Unrelated
    } else {
        SegmentOutcome::Events(count)
    })
}

pub(super) fn inspect_attempt(
    path: &Path,
    max_bytes: usize,
    cached: Option<FileStamp>,
    settled_before: i128,
) -> Result<(AttemptOutcome, Option<FileStamp>), Error> {
    inspect_attempt_with(path, max_bytes, cached, settled_before, open_nonblocking)
}

pub(super) fn inspect_attempt_with(
    path: &Path,
    max_bytes: usize,
    cached: Option<FileStamp>,
    settled_before: i128,
    open: impl FnOnce(&Path) -> io::Result<File>,
) -> Result<(AttemptOutcome, Option<FileStamp>), Error> {
    let (file, limit, before) = match open_for_inspection_with(path, cached, settled_before, open)?
    {
        OpenedSource::CachedUnrelated => return Ok((AttemptOutcome::Unrelated, cached)),
        OpenedSource::Skip => return Ok((AttemptOutcome::Unrelated, None)),
        OpenedSource::Open {
            file,
            limit,
            before,
        } => (file, limit, before),
    };
    let mut reader = BufReader::new(file.take(limit));
    let outcome = inspect_attempt_reader(&mut reader, path, max_bytes)?;
    if outcome == AttemptOutcome::Unrelated {
        let stable = before.filter(|stamp| current_regular_stamp(path) == Some(*stamp));
        return Ok((AttemptOutcome::Unrelated, stable));
    }
    Ok((outcome, None))
}

pub(super) fn inspect_attempt_reader(
    reader: &mut impl BufRead,
    path: &Path,
    max_bytes: usize,
) -> Result<AttemptOutcome, Error> {
    let mut line = Vec::new();
    let mut saw_valid = false;
    let mut saw_damaged = false;
    let mut saw_other = false;
    loop {
        match read_candidate_line(reader, path, &mut line, max_bytes)? {
            CandidateLine::Eof => break,
            CandidateLine::Empty => {}
            CandidateLine::NotJsonObject => saw_other = true,
            CandidateLine::TooLarge => return Ok(AttemptOutcome::TooLarge),
            CandidateLine::Object => match classify_attempt_line(&line) {
                AttemptLine::Empty => {}
                AttemptLine::Valid => saw_valid = true,
                AttemptLine::Damaged => saw_damaged = true,
                AttemptLine::Other => saw_other = true,
            },
        }
    }
    if saw_damaged || (saw_valid && saw_other) {
        return Ok(AttemptOutcome::Damaged);
    }
    if saw_valid {
        return Ok(AttemptOutcome::Candidate);
    }
    Ok(AttemptOutcome::Unrelated)
}

use beadroll_core::id::ReplicaId;
use std::borrow::Borrow;
use std::fs::File;
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};

use beadroll_core::json::Value;
use beadroll_core::text::parse_integer;
use beadroll_git::IoError;
use rustix::fs::{Mode, OFlags};

use super::{complete_prefix, encode_events, paths};
use crate::{
    FileMode,
    error::Error,
    failpoint::{Fired, kill_self},
    fs::{check_exact_entry, flush_parent, flush_up_to, fsync, private_dirs, write_atomic},
    workspace::Workspace,
};

enum TailState {
    Whole,
    Torn(File),
}

pub fn repair_tail(ws: &Workspace, path: &Path) -> Result<(), Error> {
    paths::reject_symlink_segment(path)?;
    let mut file = match inspect_tail(path)? {
        TailState::Whole => return Ok(()),
        TailState::Torn(file) => file,
    };
    let mut data = Vec::new();
    file.read_to_end(&mut data)
        .map_err(|e| IoError::at(&e, path))?;
    let fixed = complete_prefix(&data);
    if fixed == data {
        return Ok(());
    }
    if !fixed.starts_with(&data) {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let torn = path.with_file_name(format!("{name}.torn-{}", ws.settings.clock.real_ns()));
        write_atomic(
            &torn,
            &data[fixed.len()..],
            FileMode::Private,
            &ws.settings.failpoints,
        )?;
    }
    write_atomic(path, &fixed, FileMode::Private, &ws.settings.failpoints)
}

fn inspect_tail(path: &Path) -> Result<TailState, Error> {
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .map_err(|e| IoError::at(&io::Error::from(e), path))?;
    let mut file = File::from(fd);
    let meta = file.metadata().map_err(|e| IoError::at(&e, path))?;
    if !meta.is_file() {
        return Ok(TailState::Torn(file));
    }
    let len = meta.len();
    if len == 0 {
        return Ok(TailState::Whole);
    }
    let mut last = [0u8];
    file.seek(SeekFrom::Start(len - 1))
        .and_then(|_| file.read_exact(&mut last))
        .map_err(|e| IoError::at(&e, path))?;
    if last == *b"\n" {
        return Ok(TailState::Whole);
    }
    file.seek(SeekFrom::Start(0))
        .map_err(|e| IoError::at(&e, path))?;
    Ok(TailState::Torn(file))
}

#[cfg(test)]
fn ends_whole(path: &Path) -> Result<bool, Error> {
    Ok(matches!(inspect_tail(path)?, TailState::Whole))
}

pub fn active_segment(ws: &Workspace, replica: ReplicaId) -> Result<PathBuf, Error> {
    let folder = paths::validated_replica_folder(ws, replica)?;
    let segments = paths::replica_segments(ws, &folder)?;
    active_segment_in(ws, &folder, &segments)
}

fn active_segment_in(
    ws: &Workspace,
    folder: &Path,
    segments: &[PathBuf],
) -> Result<PathBuf, Error> {
    let Some(last) = segments.last() else {
        let _ = check_exact_entry(folder, "000001.jsonl")?;
        return Ok(folder.join("000001.jsonl"));
    };
    let size = std::fs::metadata(last)
        .map_err(|e| IoError::at(&e, last))?
        .len();
    if i128::from(size) < ws.settings.rotate_bytes {
        return Ok(last.clone());
    }
    let name = last.file_name().unwrap_or_default().to_string_lossy();
    let stem = name.strip_suffix(".jsonl").unwrap_or(&name);
    let unnumbered = || {
        Error::io_message(format!(
            "{} is not a numbered journal segment; move it out of {}",
            last.display(),
            folder.display()
        ))
    };
    let next = parse_integer(stem)
        .and_then(|number| number.plus_one())
        .ok_or_else(unnumbered)?;
    let next_name = format!("{}.jsonl", next.zero_padded(6));
    let next = folder.join(&next_name);
    if next.file_name() <= last.file_name() {
        return Err(Error::io_message(format!(
            "{} would sort before {}, this journal's last segment, and be read before it: set \
             BEAD_ROTATE_BYTES above its {size} bytes to go on appending to it",
            next.display(),
            last.display()
        )));
    }
    let _ = check_exact_entry(folder, &next_name)?;
    Ok(next)
}

/// ```compile_fail,E0308
/// fn write(ws: &beadroll_store::Workspace, event: beadroll_core::json::Value) {
///     beadroll_store::append_events(ws, "../not-a-replica", [event]);
/// }
/// ```
pub fn append_events(
    ws: &Workspace,
    replica: ReplicaId,
    events: impl IntoIterator<Item = impl Borrow<Value>>,
) -> Result<(), Error> {
    let folder = paths::validated_replica_folder(ws, replica)?;
    let segments = paths::replica_segments(ws, &folder)?;
    for segment in &segments {
        repair_tail(ws, segment)?;
    }
    let path = active_segment_in(ws, &folder, &segments)?;
    let failpoints = &ws.settings.failpoints;
    if let Some(parent) = path.parent() {
        private_dirs(parent, failpoints)?;
    }
    let data = encode_events(events)?;
    let fd = rustix::fs::open(
        &path,
        OFlags::WRONLY | OFlags::APPEND | OFlags::CREATE | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(|e| IoError::at(&io::Error::from(e), &path))?;
    let mut file = File::from(fd);
    let began = file
        .seek(SeekFrom::End(0))
        .map_err(|e| IoError::at(&e, &path))?;
    if began == 0 && segments.iter().all(|segment| *segment == path) {
        flush_up_to(&path, &ws.settings.home()?, failpoints)?;
    } else if began == 0 {
        flush_parent(&path, failpoints)?;
    }
    let mut rest: &[u8] = &data;
    if failpoints.has("append.mid") {
        let (half, after) = data.split_at(data.len() / 2);
        file.write_all(half).map_err(|e| IoError::at(&e, &path))?;
        file.flush().map_err(|e| IoError::at(&e, &path))?;
        if failpoints.hit("append.mid") == Some(Fired::TornSigkill) {
            fsync(&file, &path)?;
            kill_self();
        }
        rest = after;
    }
    file.write_all(rest).map_err(|e| IoError::at(&e, &path))?;
    fsync(&file, &path)?;
    if !data.is_empty() {
        ws.record_commit();
    }
    Ok(())
}

pub fn extend_segment(path: &Path, more: &[u8]) -> Result<(), Error> {
    let fd = rustix::fs::open(
        path,
        OFlags::WRONLY | OFlags::APPEND | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .map_err(|e| IoError::at(&io::Error::from(e), path))?;
    let mut file = File::from(fd);
    file.seek(SeekFrom::End(0))
        .map_err(|e| IoError::at(&e, path))?;
    file.write_all(more).map_err(|e| IoError::at(&e, path))?;
    fsync(&file, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_segment_is_whole_by_its_last_byte() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str, data: &[u8]| {
            let path = dir.path().join(name);
            std::fs::write(&path, data).unwrap();
            path
        };
        assert!(ends_whole(&file("empty", b"")).unwrap());
        assert!(ends_whole(&file("whole", b"{}\n{}\n")).unwrap());
        assert!(!ends_whole(&file("torn", b"{}\n{\"v\"")).unwrap());
        let unended = file("unended", b"{}");
        assert!(!ends_whole(&unended).unwrap());
        let TailState::Torn(mut reopened) = inspect_tail(&unended).unwrap() else {
            panic!("unended segment must yield its open descriptor");
        };
        let mut read_back = Vec::new();
        reopened.read_to_end(&mut read_back).unwrap();
        assert_eq!(read_back, b"{}");
        let folder = dir.path().join("000001.jsonl");
        std::fs::create_dir(&folder).unwrap();
        assert!(!ends_whole(&folder).unwrap(), "left to the whole read");
        let missing = dir.path().join("missing");
        let read = std::fs::read(&missing).unwrap_err();
        assert_eq!(
            ends_whole(&missing).unwrap_err(),
            Error::Io(IoError::at(&read, &missing))
        );
    }
}

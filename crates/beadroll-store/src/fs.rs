pub(crate) mod abandoned;
mod directory;
mod locked;
mod names;
mod prepared;

pub(crate) use directory::flush_up_to;
pub use directory::{Unflushed, flush_parent};
pub(crate) use locked::LockedFile;
pub(crate) use names::target_exists;
pub use names::{EntryPresence, ExactEntryCache, check_exact_entry, check_exact_leaf};
pub use prepared::{PreparedAtomic, prepare_atomic};

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use beadroll_core::json::{self, Value};
use beadroll_git::IoError;

#[cfg(test)]
use crate::CrashHooks;
use crate::error::Error;
use crate::failpoint::Failpoints;
use crate::memo::FileKey;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Durability {
    Cache,
    Whole,
    Durable,
}

pub(crate) enum Naming<'a> {
    Now,
    Batch(&'a mut Unflushed),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileMode {
    Checkout,
    Private,
}

impl FileMode {
    pub const fn bits(self) -> u32 {
        match self {
            FileMode::Checkout => 0o666,
            FileMode::Private => 0o600,
        }
    }
}

pub fn private_dirs(path: &Path, failpoints: &Failpoints) -> Result<(), Error> {
    directory::made_dirs(path, 0o700, failpoints)
}

pub fn private_dir(path: &Path, failpoints: &Failpoints) -> Result<(), Error> {
    private_dirs(path, failpoints)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| IoError::at(&e, path).into())
}

pub fn write_atomic(
    path: &Path,
    data: &[u8],
    file_mode: FileMode,
    failpoints: &Failpoints,
) -> Result<(), Error> {
    write_atomic_parts(path, &[data], file_mode, failpoints)
}

pub(crate) fn write_atomic_parts(
    path: &Path,
    parts: &[&[u8]],
    file_mode: FileMode,
    failpoints: &Failpoints,
) -> Result<(), Error> {
    written_whole(
        path,
        parts,
        file_mode,
        Durability::Durable,
        Naming::Now,
        failpoints,
    )
    .map(drop)
}

pub fn write_atomic_unflushed(
    path: &Path,
    data: &[u8],
    unflushed: &mut Unflushed,
    failpoints: &Failpoints,
) -> Result<(), Error> {
    written_whole(
        path,
        &[data],
        FileMode::Private,
        Durability::Durable,
        Naming::Batch(unflushed),
        failpoints,
    )
    .map(drop)
}

pub(crate) fn write_atomic_keyed(
    path: &Path,
    data: &[u8],
    failpoints: &Failpoints,
) -> Result<Option<FileKey>, Error> {
    let file = written_whole(
        path,
        &[data],
        FileMode::Private,
        Durability::Durable,
        Naming::Now,
        failpoints,
    )?;
    Ok(file.metadata().ok().as_ref().and_then(FileKey::of_meta))
}

pub(crate) fn write_cache_parts(
    path: &Path,
    parts: &[&[u8]],
    failpoints: &Failpoints,
) -> Result<(), Error> {
    // Un-fsynced atomic rename: caches are checksummed and rebuilt from journals on mismatch.
    written_whole(
        path,
        parts,
        FileMode::Private,
        Durability::Cache,
        Naming::Now,
        failpoints,
    )
    .map(drop)
}

pub(crate) fn write_cache_whole(
    path: &Path,
    data: &[u8],
    failpoints: &Failpoints,
) -> Result<(), Error> {
    written_whole(
        path,
        &[data],
        FileMode::Private,
        Durability::Whole,
        Naming::Now,
        failpoints,
    )
    .map(drop)
}

fn written_whole(
    path: &Path,
    parts: &[&[u8]],
    private: FileMode,
    durable: Durability,
    naming: Naming<'_>,
    failpoints: &Failpoints,
) -> Result<File, Error> {
    prepared::parts(path, parts, private, durable, failpoints)?.install_file(naming, failpoints)
}

fn temporary(path: &Path) -> PathBuf {
    let name = path.file_name().unwrap_or_default();
    let mut raw = b".".to_vec();
    raw.extend_from_slice(name.as_bytes());
    raw.extend_from_slice(format!(".{}.tmp", std::process::id()).as_bytes());
    path.with_file_name(OsStr::from_bytes(&raw))
}

pub fn fsync(file: &File, path: &Path) -> Result<(), IoError> {
    // Uses fsync(2), not F_FULLFSYNC.
    rustix::fs::fsync(file).map_err(|e| IoError::at(&io::Error::from(e), path))
}

pub fn dir_entries(folder: &Path) -> Result<Vec<PathBuf>, Error> {
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(IoError::at(&error, folder).into()),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| Error::Io(IoError::at(&e, folder)))?;
        paths.push(entry.path());
    }
    paths.sort_unstable_by(|a, b| a.as_os_str().cmp(b.as_os_str()));
    Ok(paths)
}

pub fn glob_ending(folder: &Path, ending: &str) -> Vec<PathBuf> {
    if !folder.is_dir() {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(folder) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.as_bytes().ends_with(ending.as_bytes()))
        })
        .collect();
    paths.sort_unstable_by(|a, b| a.as_os_str().cmp(b.as_os_str()));
    paths
}

pub fn has_suffix(path: &Path, suffix: &str) -> bool {
    let Some(name) = path.file_name() else {
        return false;
    };
    let name = name.as_bytes();
    name.len() > suffix.len() && name.ends_with(suffix.as_bytes())
}

pub fn read(path: &Path) -> Result<Vec<u8>, IoError> {
    std::fs::read(path).map_err(|e| IoError::at(&e, path))
}

pub(crate) fn read_keyed(path: &Path) -> io::Result<(Vec<u8>, Option<FileKey>)> {
    let file = File::open(path)?;
    let meta = file.metadata()?;
    let data = read_up_to(file, meta.len())?;
    let key = FileKey::of_meta(&meta).map(|key| key.up_to(data.len() as u64));
    Ok((data, key))
}

fn read_up_to(from: impl Read, len: u64) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    usize::try_from(len)
        .ok()
        .and_then(|len| data.try_reserve_exact(len).ok())
        .ok_or_else(|| io::Error::from(io::ErrorKind::OutOfMemory))?;
    from.take(len).read_to_end(&mut data)?;
    Ok(data)
}

pub(crate) fn content_sum(bytes: &[u8]) -> [u8; 16] {
    beadroll_core::projection::sum(bytes)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unreadable {
    Missing,
    Other(String),
}

pub fn read_json_text(path: &Path) -> Result<Value, Unreadable> {
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(Unreadable::Missing),
        Err(error) => return Err(Unreadable::Other(os_error_str(&error, path))),
    };
    json_text(&data).map_err(Unreadable::Other)
}

pub(crate) fn read_json_keyed<T>(
    path: &Path,
    parse: impl FnOnce(&[u8]) -> Result<T, String>,
) -> (Result<T, Unreadable>, Option<FileKey>) {
    match read_keyed(path) {
        Ok((data, key)) => {
            let read = match std::str::from_utf8(&data) {
                Ok(_) => parse(&data),
                Err(error) => Err(utf8_error(&data, &error)),
            };
            (read.map_err(Unreadable::Other), key)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => (Err(Unreadable::Missing), None),
        Err(error) => (Err(Unreadable::Other(os_error_str(&error, path))), None),
    }
}

pub fn json_text(data: &[u8]) -> Result<Value, String> {
    if let Err(error) = std::str::from_utf8(data) {
        return Err(utf8_error(data, &error));
    }
    json::parse(data)
        .map(|parsed| parsed.value)
        .map_err(|error| error.to_string())
}

pub fn os_error_str(error: &io::Error, path: &Path) -> String {
    format!("{}: {}", beadroll_git::strerror(error), path.display())
}

pub fn utf8_error(data: &[u8], error: &std::str::Utf8Error) -> String {
    let start = error.valid_up_to();
    let (end, reason) = match error.error_len() {
        None => (data.len(), "unexpected end of data"),
        Some(len) => {
            let first = data.get(start).copied().unwrap_or_default();
            let starts = matches!(first, 0xC2..=0xF4);
            let reason = if starts {
                "invalid continuation byte"
            } else {
                "invalid start byte"
            };
            (start + len, reason)
        }
    };
    if end - start == 1 {
        let byte = data.get(start).copied().unwrap_or_default();
        format!("'utf-8' codec can't decode byte 0x{byte:02x} in position {start}: {reason}")
    } else {
        format!(
            "'utf-8' codec can't decode bytes in position {start}-{}: {reason}",
            end - 1
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unreadable_files_error_names_its_path_after_the_strerror() {
        let error = io::Error::from_raw_os_error(rustix::io::Errno::ACCESS.raw_os_error());
        assert_eq!(
            os_error_str(&error, Path::new("/s/claims/x.json")),
            "Permission denied: /s/claims/x.json"
        );
    }

    #[test]
    fn a_listing_is_in_the_order_of_its_names() {
        let dir = tempfile::tempdir().unwrap();
        let names: [&[u8]; 9] = [
            b"a",
            b"a.json",
            b"a-b",
            b"a.b.json",
            b"B",
            b"a0",
            b".hidden",
            b"\xff",
            b"a\x01",
        ];
        let mut sorted: Vec<&[u8]> = Vec::new();
        for name in names {
            match std::fs::write(dir.path().join(OsStr::from_bytes(name)), b"") {
                Ok(()) => sorted.push(name),
                Err(error)
                    if error.raw_os_error() == Some(rustix::io::Errno::ILSEQ.raw_os_error())
                        && std::str::from_utf8(name).is_err() => {}
                Err(error) => panic!("cannot make {name:?}: {error}"),
            }
        }
        sorted.sort();
        let listed = dir_entries(dir.path()).unwrap();
        let listed: Vec<&[u8]> = (listed.iter())
            .map(|path| path.file_name().unwrap().as_bytes())
            .collect();
        assert_eq!(listed, sorted);
        let globbed = glob_ending(dir.path(), "");
        let globbed: Vec<&[u8]> = (globbed.iter())
            .map(|path| path.file_name().unwrap().as_bytes())
            .collect();
        assert_eq!(globbed, sorted);
    }

    #[test]
    fn a_file_read_is_known_by_the_file_its_bytes_came_from() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("attempt.json");
        std::fs::write(&path, b"first\n").unwrap();
        let (data, key) = read_keyed(&path).unwrap();
        let key = key.unwrap();
        assert_eq!(data, b"first\n");
        assert_eq!(Some(key), FileKey::of(&path));
        let other = dir.path().join(".attempt.json.tmp");
        std::fs::write(&other, b"second\n").unwrap();
        std::fs::rename(&other, &path).unwrap();
        let now = FileKey::of(&path).unwrap();
        assert!(!now.same_file(&key), "the replacement is another file");
        assert_eq!(read_keyed(&path).unwrap().1, Some(now));
    }

    #[test]
    fn a_read_with_no_room_for_its_length_is_an_error_not_an_abort() {
        assert_eq!(read_up_to(&b"first\nmore"[..], 6).unwrap(), b"first\n");
        let error = read_up_to(&b"first\n"[..], u64::MAX).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::OutOfMemory);
    }

    #[test]
    fn decode_errors_report_bytes_positions_and_reasons() {
        let message = |data: &[u8]| utf8_error(data, &std::str::from_utf8(data).unwrap_err());
        assert_eq!(
            message(b"ab\xff"),
            "'utf-8' codec can't decode byte 0xff in position 2: invalid start byte"
        );
        assert_eq!(
            message(b"\xe4\x41"),
            "'utf-8' codec can't decode byte 0xe4 in position 0: invalid continuation byte"
        );
        assert_eq!(
            message(b"x\xe4\xb8"),
            "'utf-8' codec can't decode bytes in position 1-2: unexpected end of data"
        );
        assert_eq!(
            message(b"\xe4\xb8\x41"),
            "'utf-8' codec can't decode bytes in position 0-1: invalid continuation byte"
        );
        assert_eq!(
            message(b"\xed\xa0\x80"),
            "'utf-8' codec can't decode byte 0xed in position 0: invalid continuation byte"
        );
    }

    #[test]
    fn atomic_writes_leave_nothing_behind_and_keep_private_modes() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("a/b/file.json");
        write_atomic(&target, b"{}", FileMode::Private, &Failpoints::none()).unwrap();
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(std::fs::read(&target).unwrap(), b"{}");
        let names: Vec<_> = dir_entries(target.parent().unwrap()).unwrap();
        assert_eq!(names, std::slice::from_ref(&target));
        let blocked = dir.path().join("file-not-dir");
        std::fs::write(&blocked, "").unwrap();
        let error = write_atomic(
            &blocked.join("x"),
            b"",
            FileMode::Private,
            &Failpoints::none(),
        )
        .unwrap_err();
        assert_eq!(error.code().as_str(), "IO");
    }

    #[test]
    fn a_file_written_from_parts_is_their_bytes_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("texts");
        let parts: [&[u8]; 3] = [b"head", b"", b"texts\n"];
        write_atomic_parts(&target, &parts, FileMode::Private, &Failpoints::none()).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"headtexts\n");
        let names: Vec<_> = dir_entries(dir.path()).unwrap();
        assert_eq!(names, std::slice::from_ref(&target));
    }

    #[test]
    fn a_cache_is_written_whole_or_not_at_all_and_passes_the_failpoints() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("a/b/projection-texts");
        let parts: [&[u8]; 3] = [b"head", b"", b"texts\n"];
        write_cache_parts(&target, &parts, &Failpoints::none()).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"headtexts\n");
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let spec = "atomic-write:-texts=errno(ENOSPC);atomic-written:-texts@always=sleep(0)";
        let failpoints = Failpoints::from_env(
            Some(OsStr::new(spec)),
            CrashHooks {
                before_push: false,
                after_push: false,
            },
        )
        .unwrap();
        let error = write_cache_parts(&target, &[b"other"], &failpoints).unwrap_err();
        assert_eq!(error.code().as_str(), "IO");
        assert_eq!(failpoints.hits("atomic-write:-texts"), 1);
        assert_eq!(failpoints.hits("atomic-written:-texts"), 0);
        assert_eq!(std::fs::read(&target).unwrap(), b"headtexts\n");
        write_cache_parts(&target, &[b"other"], &failpoints).unwrap();
        assert_eq!(failpoints.hits("atomic-written:-texts"), 1);
        assert_eq!(std::fs::read(&target).unwrap(), b"other");
        let names: Vec<_> = dir_entries(target.parent().unwrap()).unwrap();
        assert_eq!(names, std::slice::from_ref(&target));
    }

    #[test]
    fn suffixes_and_globs_handle_hidden_names() {
        assert!(has_suffix(Path::new("/x/000001.jsonl"), ".jsonl"));
        assert!(!has_suffix(Path::new("/x/.jsonl"), ".jsonl"));
        assert!(has_suffix(Path::new("/x/.b.json"), ".json"));
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.json", ".b.json", "C.JSON", "d.json.tmp", ".json"] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        let found: Vec<String> = glob_ending(dir.path(), ".json")
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(found, [".b.json", ".json", "a.json"]);
    }
}

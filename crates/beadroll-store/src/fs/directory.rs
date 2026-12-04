//! Directory flushes: `fsync(2)` of a file makes its bytes durable, never the entry that names it.
//! A file renamed or linked into place, a segment created and a directory made are each undone by
//! a power loss until the directory that holds them is flushed too, after which the entry stays.
//! Every Format 1 install flushes its directory before the command that made it answers; the
//! disposable caches and the journal memo never do, since a power loss costing them costs a replay.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use beadroll_git::IoError;
use rustix::fs::{Mode, OFlags};

use crate::error::Error;
use crate::failpoint::{Failpoints, Fired};

/// The directory that holds `entry`: `.` for a bare name.
pub(super) fn parent_of(entry: &Path) -> &Path {
    match entry.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// Flushes the directory that holds `entry` (a file installed, a segment created or a directory
/// made), so that a power loss after it leaves `entry` there. The failpoint `dir-flush:<part>`
/// fires first for an entry whose path holds `<part>`, and fails the flush there with
/// `errno(NAME)`. A failure is the IO error naming the directory: `entry` is in place by then and
/// readers may see it, but a power loss may still take it back.
pub(crate) fn flush_parent(entry: &Path, failpoints: &Failpoints) -> Result<(), Error> {
    flush_dir(parent_of(entry), entry, failpoints)
}

/// Flushes `dir`, which `entry` was made in: the entry names the failpoint.
fn flush_dir(dir: &Path, entry: &Path, failpoints: &Failpoints) -> Result<(), Error> {
    if let Some(Fired::Errno(errno)) = failpoints.hit_path("dir-flush", entry) {
        // as the flush it stands in for would fail: naming the directory
        return Err(IoError::at(&io::Error::from_raw_os_error(errno), dir).into());
    }
    let named = |error: rustix::io::Errno| Error::Io(IoError::at(&io::Error::from(error), dir));
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let folder = rustix::fs::open(dir, flags, Mode::empty()).map_err(named)?;
    match rustix::fs::fsync(&folder) {
        // EINVAL: a file system that cannot flush a directory keeps its entries as it keeps them,
        // and failing every write there would leave bead unusable on it (PostgreSQL's
        // `fsync_fname` makes the same exception)
        Ok(()) | Err(rustix::io::Errno::INVAL) => Ok(()),
        Err(error) => Err(named(error)),
    }
}

/// Directories that gained or replaced an entry not yet flushed into them, each flushed once
/// however many entries it gained: a merge installs each file it brings in into one of a few
/// directories, and flushes them at its end rather than once a file, which on a first sync of a
/// thousand attempt files is a thousand flushes of one directory. Dropped without
/// [`Unflushed::flush`] (the merge failed), the entries are left as a crash before the flush
/// would leave them: in place, but undone by a power loss, and fetched again by the next sync.
#[derive(Debug, Default)]
pub struct Unflushed {
    /// Each directory, with the first entry it gained since, which names its flush's failpoint.
    dirs: BTreeMap<PathBuf, PathBuf>,
}

impl Unflushed {
    /// None yet.
    pub fn new() -> Unflushed {
        Unflushed::default()
    }

    /// Keeps that the directory holding `entry`, just installed, is to be flushed.
    pub(crate) fn note(&mut self, entry: &Path) {
        let dir = parent_of(entry);
        if !self.dirs.contains_key(dir) {
            self.dirs.insert(dir.to_owned(), entry.to_owned());
        }
    }

    /// Flushes each directory kept, in name order, as [`flush_parent`] flushes one: the failpoint
    /// `dir-flush:<part>` fires once a directory, for the first entry it gained. Stops at the
    /// first directory that cannot be flushed, with the IO error naming it.
    pub fn flush(self, failpoints: &Failpoints) -> Result<(), Error> {
        for (dir, entry) in &self.dirs {
            flush_dir(dir, entry, failpoints)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::sync::Arc;

    use beadroll_core::json::{Object, Value};

    use super::*;
    use crate::fs::{
        FileMode, dir_entries, prepare_atomic, private_dirs, write_atomic, write_atomic_keyed,
        write_atomic_unflushed, write_cache_parts, write_cache_whole,
    };
    use crate::{CrashHooks, Settings, Workspace, append_events, ensure_replica_id, layout};

    fn failpoints(spec: &str) -> Failpoints {
        Failpoints::from_env(Some(OsStr::new(spec)), CrashHooks::default()).unwrap()
    }

    /// The error a flush of `dir` failing with EIO is.
    fn eio_at(dir: &Path) -> Error {
        let eio = io::Error::from_raw_os_error(rustix::io::Errno::IO.raw_os_error());
        Error::Io(IoError::at(&eio, dir))
    }

    /// A durable write flushes its directory once its file is renamed into place, whichever way it
    /// is written; a flush that fails leaves the new file there, nothing beside it, as the IO error
    /// naming the directory; and a write that fails before its rename flushes nothing.
    #[test]
    fn a_durable_write_flushes_its_directory_after_its_rename() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("meta.json");
        std::fs::write(&target, b"old").unwrap();
        let faults =
            failpoints("atomic-written:meta.json@always=sleep(0);dir-flush:meta.json=errno(EIO)");
        let error = write_atomic(&target, b"new", FileMode::Private, &faults).unwrap_err();
        assert_eq!(error, eio_at(dir.path()));
        assert_eq!(faults.hits("atomic-written:meta.json"), 1);
        assert_eq!(faults.hits("dir-flush:meta.json"), 1);
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"new",
            "renamed before the flush"
        );
        assert_eq!(
            dir_entries(dir.path()).unwrap(),
            std::slice::from_ref(&target)
        );
        let faults =
            failpoints("atomic-write:meta.json=errno(ENOSPC);dir-flush:meta.json@always=sleep(0)");
        write_atomic(&target, b"refused", FileMode::Private, &faults).unwrap_err();
        assert_eq!(faults.hits("dir-flush:meta.json"), 0, "no rename, no flush");
        write_atomic(&target, b"written", FileMode::Private, &faults).unwrap();
        write_atomic_keyed(&target, b"keyed", &faults).unwrap();
        prepare_atomic(&target, b"prepared", &faults)
            .unwrap()
            .install(&faults)
            .unwrap();
        assert_eq!(faults.hits("dir-flush:meta.json"), 3);
        assert_eq!(std::fs::read(&target).unwrap(), b"prepared");
    }

    /// The caches never flush their directory, nor their file; the journal memo flushes its file,
    /// so that it is never torn, but not its directory.
    #[test]
    fn caches_and_the_journal_memo_never_flush_their_directory() {
        let dir = tempfile::tempdir().unwrap();
        let faults =
            failpoints("dir-flush:cache@always=errno(EIO);atomic-flushed:cache@always=sleep(0)");
        write_cache_parts(&dir.path().join("cache-projection"), &[b"p"], &faults).unwrap();
        assert_eq!(faults.hits("atomic-flushed:cache"), 0);
        write_cache_whole(&dir.path().join("cache-journal-memo"), b"m", &faults).unwrap();
        assert_eq!(
            faults.hits("atomic-flushed:cache"),
            1,
            "the memo's file is flushed"
        );
        assert_eq!(faults.hits("dir-flush:cache"), 0);
    }

    /// The store of a workspace whose home is `home`, under the failpoints `spec`.
    fn workspace(home: &Path, spec: &str) -> Workspace {
        let settings = Arc::new(Settings::at_home(home, Some(spec)));
        Workspace::new(settings, "store", None, None, Object::new()).unwrap()
    }

    /// An append that begins a segment flushes the journal's directory once the segment holds its
    /// lines, and one that adds to a segment it did not begin flushes nothing; a flush that fails
    /// is the IO error naming the journal's directory, the lines written.
    #[test]
    fn an_append_that_begins_a_segment_flushes_its_directory() {
        let home = tempfile::tempdir().unwrap();
        let event = |n: i64| {
            let mut event = Object::new();
            event.insert("v".into(), Value::from(1));
            event.insert("n".into(), Value::from(n));
            Value::from(event)
        };
        let ws = workspace(home.path(), "dir-flush:.jsonl@always=sleep(0)");
        append_events(&ws, "0000ab01", [event(1)]).unwrap();
        assert_eq!(ws.settings.failpoints.hits("dir-flush:.jsonl"), 1);
        append_events(&ws, "0000ab01", [event(2)]).unwrap();
        assert_eq!(ws.settings.failpoints.hits("dir-flush:.jsonl"), 1);
        let ws = workspace(home.path(), "dir-flush:0000cd02/000001.jsonl=errno(EIO)");
        let error = append_events(&ws, "0000cd02", [event(3)]).unwrap_err();
        let journal = ws.events_dir.join("0000cd02");
        assert_eq!(error, eio_at(&journal));
        let segment = std::fs::read(journal.join("000001.jsonl")).unwrap();
        assert_eq!(segment, b"{\"v\":1,\"n\":3}\n");
    }

    /// A machine's identity is flushed into `BEAD_HOME` once linked, before any event can carry
    /// it; a flush that fails is the IO error naming `BEAD_HOME`, the identity in place.
    #[test]
    fn a_minted_identity_is_flushed_into_its_home() {
        let home = tempfile::tempdir().unwrap();
        let settings = Settings::at_home(home.path(), Some("dir-flush:replica.json=errno(EIO)"));
        let error = ensure_replica_id(&settings).unwrap_err();
        assert_eq!(error, eio_at(home.path()));
        assert_eq!(settings.failpoints.hits("dir-flush:replica.json"), 1);
        let identity = home.path().join(layout::REPLICA);
        assert_eq!(dir_entries(home.path()).unwrap(), [identity]);
        assert_eq!(ensure_replica_id(&settings).unwrap().len(), 8);
    }

    /// A flush that fails is the IO error naming the directory flushed, never the entry, with the
    /// strerror of the error number it failed with.
    #[test]
    fn a_failed_directory_flush_names_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("replica.json");
        let faults = failpoints("dir-flush:replica.json=errno(EIO)");
        let error = flush_parent(&entry, &faults).unwrap_err();
        let eio = io::Error::from_raw_os_error(rustix::io::Errno::IO.raw_os_error());
        assert_eq!(error, Error::Io(IoError::at(&eio, dir.path())));
        assert_eq!(faults.hits("dir-flush:replica.json"), 1);
        // a directory that is not there is the same error, of the open
        let gone = dir.path().join("gone/replica.json");
        let error = flush_parent(&gone, &Failpoints::none()).unwrap_err();
        assert_eq!(error.code().as_str(), "IO");
        assert!(error.to_string().ends_with("/gone"), "{error}");
        flush_parent(&entry, &Failpoints::none()).unwrap();
    }

    /// Each directory made is flushed into the one above it, the first made into one that was
    /// there; a directory already there is not flushed again.
    #[test]
    fn each_directory_made_is_flushed_into_its_parent() {
        let dir = tempfile::tempdir().unwrap();
        let deep = dir.path().join("store/events/0000ab01");
        let faults = failpoints("dir-flush:store@always=sleep(0)");
        private_dirs(&deep, &faults).unwrap();
        assert!(deep.is_dir());
        assert_eq!(faults.hits("dir-flush:store"), 3);
        private_dirs(&deep, &faults).unwrap();
        assert_eq!(
            faults.hits("dir-flush:store"),
            3,
            "nothing made, nothing flushed"
        );
        // the second directory's flush fails: the first stays made, the error names its parent
        let faults = failpoints("dir-flush:fresh@nth(2)=errno(EIO)");
        let error = private_dirs(&dir.path().join("fresh/claims"), &faults).unwrap_err();
        assert!(error.to_string().ends_with("/fresh"), "{error}");
        assert!(dir.path().join("fresh/claims").is_dir());
    }

    /// A batch flushes each directory once, however many files were installed in it, and none
    /// before it is told to; files written one by one flush theirs each time.
    #[test]
    fn a_batch_flushes_each_directory_once() {
        let dir = tempfile::tempdir().unwrap();
        let faults = failpoints("dir-flush:events/@always=sleep(0)");
        let mut unflushed = Unflushed::new();
        for name in [
            "a/000001.jsonl",
            "a/000002.jsonl",
            "a/claims/x.json",
            "b/000001.jsonl",
        ] {
            let path = dir.path().join("events").join(name);
            private_dirs(path.parent().unwrap(), &Failpoints::none()).unwrap();
            write_atomic_unflushed(&path, b"{}\n", &mut unflushed, &faults).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), b"{}\n");
        }
        assert_eq!(faults.hits("dir-flush:events/"), 0, "nothing flushed yet");
        unflushed.flush(&faults).unwrap();
        assert_eq!(faults.hits("dir-flush:events/"), 3, "a/, a/claims/ and b/");
        let path = dir.path().join("events/a/000003.jsonl");
        write_atomic(&path, b"", FileMode::Private, &faults).unwrap();
        assert_eq!(faults.hits("dir-flush:events/"), 4);
    }
}

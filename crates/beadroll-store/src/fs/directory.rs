//! Directory flushes: `fsync(2)` of a file makes its bytes durable, never the entry that names it.
//! A file renamed or linked into place, a segment created and a directory made are each undone by
//! a power loss until the directory that holds them is flushed too, after which the entry stays as
//! far as `fsync(2)` reaches: on macOS it hands the data to the drive, whose cache a power loss may
//! still empty (bead never pays for `F_FULLFSYNC`; the remote is the durable copy). Every Format 1
//! install flushes its directory before the command that made it answers; the disposable caches
//! and the journal memo never do, since a power loss costing them costs a replay.
//!
//! A flush that fails, or a process that dies before it, leaves an entry in place that a power
//! loss may still undo, and a later process finding it there cannot tell. A journal's segment is
//! therefore flushed before its first record, so that the next append, finding it empty, flushes
//! again; a journal's first segment flushes every directory up to `BEAD_HOME`, which also holds the
//! machine's identity, so that no record lands in a directory, or under an identity, a power loss
//! could take back. What remains is what the remote holds: an ownership attempt is published as
//! soon as it is flushed, and a merge's copies are fetched again by the next sync.

use std::collections::BTreeMap;
use std::fs::DirBuilder;
use std::io;
use std::os::unix::fs::DirBuilderExt as _;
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
pub fn flush_parent(entry: &Path, failpoints: &Failpoints) -> Result<(), Error> {
    flush_dir(parent_of(entry), entry, failpoints)
}

/// Flushes the directory that holds `entry`, then each directory above it up to and including
/// `top`, each as [`flush_parent`] flushes one and named by the entry it holds (the failpoint
/// `dir-flush:<part>`): a journal's first segment makes its machine's directory, the events
/// directory, the workspace's and `BEAD_HOME`, which holds the identity, durable before its first
/// record, whoever made them. An `entry` outside `top` flushes its own directory alone.
pub(crate) fn flush_up_to(entry: &Path, top: &Path, failpoints: &Failpoints) -> Result<(), Error> {
    let mut at = entry;
    loop {
        flush_parent(at, failpoints)?;
        let dir = parent_of(at);
        if dir == top || !dir.starts_with(top) || dir == at {
            return Ok(());
        }
        at = dir;
    }
}

/// `path` and any missing parents made with `mode` (less the umask, as `mkdir` gives it), each
/// flushed into the directory above it so that a power loss does not take it back with the files
/// later installed in it ([`flush_parent`], the failpoint `dir-flush:<part>` naming the directory
/// made). A race loser is fine and flushes the winner's directory too; a file in the way is an
/// error.
pub(super) fn made_dirs(path: &Path, mode: u32, failpoints: &Failpoints) -> Result<(), Error> {
    let mut missing = Vec::new();
    let mut at = path;
    while !at.is_dir() {
        let Some(parent) = at.parent().filter(|p| *p != at) else {
            break;
        };
        missing.push(at);
        at = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
    }
    for folder in missing.into_iter().rev() {
        if let Err(error) = DirBuilder::new().mode(mode).create(folder)
            && !(error.kind() == io::ErrorKind::AlreadyExists && folder.is_dir())
        {
            return Err(IoError::at(&error, folder).into());
        }
        flush_parent(folder, failpoints)?;
    }
    Ok(())
}

/// Flushes `dir`, which `entry` was made in: the entry names the failpoint.
fn flush_dir(dir: &Path, entry: &Path, failpoints: &Failpoints) -> Result<(), Error> {
    if let Some(Fired::Errno(errno)) = failpoints.hit_path("dir-flush", entry) {
        // as the flush it stands in for would fail: naming the directory
        return Err(IoError::at(&io::Error::from_raw_os_error(errno), dir).into());
    }
    let named = |error: rustix::io::Errno| Error::Io(IoError::at(&io::Error::from(error), dir));
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let folder = match rustix::fs::open(dir, flags, Mode::empty()) {
        Ok(folder) => folder,
        // EACCES: a directory its user may write in but not read, such as an export's drop box,
        // cannot be opened to be flushed, and the file is in it already. Store directories are
        // the user's own and 0700, so this is never one of them (PostgreSQL's `fsync_fname`
        // passes over it too).
        Err(rustix::io::Errno::ACCESS) => return Ok(()),
        Err(error) => return Err(named(error)),
    };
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
    use std::os::unix::fs::PermissionsExt as _;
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

    /// One event, numbered `n`.
    fn event(n: i64) -> Value {
        let mut event = Object::new();
        event.insert("v".into(), Value::from(1));
        event.insert("n".into(), Value::from(n));
        Value::from(event)
    }

    /// An append that begins a segment flushes the journal's directory before writing to it, and
    /// one that adds to a segment it did not begin flushes nothing. A flush that fails is the IO
    /// error naming the journal's directory, and leaves the segment empty, so that the next append
    /// begins it again and flushes again rather than adding to a name never flushed.
    #[test]
    fn a_segment_is_flushed_into_its_directory_before_its_first_record() {
        let home = tempfile::tempdir().unwrap();
        let mut settings = Settings::at_home(home.path(), Some("dir-flush:.jsonl@always=sleep(0)"));
        settings.rotate_bytes = 1;
        let ws = Workspace::new(Arc::new(settings), "store", None, None, Object::new()).unwrap();
        append_events(&ws, "0000ab01", [event(1)]).unwrap();
        assert_eq!(ws.settings.failpoints.hits("dir-flush:.jsonl"), 1);
        // a segment begun by rotation, past one byte
        append_events(&ws, "0000ab01", [event(2)]).unwrap();
        assert_eq!(ws.settings.failpoints.hits("dir-flush:.jsonl"), 2);
        let ws = workspace(home.path(), "dir-flush:.jsonl@always=sleep(0)");
        append_events(&ws, "0000ab01", [event(3)]).unwrap();
        assert_eq!(
            ws.settings.failpoints.hits("dir-flush:.jsonl"),
            0,
            "added to"
        );

        let ws = workspace(
            home.path(),
            "dir-flush:0000cd02/000001.jsonl@always=errno(EIO)",
        );
        let journal = ws.events_dir.join("0000cd02");
        for _ in 0..2 {
            let error = append_events(&ws, "0000cd02", [event(4)]).unwrap_err();
            assert_eq!(error, eio_at(&journal));
            assert_eq!(std::fs::read(journal.join("000001.jsonl")).unwrap(), b"");
        }
        let ws = workspace(home.path(), "dir-flush:0000cd02/000001.jsonl=sleep(0)");
        append_events(&ws, "0000cd02", [event(4)]).unwrap();
        assert_eq!(
            ws.settings
                .failpoints
                .hits("dir-flush:0000cd02/000001.jsonl"),
            1
        );
        let segment = std::fs::read(journal.join("000001.jsonl")).unwrap();
        assert_eq!(segment, b"{\"v\":1,\"n\":4}\n");
    }

    /// A journal's first segment flushes its directory, the events directory, the workspace's and
    /// `BEAD_HOME` before its first record, whoever made them: an identity found there before its
    /// maker flushed it, or after that flush failed, and directories a process made and died
    /// before flushing, are flushed before any record carries the identity or lands beneath them.
    #[test]
    fn a_journals_first_segment_flushes_every_directory_up_to_its_home() {
        let home = tempfile::tempdir().unwrap();
        let settings = Settings::at_home(home.path(), Some("dir-flush:replica.json=errno(EIO)"));
        ensure_replica_id(&settings).unwrap_err();
        let id = ensure_replica_id(&settings).unwrap();
        assert_eq!(
            settings.failpoints.hits("dir-flush:replica.json"),
            1,
            "found there, not flushed"
        );
        let ws = workspace(home.path(), "dir-flush:store@always=sleep(0)");
        // made, as by a process that died before flushing them
        std::fs::create_dir_all(ws.events_dir.join(&id)).unwrap();
        append_events(&ws, &id, [event(1)]).unwrap();
        assert_eq!(
            ws.settings.failpoints.hits("dir-flush:store"),
            4,
            "the journal's, the events', the workspace's and BEAD_HOME"
        );
        append_events(&ws, &id, [event(2)]).unwrap();
        assert_eq!(ws.settings.failpoints.hits("dir-flush:store"), 4);

        let ws = workspace(home.path(), "dir-flush:store@nth(4)=errno(EIO)");
        std::fs::create_dir_all(ws.events_dir.join("0000ef03")).unwrap();
        let error = append_events(&ws, "0000ef03", [event(3)]).unwrap_err();
        assert_eq!(error, eio_at(home.path()));
        let segment = ws.events_dir.join("0000ef03/000001.jsonl");
        assert_eq!(std::fs::read(segment).unwrap(), b"", "nothing written");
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

    /// A checkout's file has the directories it needs made as `mkdir -p` makes them, under the
    /// caller's umask, each flushed into the one above it before the file is flushed into its own.
    #[test]
    fn a_checkout_file_flushes_each_directory_made_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("checkout-made/deeper/out.jsonl");
        let faults = failpoints("dir-flush:checkout-made@always=sleep(0)");
        write_atomic(&target, b"x\n", FileMode::Checkout, &faults).unwrap();
        assert_eq!(
            faults.hits("dir-flush:checkout-made"),
            3,
            "checkout-made, deeper and the file"
        );
        let made = dir.path().join("made/by/mkdir");
        std::fs::create_dir_all(&made).unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode(&dir.path().join("checkout-made/deeper")), mode(&made));
        let deeper = dir.path().join("checkout-made/deeper");
        let faults = failpoints("dir-flush:checkout-made/deeper/again=errno(EIO)");
        let again = deeper.join("again/out.jsonl");
        let error = write_atomic(&again, b"", FileMode::Checkout, &faults).unwrap_err();
        assert_eq!(
            error,
            eio_at(&deeper),
            "`again` flushed into `deeper` once made"
        );
        assert!(deeper.join("again").is_dir());
    }

    /// A file written into a directory its user may write in but not read, which cannot be opened
    /// to be flushed, is written all the same, the flush passed over.
    #[test]
    fn a_directory_that_cannot_be_read_is_written_into_unflushed() {
        let dir = tempfile::tempdir().unwrap();
        let drop_box = dir.path().join("drop-box");
        std::fs::create_dir(&drop_box).unwrap();
        std::fs::set_permissions(&drop_box, std::fs::Permissions::from_mode(0o300)).unwrap();
        let target = drop_box.join("out.jsonl");
        let written = write_atomic(&target, b"x\n", FileMode::Checkout, &Failpoints::none());
        let flushed = flush_parent(&target, &Failpoints::none());
        std::fs::set_permissions(&drop_box, std::fs::Permissions::from_mode(0o700)).unwrap();
        written.unwrap();
        flushed.unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"x\n");
    }
}

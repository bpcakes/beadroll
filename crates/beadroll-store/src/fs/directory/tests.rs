use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;

use beadroll_core::json::{Object, Value};

use super::*;
use crate::failpoint::CrashHooks;
use crate::fs::{
    FileMode, dir_entries, prepare_atomic, private_dirs, write_atomic, write_atomic_keyed,
    write_atomic_unflushed, write_cache_parts, write_cache_whole,
};
use crate::{Settings, Workspace, append_events, ensure_replica_id, layout, write_attempt_file};
use beadroll_test_support::events::writer_id;

fn failpoints(spec: &str) -> Failpoints {
    Failpoints::from_env(Some(OsStr::new(spec)), CrashHooks::default()).unwrap()
}

fn eio_at(dir: &Path) -> Error {
    let eio = io::Error::from_raw_os_error(rustix::io::Errno::IO.raw_os_error());
    Error::Io(IoError::at(&eio, dir))
}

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

fn workspace(home: &Path, spec: &str) -> Workspace {
    let settings = Arc::new(Settings::at_home(home, Some(spec)));
    Workspace::new(
        settings,
        "store",
        None,
        None,
        crate::Configuration::default(),
    )
    .unwrap()
}

fn event(n: i64) -> Value {
    let mut event = Object::new();
    event.insert("v".into(), Value::from(1));
    event.insert("n".into(), Value::from(n));
    Value::from(event)
}

#[test]
fn a_segment_is_flushed_into_its_directory_before_its_first_record() {
    let home = tempfile::tempdir().unwrap();
    let mut settings = Settings::at_home(home.path(), Some("dir-flush:.jsonl@always=sleep(0)"));
    settings.rotate_bytes = 1;
    let ws = Workspace::new(
        Arc::new(settings),
        "store",
        None,
        None,
        crate::Configuration::default(),
    )
    .unwrap();
    append_events(&ws, writer_id("0000ab01"), [event(1)]).unwrap();
    assert_eq!(ws.settings.failpoints.hits("dir-flush:.jsonl"), 1);
    append_events(&ws, writer_id("0000ab01"), [event(2)]).unwrap();
    assert_eq!(ws.settings.failpoints.hits("dir-flush:.jsonl"), 2);
    let ws = workspace(home.path(), "dir-flush:.jsonl@always=sleep(0)");
    append_events(&ws, writer_id("0000ab01"), [event(3)]).unwrap();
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
        let error = append_events(&ws, writer_id("0000cd02"), [event(4)]).unwrap_err();
        assert_eq!(error, eio_at(&journal));
        assert_eq!(std::fs::read(journal.join("000001.jsonl")).unwrap(), b"");
    }
    let ws = workspace(home.path(), "dir-flush:0000cd02/000001.jsonl=sleep(0)");
    append_events(&ws, writer_id("0000cd02"), [event(4)]).unwrap();
    assert_eq!(
        ws.settings
            .failpoints
            .hits("dir-flush:0000cd02/000001.jsonl"),
        1
    );
    let segment = std::fs::read(journal.join("000001.jsonl")).unwrap();
    assert_eq!(segment, b"{\"v\":1,\"n\":4}\n");
}

fn beneath(home: &Path) -> String {
    home.file_name().unwrap().to_str().unwrap().to_owned()
}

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
    let part = format!("dir-flush:{}", beneath(home.path()));
    let ws = workspace(home.path(), &format!("{part}@always=sleep(0)"));
    std::fs::create_dir_all(ws.events_dir.join(id.as_str())).unwrap();
    append_events(&ws, id, [event(1)]).unwrap();
    assert_eq!(
        ws.settings.failpoints.hits(&part),
        5,
        "the journal's, the events', the workspace's, BEAD_HOME and the one holding it"
    );
    append_events(&ws, id, [event(2)]).unwrap();
    assert_eq!(ws.settings.failpoints.hits(&part), 5);

    for (nth, dir) in [(4, home.path()), (5, home.path().parent().unwrap())] {
        let ws = workspace(home.path(), &format!("{part}@nth({nth})=errno(EIO)"));
        let machine = format!("0000ef0{nth}");
        std::fs::create_dir_all(ws.events_dir.join(&machine)).unwrap();
        let error = append_events(&ws, writer_id(&machine), [event(3)]).unwrap_err();
        assert_eq!(error, eio_at(dir));
        let segment = ws.events_dir.join(machine).join("000001.jsonl");
        assert_eq!(std::fs::read(segment).unwrap(), b"", "nothing written");
    }
}

#[test]
fn a_machines_first_claim_flushes_every_directory_up_to_its_home() {
    let home = tempfile::tempdir().unwrap();
    let part = format!("dir-flush:{}", beneath(home.path()));
    let ws = workspace(home.path(), &format!("{part}@always=sleep(0)"));
    let claims = ws.events_dir.join("0000ab01").join(layout::CLAIMS);
    std::fs::create_dir_all(&claims).unwrap();
    write_attempt_file(&ws, &claims.join("a.json"), &[event(1)]).unwrap();
    assert_eq!(
        ws.settings.failpoints.hits(&part),
        6,
        "claims/, the machine's, the events', the workspace's, BEAD_HOME and the one holding it"
    );
    write_attempt_file(&ws, &claims.join("b.json"), &[event(2)]).unwrap();
    assert_eq!(ws.settings.failpoints.hits(&part), 7, "claims/ alone");

    let ws = workspace(home.path(), &format!("{part}@nth(4)=errno(EIO)"));
    let claims = ws.events_dir.join("0000cd02").join(layout::CLAIMS);
    std::fs::create_dir_all(&claims).unwrap();
    let error = write_attempt_file(&ws, &claims.join("c.json"), &[event(3)]).unwrap_err();
    assert_eq!(
        error,
        eio_at(home.path()),
        "BEAD_HOME, holding the workspace"
    );
    assert_eq!(
        dir_entries(&claims).unwrap(),
        Vec::<PathBuf>::new(),
        "no claim"
    );
    write_attempt_file(&ws, &claims.join("d.json"), &[event(4)]).unwrap();
    assert_eq!(
        ws.settings.failpoints.hits(&part),
        4 + 6,
        "the whole chain again, then claims/"
    );
}

#[test]
fn a_minted_identity_is_flushed_into_its_home() {
    let home = tempfile::tempdir().unwrap();
    let settings = Settings::at_home(home.path(), Some("dir-flush:replica.json=errno(EIO)"));
    let error = ensure_replica_id(&settings).unwrap_err();
    assert_eq!(error, eio_at(home.path()));
    assert_eq!(settings.failpoints.hits("dir-flush:replica.json"), 1);
    let identity = home.path().join(layout::REPLICA);
    assert_eq!(dir_entries(home.path()).unwrap(), [identity]);
    assert_eq!(ensure_replica_id(&settings).unwrap().as_str().len(), 8);
}

#[test]
fn a_failed_directory_flush_names_the_directory() {
    let dir = tempfile::tempdir().unwrap();
    let entry = dir.path().join("replica.json");
    let faults = failpoints("dir-flush:replica.json=errno(EIO)");
    let error = flush_parent(&entry, &faults).unwrap_err();
    let eio = io::Error::from_raw_os_error(rustix::io::Errno::IO.raw_os_error());
    assert_eq!(error, Error::Io(IoError::at(&eio, dir.path())));
    assert_eq!(faults.hits("dir-flush:replica.json"), 1);
    let gone = dir.path().join("gone/replica.json");
    let error = flush_parent(&gone, &Failpoints::none()).unwrap_err();
    assert_eq!(error.code().as_str(), "IO");
    assert!(error.to_string().ends_with("/gone"), "{error}");
    flush_parent(&entry, &Failpoints::none()).unwrap();
}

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
    let faults = failpoints("dir-flush:fresh@nth(2)=errno(EIO)");
    let error = private_dirs(&dir.path().join("fresh/claims"), &faults).unwrap_err();
    assert!(error.to_string().ends_with("/fresh"), "{error}");
    assert!(dir.path().join("fresh").is_dir());
    assert!(!dir.path().join("fresh/claims").exists());
    private_dirs(&dir.path().join("fresh/claims"), &faults).unwrap();
    assert_eq!(faults.hits("dir-flush:fresh"), 3, "made and flushed anew");
    assert!(dir.path().join("fresh/claims").is_dir());
}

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
    assert!(
        !deeper.join("again").exists(),
        "removed again, to be made anew"
    );
}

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

#[test]
fn parent_of_uses_the_current_directory_only_for_relative_names() {
    assert_eq!(parent_of(Path::new("projection")), Path::new("."));
    assert_eq!(parent_of(Path::new("./projection")), Path::new("."));
    assert_eq!(parent_of(Path::new("a/b")), Path::new("a"));
    assert_eq!(parent_of(Path::new("/a")), Path::new("/"));
    assert_eq!(parent_of(Path::new("/")), Path::new("/"));
}

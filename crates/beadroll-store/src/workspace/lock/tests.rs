use std::fs::File;
use std::sync::Arc;

use crate::settings::Settings;
use crate::workspace::Workspace;
use crate::{Configuration, claim_files, claim_keys, layout};

#[test]
fn a_dropped_guard_unlocks_though_a_copy_of_its_file_is_still_open() {
    let home = tempfile::tempdir().unwrap();
    let settings = Arc::new(Settings::at_home(home.path(), None));
    let ws = Workspace::new(settings, "store", None, None, Configuration::default()).unwrap();
    let guard = ws.lock().unwrap();
    let copy = guard._file.try_clone().unwrap();
    drop(guard);
    let probe = File::options()
        .read(true)
        .write(true)
        .open(ws.dir.join(layout::LOCK))
        .unwrap();
    probe
        .try_lock()
        .expect("unlocked though a copy of the guard's file is open");
    drop(copy);
}

#[test]
fn reentrant_lock_fails_immediately_while_a_guard_is_live() {
    let home = tempfile::tempdir().unwrap();
    let settings = Arc::new(Settings::at_home(home.path(), None));
    let ws = Workspace::new(settings, "store", None, None, Configuration::default()).unwrap();
    let guard = ws.lock().unwrap();
    let error = ws.lock().unwrap_err();
    assert_eq!(error.code(), beadroll_core::code::Code::Io);
    assert!(ws.holding(), "live WorkspaceLock remains locked");
    assert_eq!(ws.lock().unwrap_err().code(), beadroll_core::code::Code::Io);
    drop(guard);
    assert!(!ws.holding());
    let _again = ws.lock().unwrap();
}

#[test]
fn entering_and_leaving_a_lock_always_resets_stale_claim_identities() {
    let home = tempfile::tempdir().unwrap();
    let settings = Arc::new(Settings::at_home(home.path(), None));
    let ws = Workspace::new(settings, "store", None, None, Configuration::default()).unwrap();
    let claims = ws.events_dir.join("0000aa01/claims");
    std::fs::create_dir_all(&claims).unwrap();
    std::fs::write(claims.join("1.json"), b"{}\n").unwrap();

    let _ = claim_files(&ws).unwrap();
    assert_eq!(ws.claims.borrow().listed(), 1);

    let guard = ws.lock().unwrap();
    assert_eq!(ws.claims.borrow().listed(), 0);
    assert_eq!(ws.claims.borrow().identities(), 0);

    let listed = claim_files(&ws).unwrap();
    let _ = claim_keys(&ws, &listed);
    assert_eq!(ws.claims.borrow().listed(), 1);
    assert_eq!(ws.claims.borrow().identities(), 1);
    drop(guard);
    assert_eq!(ws.claims.borrow().listed(), 0);
    assert_eq!(ws.claims.borrow().identities(), 0);

    let _ = claim_files(&ws).unwrap();
    assert_eq!(ws.claims.borrow().listed(), 1);

    let guard = ws.lock().unwrap();
    assert_eq!(ws.claims.borrow().listed(), 0);
    assert_eq!(ws.claims.borrow().identities(), 0);
    drop(guard);
}

//! The store lock is let go of when its guard drops, whatever else still holds its open file.

use std::fs::File;
use std::sync::Arc;

use beadroll_core::json::Object;

use crate::settings::Settings;
use crate::workspace::{LockState, Workspace};
use crate::{claim_files, claim_keys, layout};

/// A guard dropped while another descriptor of its open file is still open, as a child that
/// another thread is starting holds one until its exec closes it, leaves the store unlocked at
/// once (roll-x9x5). Let go of by the close alone, a lock taken with `flock` lasts until that
/// descriptor closes too, and the next locker finds it held.
#[test]
fn a_dropped_guard_unlocks_though_a_copy_of_its_file_is_still_open() {
    let home = tempfile::tempdir().unwrap();
    let settings = Arc::new(Settings::at_home(home.path(), None));
    let ws = Workspace::new(settings, "store", None, None, Object::new()).unwrap();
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

/// Reentering `Workspace::lock()` on the same workspace fails immediately with `IO` instead of
/// deadlocking on a second POSIX `flock` descriptor, and `set_holding(Unlocked)` cannot clear an
/// active guard's phase.
#[test]
fn reentrant_lock_fails_immediately_and_set_holding_cannot_drop_a_live_guard() {
    let home = tempfile::tempdir().unwrap();
    let settings = Arc::new(Settings::at_home(home.path(), None));
    let ws = Workspace::new(settings, "store", None, None, Object::new()).unwrap();
    let guard = ws.lock().unwrap();
    let error = ws.lock().unwrap_err();
    assert_eq!(error.code(), beadroll_core::code::Code::Io);
    ws.set_holding(LockState::Unlocked);
    assert!(ws.holding(), "live WorkspaceLock remains locked");
    assert_eq!(ws.lock().unwrap_err().code(), beadroll_core::code::Code::Io);
    drop(guard);
    assert!(!ws.holding());
    let _again = ws.lock().unwrap();
}

/// Acquiring `Workspace::lock()` or entering `set_holding(Locked)` always starts a fresh claim
/// cache phase, even if a previous `set_holding(Locked)` was never paired with `Unlocked`.
#[test]
fn entering_a_locked_phase_always_resets_stale_claim_identities() {
    let home = tempfile::tempdir().unwrap();
    let settings = Arc::new(Settings::at_home(home.path(), None));
    let ws = Workspace::new(settings, "store", None, None, Object::new()).unwrap();
    let claims = ws.events_dir.join("0000aa01/claims");
    std::fs::create_dir_all(&claims).unwrap();
    std::fs::write(claims.join("1.json"), b"{}\n").unwrap();

    ws.set_holding(LockState::Locked);
    let listed = claim_files(&ws).unwrap();
    let _ = claim_keys(&ws, &listed);
    assert_eq!(ws.claims.borrow().listed(), 1);
    assert_eq!(ws.claims.borrow().identities(), 1);

    // Entering `set_holding(Locked)` again resets the cache rather than keeping stale entries.
    ws.set_holding(LockState::Locked);
    assert_eq!(ws.claims.borrow().listed(), 0);
    assert_eq!(ws.claims.borrow().identities(), 0);

    let listed = claim_files(&ws).unwrap();
    let _ = claim_keys(&ws, &listed);
    assert_eq!(ws.claims.borrow().identities(), 1);

    // Acquiring `Workspace::lock()` after an unmatched `set_holding(Locked)` starts fresh too.
    let guard = ws.lock().unwrap();
    assert_eq!(ws.claims.borrow().listed(), 0);
    assert_eq!(ws.claims.borrow().identities(), 0);
    drop(guard);
}

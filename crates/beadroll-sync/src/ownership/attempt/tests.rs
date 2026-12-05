//! An attempt's files, dropped when no remote took it, and what a claim the remote accepted
//! reports when recording it here fails.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;
use std::sync::Arc;

use beadroll_core::json::Object;
use beadroll_git::IoError;
use beadroll_store::{Settings, sweep_pending};
use beadroll_test_support::events::{Event, id};
use beadroll_test_support::{Sandbox, built_bead};

use super::*;

/// A claim the remote accepted whose recording fails with an operating-system error keeps that
/// error, its number and the path it names, raw bytes and all, under the explanation that the
/// claim stands; any other failure is quoted in it, and both are `IO`.
#[test]
fn an_accepted_claim_whose_recording_fails_keeps_its_os_error() {
    let eio = std::io::Error::from_raw_os_error(5);
    let claims = Path::new(OsStr::from_bytes(b"/store/\xff/events/0000ab01/claims"));
    let source = IoError::at(&eio, claims);
    let failed = Error::Store(beadroll_store::Error::Io(source.clone()));
    let error = accepted_unrecorded(failed);
    assert_eq!(error, Error::io_context(ACCEPTED, source.clone()));
    assert_eq!(error.code(), Code::Io);
    let Error::IoContext { source: kept, .. } = &error else {
        panic!("{error:?}");
    };
    assert_eq!(kept.errno, Some(5));
    assert_eq!(kept.path.as_deref(), Some(claims));
    let shown = error.to_string();
    assert!(shown.starts_with("the remote accepted this"), "{shown}");
    assert!(shown.contains("bead sync"), "{shown}");
    let error = accepted_unrecorded(Error::io_context("context", source));
    assert_eq!(error.code(), Code::Io);
    assert!(
        matches!(
            error,
            Error::IoContext {
                context: ACCEPTED,
                ..
            }
        ),
        "{error:?}"
    );
    let error = accepted_unrecorded(Error::Validation("not this".to_owned()));
    assert_eq!(error.code(), Code::Io);
    assert!(error.to_string().ends_with("(not this)"), "{error}");
}

/// A refused or rejected attempt goes with its receipt first: when that removal fails, the
/// attempt is still there for the next sweep to settle, never a receipt left without it.
#[test]
fn a_refused_attempt_whose_receipt_cannot_be_removed_is_left_for_the_next_sweep() {
    let sandbox = Sandbox::new(built_bead());
    let home = sandbox.root().join("home");
    let vars = BTreeMap::from([(OsString::from("BEAD_HOME"), home.into_os_string())]);
    let root = sandbox.root();
    let settings =
        Settings::from_process(vars, None, root.as_os_str().into(), root.into(), &|_| None)
            .unwrap();
    let ws = Workspace::new(Arc::new(settings), "refused", None, None, Object::new()).unwrap();
    let events = [Event::new(&id(1), "claim").json()];
    let attempt = PendingAttempt::prepare(&ws, &events, "{}", Mode::Online).unwrap();
    let receipt = &attempt.files.receipt;
    // A directory at the receipt path makes `remove_file` fail portably, even as root.
    std::fs::remove_file(receipt).unwrap();
    std::fs::create_dir(receipt).unwrap();

    assert_eq!(attempt.files.drop_pending().unwrap_err().code(), Code::Io);
    let lock = ws.lock().unwrap();
    assert_eq!(sweep_pending(&lock).unwrap(), std::slice::from_ref(&events));

    std::fs::remove_dir(receipt).unwrap();
    attempt.files.drop_pending().unwrap();
    assert!(sweep_pending(&lock).unwrap().is_empty());
}

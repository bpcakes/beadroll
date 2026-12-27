use std::os::unix::fs::symlink;
use std::path::Path;

use beadroll_git::IoError;
use beadroll_store::{
    AttemptPayload, AttemptTarget, Error, Workspace, drop_unlanded, encode_events, load_pending,
    load_pending_files, load_pending_files_into, pending_dir, pending_paths, sweep_pending,
};
use beadroll_test_support::events::{Event, id};

use super::{io_failure, refuses_symlink, workspace};

#[test]
fn checked_attempt_write_rejects_post_check_symlink_swap_and_wrong_workspace() {
    let root = tempfile::tempdir().unwrap();
    let ws = workspace(root.path(), "attempts-a", &[]);
    let other_ws = workspace(root.path(), "attempts-b", &[]);
    let replica = "0000aa01";
    let event = Event::new(&id(1), "claim").replica(replica).json();

    let payload = AttemptPayload::parse(std::slice::from_ref(&event)).unwrap();
    let confirmed = payload.confirmed(&ws);
    assert_eq!(payload.replica().as_str(), replica);
    let wrong_workspace = Error::Validation(format!(
        "{} does not belong to workspace {}",
        confirmed.path().display(),
        other_ws.dir.display()
    ));
    assert_eq!(confirmed.check(&other_ws).unwrap_err(), wrong_workspace);
    let checked = confirmed.check(&ws).unwrap();
    assert_eq!(checked.path(), confirmed.path());
    assert_eq!(
        checked.write(&other_ws, std::slice::from_ref(&event)),
        Err(wrong_workspace)
    );

    let outside_claims = root.path().join("outside-claims");
    std::fs::create_dir(&outside_claims).unwrap();
    let machine_dir = ws.events_dir.join(replica);
    std::fs::create_dir_all(&machine_dir).unwrap();
    symlink(&outside_claims, machine_dir.join("claims")).unwrap();

    refuses_symlink(checked.write(&ws, std::slice::from_ref(&event)));
    assert_eq!(std::fs::read_dir(&outside_claims).unwrap().count(), 0);

    let (pending, _) = payload.pending(&ws);
    let checked_pending = pending.check(&ws).unwrap();
    let outside_pending = root.path().join("outside-pending");
    std::fs::create_dir(&outside_pending).unwrap();
    symlink(&outside_pending, pending_dir(&ws)).unwrap();

    refuses_symlink(checked_pending.write(&ws, &[event]));
    assert_eq!(std::fs::read_dir(&outside_pending).unwrap().count(), 0);
}

#[test]
fn attempt_target_writers_require_canonical_event_ids_while_parser_accepts_legacy_stems() {
    let root = tempfile::tempdir().unwrap();
    let ws = workspace(root.path(), "attempts-ids", &[]);
    let replica = "0000aa01";
    assert!(matches!(
        AttemptPayload::parse(&[]),
        Err(Error::Validation(_))
    ));
    for non_uuid in ["a", "1", "019a-dead"] {
        let event = Event::new(non_uuid, "claim").replica(replica).json();
        assert!(
            matches!(AttemptPayload::parse(&[event]), Err(Error::Validation(_))),
            "{non_uuid}"
        );
        assert!(
            AttemptTarget::parse(
                &ws,
                &ws.events_dir
                    .join(replica)
                    .join("claims")
                    .join(format!("{non_uuid}.json")),
            )
            .is_ok(),
            "{non_uuid}"
        );
        assert!(
            AttemptTarget::parse(&ws, &pending_dir(&ws).join(format!("{non_uuid}.json"))).is_ok(),
            "{non_uuid}"
        );
    }
}

fn pending_workspace(home: &Path) -> Workspace {
    let ws = workspace(home, "store", &[]);
    std::fs::create_dir_all(pending_dir(&ws)).unwrap();
    ws
}

#[test]
fn a_locked_read_skips_an_unreadable_pending_attempt_and_a_sweep_reports_it() {
    let home = tempfile::tempdir().unwrap();
    let ws = pending_workspace(home.path());
    let pending = pending_dir(&ws);
    let unreadable = pending.join(format!("{}.json", id(2)));
    let receipt = unreadable.with_extension("command");
    std::fs::create_dir(&unreadable).unwrap();
    std::fs::write(&receipt, b"{}").unwrap();
    let read_error = std::fs::read(&unreadable).unwrap_err();

    // Sorted reads encounter a valid attempt on either side of the unreadable one.
    let valid = [1, 3].map(|n| vec![Event::new(&id(n), "claim").json()]);
    for events in &valid {
        let (path, _) = pending_paths(&ws, events).unwrap();
        std::fs::write(path, encode_events(events).unwrap()).unwrap();
    }

    let lock = ws.lock().unwrap();
    assert_eq!(load_pending(&ws).unwrap(), valid);
    let expected = Error::Io(IoError::at(&read_error, &unreadable));
    let mut attempts = Vec::new();
    assert_eq!(
        load_pending_files_into(&ws, &mut attempts).unwrap_err(),
        expected
    );
    assert_eq!(attempts, &valid[..1]);
    assert_eq!(sweep_pending(&lock).unwrap_err(), expected);
    assert!(unreadable.is_dir());
    assert_eq!(std::fs::read(receipt).unwrap(), b"{}");
}

#[test]
fn a_damaged_pending_attempt_is_swept_like_any_other_and_loses_its_receipt_first() {
    let home = tempfile::tempdir().unwrap();
    let ws = pending_workspace(home.path());
    let junk = pending_dir(&ws).join("01900000-0000-7000-8000-0000000000aa.json");
    let receipt = junk.with_extension("command");
    std::fs::write(&junk, b"{").unwrap();
    std::fs::create_dir(&receipt).unwrap();
    let lock = ws.lock().unwrap();
    assert!(load_pending(&ws).unwrap().is_empty());
    let snapshot = load_pending_files(&ws).unwrap();
    assert_eq!(snapshot.listed, std::slice::from_ref(&junk));
    assert!(snapshot.attempts.is_empty());
    assert!(junk.exists() && receipt.is_dir());
    assert_eq!(sweep_pending(&lock).unwrap(), std::slice::from_ref(&junk));
    assert!(junk.exists() && receipt.is_dir());
    io_failure(drop_unlanded(&junk));
    assert!(
        junk.exists(),
        "junk attempt must remain if removing its receipt failed"
    );
    std::fs::remove_dir(&receipt).unwrap();
    std::fs::write(&receipt, b"{}").unwrap();
    drop_unlanded(&junk).unwrap();
    assert!(sweep_pending(&lock).unwrap().is_empty());
    assert!(!junk.exists() && !receipt.exists());
}

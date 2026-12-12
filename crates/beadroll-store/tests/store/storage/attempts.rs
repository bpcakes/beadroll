use std::os::unix::fs::symlink;
use std::path::Path;

use beadroll_core::configuration::Configuration;
use beadroll_git::IoError;
use beadroll_store::{
    AttemptTarget, Error, Workspace, encode_events, load_pending, pending_dir, pending_paths,
    sweep_pending,
};
use beadroll_test_support::events::{Event, id};

#[test]
fn checked_attempt_write_rejects_post_check_symlink_swap_and_wrong_workspace() {
    let root = tempfile::tempdir().unwrap();
    let ws = Workspace::new(
        crate::settings(root.path(), &[]),
        "attempts-a",
        None,
        None,
        Configuration::default(),
    )
    .unwrap();
    let other_ws = Workspace::new(
        crate::settings(root.path(), &[]),
        "attempts-b",
        None,
        None,
        Configuration::default(),
    )
    .unwrap();
    let replica = "0000aa01";
    let event = Event::new(&id(1), "claim").replica(replica).json();

    let (confirmed, writer) = AttemptTarget::confirmed(&ws, std::slice::from_ref(&event)).unwrap();
    assert_eq!(writer.as_str(), replica);
    assert!(matches!(
        confirmed.check(&other_ws),
        Err(Error::Validation(_))
    ));
    let checked = confirmed.check(&ws).unwrap();
    assert!(matches!(
        checked.write(&other_ws, std::slice::from_ref(&event)),
        Err(Error::Validation(_))
    ));

    let outside_claims = root.path().join("outside-claims");
    std::fs::create_dir(&outside_claims).unwrap();
    let machine_dir = ws.events_dir.join(replica);
    std::fs::create_dir_all(&machine_dir).unwrap();
    symlink(&outside_claims, machine_dir.join("claims")).unwrap();

    let err = checked
        .write(&ws, std::slice::from_ref(&event))
        .unwrap_err();
    assert_eq!(err.code().as_str(), "IO", "{err}");
    assert!(err.to_string().contains("not symbolic links"), "{err}");
    assert_eq!(std::fs::read_dir(&outside_claims).unwrap().count(), 0);

    let (pending, _) = AttemptTarget::pending(&ws, std::slice::from_ref(&event)).unwrap();
    let checked_pending = pending.check(&ws).unwrap();
    let outside_pending = root.path().join("outside-pending");
    std::fs::create_dir(&outside_pending).unwrap();
    symlink(&outside_pending, pending_dir(&ws)).unwrap();

    let err = checked_pending.write(&ws, &[event]).unwrap_err();
    assert_eq!(err.code().as_str(), "IO", "{err}");
    assert!(err.to_string().contains("not symbolic links"), "{err}");
    assert_eq!(std::fs::read_dir(&outside_pending).unwrap().count(), 0);
}

#[test]
fn attempt_target_writers_require_canonical_event_ids_while_parser_accepts_legacy_stems() {
    let root = tempfile::tempdir().unwrap();
    let ws = Workspace::new(
        crate::settings(root.path(), &[]),
        "attempts-ids",
        None,
        None,
        Configuration::default(),
    )
    .unwrap();
    let replica = "0000aa01";
    for non_uuid in ["a", "1", "019a-dead"] {
        let event = Event::new(non_uuid, "claim").replica(replica).json();
        assert!(
            matches!(
                AttemptTarget::confirmed(&ws, std::slice::from_ref(&event)),
                Err(Error::Validation(_))
            ),
            "{non_uuid}"
        );
        assert!(
            matches!(
                AttemptTarget::pending(&ws, &[event]),
                Err(Error::Validation(_))
            ),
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
    let ws = Workspace::new(
        crate::settings(home, &[]),
        "store",
        None,
        None,
        Configuration::default(),
    )
    .unwrap();
    std::fs::create_dir_all(pending_dir(&ws)).unwrap();
    ws
}

#[test]
fn a_locked_read_skips_an_unreadable_pending_attempt_and_a_sweep_reports_it() {
    let home = tempfile::tempdir().unwrap();
    let ws = pending_workspace(home.path());
    let pending = pending_dir(&ws);
    let unreadable = pending.join(format!("{}.json", id(1)));
    let receipt = unreadable.with_extension("command");
    std::fs::create_dir(&unreadable).unwrap();
    std::fs::write(&receipt, b"{}").unwrap();
    let read_error = std::fs::read(&unreadable).unwrap_err();

    let valid = [Event::new(&id(2), "claim").json()];
    let (path, _) = pending_paths(&ws, &valid).unwrap();
    std::fs::write(path, encode_events(&valid).unwrap()).unwrap();

    let lock = ws.lock().unwrap();
    assert_eq!(load_pending(&ws).unwrap(), [valid]);
    assert_eq!(
        sweep_pending(&lock).unwrap_err(),
        Error::Io(IoError::at(&read_error, &unreadable))
    );
    assert!(unreadable.is_dir());
    assert_eq!(std::fs::read(receipt).unwrap(), b"{}");
}

#[test]
fn load_pending_stays_read_only_and_sweep_removes_receipt_before_junk_attempt() {
    let home = tempfile::tempdir().unwrap();
    let ws = pending_workspace(home.path());
    let junk = pending_dir(&ws).join("01900000-0000-7000-8000-0000000000aa.json");
    let receipt = junk.with_extension("command");
    std::fs::write(&junk, b"{").unwrap();
    std::fs::create_dir(&receipt).unwrap();
    let lock = ws.lock().unwrap();
    assert!(load_pending(&ws).unwrap().is_empty());
    assert!(junk.exists() && receipt.is_dir());
    let error = sweep_pending(&lock).unwrap_err();
    assert_eq!(error.code(), beadroll_core::code::Code::Io);
    assert!(
        junk.exists(),
        "junk attempt must remain if removing its receipt failed"
    );
    std::fs::remove_dir(&receipt).unwrap();
    std::fs::write(&receipt, b"{}").unwrap();
    assert!(sweep_pending(&lock).unwrap().is_empty());
    assert!(!junk.exists() && !receipt.exists());
}

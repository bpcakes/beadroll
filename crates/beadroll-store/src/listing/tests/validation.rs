use std::os::unix::fs::symlink;
use std::sync::Arc;

use beadroll_core::configuration::Configuration;
use beadroll_test_support::events::{Event, id};
use beadroll_test_support::json;

use super::{Claims, DirectoryKey, aged};
use crate::{Settings, Workspace, segment_files};

#[test]
fn case_conflicting_claims_directory_is_reported_unless_exact_claims_exists() {
    let home = tempfile::tempdir().unwrap();
    let events = home.path().join("events");
    let machine = events.join("0000aa01");
    let uppercase = machine.join("CLAIMS");
    std::fs::create_dir_all(&uppercase).unwrap();
    std::fs::write(uppercase.join("1.json"), b"one").unwrap();

    let mut claims = Claims::default();
    let error = claims.files(&events).unwrap_err();
    assert_eq!(error.code().as_str(), "IO");
    assert!(error.to_string().contains("CLAIMS"), "{error}");

    let exact = machine.join("claims");
    if std::fs::create_dir(&exact).is_ok() {
        std::fs::write(exact.join("2.json"), b"two").unwrap();
        let listed = claims.files(&events).unwrap();
        assert_eq!(&*listed, &[exact.join("2.json")]);
    }
}

#[test]
fn misplaced_valid_attempts_fail_closed_with_safe_guidance() {
    let home = tempfile::tempdir().unwrap();
    let events = home.path().join("events");
    let claims_dir = events.join("0000aa01/claims");
    std::fs::create_dir_all(&claims_dir).unwrap();
    let claim_id = id(1);
    let attempt = [Event::new(&claim_id, "claim")
        .replica("0000aa01")
        .data(json!({"mode": "offline", "generation": 1}))
        .json()];
    let bytes = crate::encode_events(&attempt).unwrap();

    std::fs::write(claims_dir.join("notes.json"), b"{\"note\": 1}\n").unwrap();
    let mut claims = Claims::default();
    assert!(claims.files(&events).unwrap().is_empty());

    for name in [
        format!("{}.json", claim_id.to_ascii_uppercase()),
        "restored.json".to_owned(),
    ] {
        let excluded = claims_dir.join(&name);
        std::fs::write(&excluded, &bytes).unwrap();
        let text = claims.files_afresh(&events).unwrap_err().to_string();
        assert!(text.contains(&name), "{text}");
        assert!(text.contains("claims/<event-id>.json"), "{text}");
        assert!(
            text.contains("trusted journal or published commit"),
            "{text}"
        );
        assert!(text.contains("0600"), "{text}");
        assert!(!text.contains("rename"), "{text}");
        std::fs::remove_file(&excluded).unwrap();
    }
}

#[test]
fn mixed_replica_and_unreadable_json_files_in_claims_are_surfaced() {
    let home = tempfile::tempdir().unwrap();
    let events = home.path().join("events");
    let claims_dir = events.join("0000aa01/claims");
    std::fs::create_dir_all(&claims_dir).unwrap();
    let own = Event::new(&id(1), "claim")
        .replica("0000aa01")
        .data(json!({"mode": "offline", "generation": 1}))
        .json();
    let foreign = Event::new(&id(2), "comment")
        .replica("0000bb02")
        .data(json!({"text": "from another replica"}))
        .json();
    let bytes = crate::encode_events([&own]).unwrap();

    let mixed = claims_dir.join("mixed.json");
    std::fs::write(
        &mixed,
        [bytes.as_slice(), &crate::encode_events([&foreign]).unwrap()].concat(),
    )
    .unwrap();
    let mut claims = Claims::default();
    let error = claims.files_afresh(&events).unwrap_err();
    assert_eq!(error.code().as_str(), "IO");
    let text = error.to_string();
    assert!(text.contains("mixed.json"), "{text}");
    assert!(text.contains("0000aa01"), "{text}");
    assert!(
        text.contains("do not move records into another replica's claims directory"),
        "{text}"
    );
    assert!(
        text.contains("trusted journal or published commit"),
        "{text}"
    );
    std::fs::remove_file(&mixed).unwrap();

    let blocked = claims_dir.join("blocked.json");
    symlink(&blocked, &blocked).unwrap();
    let error = claims.files_afresh(&events).unwrap_err();
    assert_eq!(error.code().as_str(), "IO");
    assert!(error.to_string().contains("blocked.json"), "{error}");
}

#[test]
fn cached_claims_listing_rechecks_excluded_files_overwritten_in_place_and_symlinks() {
    let home = tempfile::tempdir().unwrap();
    let events = home.path().join("events");
    let claims_dir = events.join("0000aa01/claims");
    std::fs::create_dir_all(&claims_dir).unwrap();
    let claim_id = id(1);
    let claim = [Event::new(&claim_id, "claim")
        .replica("0000aa01")
        .data(json!({"mode": "offline", "generation": 1}))
        .json()];
    let claim_bytes = crate::encode_events(&claim).unwrap();

    let notes = claims_dir.join("notes.json");
    std::fs::write(&notes, b"{\"note\": 1}\n").unwrap();
    aged(&claims_dir);
    let mut claims = Claims::default();
    assert!(claims.files(&events).unwrap().is_empty());
    let dir_key = DirectoryKey::of(&claims_dir).unwrap();
    std::fs::write(&notes, &claim_bytes).unwrap();
    assert_eq!(DirectoryKey::of(&claims_dir), Some(dir_key));
    let err = claims.files(&events).unwrap_err().to_string();
    assert!(err.contains("notes.json"), "{err}");
    assert!(err.contains("claims/<event-id>.json"), "{err}");
    std::fs::remove_file(&notes).unwrap();

    let backup = home.path().join("backup.json");
    std::fs::write(&backup, b"{\"note\": 1}\n").unwrap();
    let link = claims_dir.join("link.json");
    symlink(&backup, &link).unwrap();
    aged(&claims_dir);
    assert!(claims.files(&events).unwrap().is_empty());
    let dir_key = DirectoryKey::of(&claims_dir).unwrap();
    std::fs::write(&backup, &claim_bytes).unwrap();
    assert_eq!(DirectoryKey::of(&claims_dir), Some(dir_key));
    let err = claims.files(&events).unwrap_err().to_string();
    assert!(err.contains("link.json"), "{err}");
    assert!(
        err.contains("without modifying any symlink target"),
        "{err}"
    );
}

#[test]
fn segment_and_claims_listings_reject_symlinked_journal_directories() {
    let home = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let settings = Arc::new(Settings::at_home(home.path(), None));
    let ws = Workspace::new(
        settings,
        "symlink-read",
        None,
        None,
        Configuration::default(),
    )
    .unwrap();
    std::fs::create_dir_all(&ws.dir).unwrap();

    symlink(outside.path(), &ws.events_dir).unwrap();
    assert!(
        segment_files(&ws)
            .unwrap_err()
            .to_string()
            .contains("not symbolic links")
    );
    let mut claims = Claims::default();
    assert!(
        claims
            .files(&ws.events_dir)
            .unwrap_err()
            .to_string()
            .contains("not symbolic links")
    );
    std::fs::remove_file(&ws.events_dir).unwrap();

    std::fs::create_dir(&ws.events_dir).unwrap();
    let machine = ws.events_dir.join("0000aa01");
    symlink(outside.path(), &machine).unwrap();
    assert!(
        segment_files(&ws)
            .unwrap_err()
            .to_string()
            .contains("not symbolic links")
    );
    assert!(
        claims
            .files(&ws.events_dir)
            .unwrap_err()
            .to_string()
            .contains("not symbolic links")
    );
    std::fs::remove_file(&machine).unwrap();

    std::fs::create_dir(&machine).unwrap();
    let claims_dir = machine.join("claims");
    symlink(outside.path(), &claims_dir).unwrap();
    assert!(segment_files(&ws).unwrap().is_empty());
    assert!(
        claims
            .files(&ws.events_dir)
            .unwrap_err()
            .to_string()
            .contains("not symbolic links")
    );
}

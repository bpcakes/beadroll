use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use super::{Claims, DirectoryKey, DirectoryStability, directory_stability};
use crate::LockState;
use crate::memo::FileKey;
use crate::testing::set_modified;

fn aged(dir: &Path) {
    aged_by(dir, 60);
}

fn aged_by(dir: &Path, seconds: u64) {
    set_modified(dir, SystemTime::now() - Duration::from_secs(seconds));
}

#[test]
fn names_are_shared_until_added_removed_or_replaced() {
    let home = tempfile::tempdir().unwrap();
    let events = home.path().join("events");
    let a = events.join("0000aa01/claims");
    let b = events.join("0000bb02/claims");
    let mut claims = Claims::default();
    assert!(claims.files(&events).unwrap().is_empty());
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    std::fs::write(a.join("2.json"), b"two").unwrap();
    std::fs::write(a.join("1.json"), b"one").unwrap();
    std::fs::write(b.join("3.json"), b"three").unwrap();
    let first = claims.files(&events).unwrap();
    assert_eq!(
        &*first,
        &[a.join("1.json"), a.join("2.json"), b.join("3.json")]
    );
    assert!(Arc::ptr_eq(&first, &claims.files(&events).unwrap()));
    let unchanged = Arc::clone(&claims.directories[&b].files);

    std::fs::remove_file(a.join("2.json")).unwrap();
    std::fs::write(a.join("4.json"), b"four").unwrap();
    std::fs::write(a.join("ignored.fork"), b"fork").unwrap();
    aged(&a);
    let changed = claims.files(&events).unwrap();
    assert_eq!(
        &*changed,
        &[a.join("1.json"), a.join("4.json"), b.join("3.json")]
    );
    assert!(Arc::ptr_eq(&unchanged, &claims.directories[&b].files));
    assert!(!Arc::ptr_eq(&first, &changed));

    std::fs::rename(&a, home.path().join("old-claims")).unwrap();
    std::fs::create_dir(&a).unwrap();
    std::fs::write(a.join("5.json"), b"five").unwrap();
    assert_eq!(
        &*claims.files(&events).unwrap(),
        &[a.join("5.json"), b.join("3.json")]
    );
    std::fs::remove_dir_all(events.join("0000bb02")).unwrap();
    assert_eq!(&*claims.files(&events).unwrap(), &[a.join("5.json")]);
}

#[test]
fn a_stamp_follows_each_claims_directory_whatever_wrote_in_it() {
    let home = tempfile::tempdir().unwrap();
    let events = home.path().join("events");
    let (a, b) = (events.join("0000aa01/claims"), events.join("0000bb02"));
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    std::fs::write(a.join("1.json"), b"one").unwrap();
    let mut claims = Claims::default();
    assert!(claims.stamp().is_none(), "no listing yet");
    claims.files(&events).unwrap();
    let first = claims.stamp().expect("stable directories");
    let identities: Vec<_> = first
        .iter()
        .map(|(path, key)| (path, key.is_some()))
        .collect();
    assert_eq!(identities, [(&a, true), (&b.join("claims"), false)]);
    claims.files(&events).unwrap();
    assert_eq!(claims.stamp(), Some(Arc::clone(&first)));

    let names = claims.files(&events).unwrap();
    std::fs::write(a.join("1.json.new"), b"one").unwrap();
    std::fs::rename(a.join("1.json.new"), a.join("1.json")).unwrap();
    aged(&a);
    assert_eq!(*claims.files(&events).unwrap(), *names);
    let second = claims.stamp().unwrap();
    assert_ne!(second, first);

    std::fs::write(a.join("2.json"), b"two").unwrap();
    aged(&a);
    claims.files(&events).unwrap();
    let third = claims.stamp().unwrap();
    assert_ne!(third, second);
    std::fs::remove_file(a.join("2.json")).unwrap();
    aged(&a);
    claims.forget(&a.join("2.json"));
    assert!(claims.stamp().is_none(), "forget invalidates the stamp");
    claims.files(&events).unwrap();
    assert_ne!(claims.stamp().unwrap(), third);

    let before = claims.stamp().unwrap();
    std::fs::create_dir(b.join("claims")).unwrap();
    claims.files(&events).unwrap();
    assert_ne!(claims.stamp().unwrap(), before);
}

#[test]
fn in_place_rewrites_reuse_names_and_a_file_key_never_vouches_for_bytes() {
    let home = tempfile::tempdir().unwrap();
    let folder = home.path().join("0000aa01/claims");
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join("1.json");
    std::fs::write(&path, b"before").unwrap();
    let mut claims = Claims::default();
    let files = claims.files(home.path()).unwrap();
    let directory = DirectoryKey::of(&folder).unwrap();
    set_modified(&path, SystemTime::now() - Duration::from_secs(60));
    let file = FileKey::of(&path).unwrap();
    std::fs::write(&path, b"AFTER!").unwrap();
    assert_eq!(DirectoryKey::of(&folder), Some(directory));
    assert_ne!(FileKey::of(&path), Some(file), "a write of its own moment");
    assert!(Arc::ptr_eq(&files, &claims.files(home.path()).unwrap()));
    let now = FileKey::of(&path).unwrap();
    assert!(!now.settled_before(now.written()), "of that moment's tick");
    assert!(now.settled_before(now.written() + 1_000_000_000));
}

#[test]
fn an_unreadable_or_non_directory_is_not_hidden_by_cached_names() {
    let home = tempfile::tempdir().unwrap();
    let folder = home.path().join("0000aa01/claims");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("1.json"), b"one").unwrap();
    let mut claims = Claims::default();
    assert_eq!(claims.files(home.path()).unwrap().len(), 1);
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o0)).unwrap();
    if std::fs::read_dir(&folder).is_err() {
        assert!(claims.files(home.path()).is_err());
    }
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
    std::fs::write(&folder, b"a file").unwrap();
    assert!(claims.files(home.path()).is_err());
    std::fs::remove_file(&folder).unwrap();
    assert!(claims.files(home.path()).unwrap().is_empty());
}

#[test]
fn identities_are_kept_across_listings_but_for_what_bead_writes() {
    let home = tempfile::tempdir().unwrap();
    let folder = home.path().join("0000aa01/claims");
    std::fs::create_dir_all(&folder).unwrap();
    let (one, two, three) = (
        folder.join("1.json"),
        folder.join("2.json"),
        folder.join("3.json"),
    );
    std::fs::write(&one, b"one").unwrap();
    std::fs::write(&two, b"two").unwrap();
    let mut claims = Claims::default();
    let files = claims.files(home.path()).unwrap();
    let first = claims.keys(&files, LockState::Locked);
    assert_eq!(&*first, &[FileKey::of(&one), FileKey::of(&two)]);
    for path in [&one, &two] {
        set_modified(path, SystemTime::now() - Duration::from_secs(60));
    }
    assert!(Arc::ptr_eq(&first, &claims.keys(&files, LockState::Locked)));
    assert_ne!(
        claims.keys(&files, LockState::Unlocked)[0],
        first[0],
        "stat-ed outside the lock"
    );
    std::fs::write(&one, b"ONE").unwrap();
    claims.forget(&one);
    std::fs::write(&three, b"three").unwrap();
    claims.forget(&three);
    let files = claims.files(home.path()).unwrap();
    let keys = claims.keys(&files, LockState::Locked);
    assert_eq!(
        &*keys,
        &[FileKey::of(&one), first[1], FileKey::of(&three)],
        "only what bead wrote is stat-ed again"
    );
    assert_ne!(keys[1], FileKey::of(&two));
}

#[test]
fn a_claims_directory_that_is_not_there_keeps_the_listing() {
    let home = tempfile::tempdir().unwrap();
    let events = home.path().join("events");
    let (a, b) = (events.join("0000aa01/claims"), events.join("0000bb02"));
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    std::fs::write(a.join("1.json"), b"one").unwrap();
    let mut claims = Claims::default();
    let first = claims.files(&events).unwrap();
    assert_eq!(&*first, &[a.join("1.json")]);
    for _ in 0..3 {
        assert!(
            Arc::ptr_eq(&first, &claims.files(&events).unwrap()),
            "b has no claims directory, and nothing changed"
        );
    }
    let again = claims.files_afresh(&events).unwrap();
    assert_eq!(&*again, &*first);
    assert!(Arc::ptr_eq(&again, &claims.files(&events).unwrap()));

    std::fs::create_dir(b.join("claims")).unwrap();
    std::fs::write(b.join("claims/2.json"), b"two").unwrap();
    let grown = claims.files(&events).unwrap();
    assert_eq!(&*grown, &[a.join("1.json"), b.join("claims/2.json")]);
    assert!(Arc::ptr_eq(&grown, &claims.files(&events).unwrap()));

    std::fs::remove_dir_all(b.join("claims")).unwrap();
    assert_eq!(&*claims.files(&events).unwrap(), &[a.join("1.json")]);
}

fn walked(events: &Path) -> Vec<PathBuf> {
    let sorted = |dir: &Path| -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        paths.sort();
        paths
    };
    let mut files = Vec::new();
    for machine in sorted(events) {
        let canonical = machine
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(beadroll_core::id::is_replica_id);
        let claims = machine.join("claims");
        if canonical && machine.is_dir() && claims.is_dir() {
            files.extend(sorted(&claims).into_iter().filter(|file| {
                file.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(beadroll_core::published::is_attempt_file)
            }));
        }
    }
    files
}

#[test]
fn a_random_walk_over_claims_directories_lists_what_the_tree_holds() {
    let home = tempfile::tempdir().unwrap();
    let events = home.path().join("events");
    std::fs::create_dir_all(&events).unwrap();
    let mut claims = Claims::default();
    let mut rng = beadroll_test_support::values::Rng::new(0x1234_5678_9abc_def1);
    let machines = ["0000aa01", "legacy-box", "0000bb02", "0000cc03", "0000dd04"];
    let mut listed_files = 0;
    for step in 0..4000_u64 {
        let machine = events.join(machines[rng.below(machines.len())]);
        let folder = machine.join("claims");
        let mut changed = false;
        match rng.below(10) {
            0 => std::fs::create_dir_all(&machine).unwrap(),
            1 => std::fs::create_dir_all(&folder).unwrap(),
            2 | 3 => {
                std::fs::create_dir_all(&folder).unwrap();
                let file = folder.join(format!("{}.json", rng.below(12)));
                std::fs::write(&file, b"x").unwrap();
                changed = true;
                if rng.below(2) == 0 {
                    claims.forget(&file);
                }
            }
            4 => {
                let files = walked(&events)
                    .into_iter()
                    .filter(|file| file.starts_with(&folder))
                    .collect::<Vec<_>>();
                if !files.is_empty() {
                    std::fs::remove_file(&files[rng.below(files.len())]).unwrap();
                    changed = true;
                }
            }
            5 => drop(std::fs::remove_dir_all(&folder)),
            6 => drop(std::fs::remove_dir_all(&machine)),
            7 if folder.is_dir() => {
                std::fs::write(folder.join("note.txt"), b"x").unwrap();
                changed = true;
            }
            8 => {
                claims.files_afresh(&events).unwrap();
            }
            _ => {}
        }
        if changed {
            aged_by(&folder, 60 + step);
        }
        let listed = claims.files(&events).unwrap();
        assert_eq!(&*listed, &walked(&events)[..], "step {step}");
        assert!(
            Arc::ptr_eq(&listed, &claims.files(&events).unwrap()),
            "step {step}: nothing changed since the listing"
        );
        listed_files += usize::from(!listed.is_empty());
    }
    assert!(listed_files > 400, "the walk lists files: {listed_files}");
}

#[test]
fn a_failed_scan_preserves_the_last_complete_listing() {
    let home = tempfile::tempdir().unwrap();
    let events = home.path().join("events");
    let a = events.join("0000aa01/claims");
    let b = events.join("0000bb02/claims");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    std::fs::write(a.join("1.json"), b"one").unwrap();
    std::fs::write(b.join("2.json"), b"two").unwrap();
    let mut claims = Claims::default();
    let files = claims.files(&events).unwrap();
    let stamp = claims.stamp().expect("stable stamp after files");
    let directories = claims.directories.clone();
    assert_eq!(directories[&a].files.as_ref(), [a.join("1.json")]);

    std::fs::write(a.join("3.json"), b"three").unwrap();
    aged(&a);
    std::fs::remove_dir_all(&b).unwrap();
    std::fs::write(&b, b"not a dir").unwrap();
    let error = claims.files(&events).unwrap_err();
    assert!(
        matches!(&error, crate::Error::Io(io) if io.path.as_ref() == Some(&b)),
        "{error}"
    );
    assert_eq!(claims.directories, directories);
    assert_eq!(claims.files, files);
    assert_eq!(claims.stamp(), Some(stamp));

    std::fs::remove_file(&b).unwrap();
    assert_eq!(
        claims.files(&events).unwrap().as_ref(),
        [a.join("1.json"), a.join("3.json")]
    );
}

#[test]
fn bootstrap_writes_keep_no_invalidations_for_an_empty_locked_listing() {
    let events = tempfile::tempdir().unwrap();
    let mut claims = Claims::default();
    let empty = claims.files(events.path()).unwrap();
    assert!(claims.keys(&empty, LockState::Locked).is_empty());

    let folder = events.path().join("0000aa01/claims");
    std::fs::create_dir_all(&folder).unwrap();
    for name in ["1.json", "2.json", "3.json"] {
        let file = folder.join(name);
        std::fs::write(&file, b"{}\n").unwrap();
        claims.forget(&file);
    }
    assert!(claims.written.is_empty());
    let listed = claims.files(events.path()).unwrap();
    let keys = claims.keys(&listed, LockState::Locked);
    assert_eq!(keys.len(), 3);
    assert!(keys.iter().all(Option::is_some));
}

#[test]
fn keys_re_stats_forgotten_file_for_a_retained_listing_arc() {
    let home = tempfile::tempdir().unwrap();
    let folder = home.path().join("0000aa01/claims");
    std::fs::create_dir_all(&folder).unwrap();
    let one = folder.join("1.json");
    let two = folder.join("2.json");
    std::fs::write(&one, b"one").unwrap();
    std::fs::write(&two, b"two").unwrap();
    let mut claims = Claims::default();
    let listed = claims.files(home.path()).unwrap();
    let before = claims.keys(&listed, LockState::Locked);

    set_modified(&two, SystemTime::now() - Duration::from_secs(60));
    std::fs::write(&one, b"rewritten-longer").unwrap();
    claims.forget(&folder.join("0000000a.json"));
    assert_eq!(
        claims.identities(),
        2,
        "a new path invalidates no cached identity"
    );
    claims.forget(&one);
    claims.forget(&one);
    assert_eq!(claims.identities(), 1);
    let after = claims.keys(&listed, LockState::Locked);
    assert_eq!(after[0], FileKey::of(&one), "forgotten file re-statted");
    assert_ne!(after[0], before[0]);
    assert_eq!(after[1], before[1], "unwritten file kept its locked key");
}

#[test]
fn directory_created_during_enumeration_is_unstable() {
    let home = tempfile::tempdir().unwrap();
    let key = DirectoryKey::of(home.path()).unwrap();
    let some_file = vec![home.path().join("1.json")];
    assert_eq!(
        directory_stability(Some(key.clone()), Some(key.clone()), &some_file),
        DirectoryStability::Present(key.clone())
    );
    assert_eq!(
        directory_stability(None, None, &[]),
        DirectoryStability::Absent
    );
    assert_eq!(
        directory_stability(None, Some(key.clone()), &some_file),
        DirectoryStability::Unstable
    );
    assert_eq!(
        directory_stability(None, Some(key.clone()), &[]),
        DirectoryStability::Unstable
    );
    assert_eq!(
        directory_stability(None, None, &some_file),
        DirectoryStability::Unstable
    );
    assert_eq!(
        directory_stability(Some(key), None, &[]),
        DirectoryStability::Unstable
    );
}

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
fn misplaced_valid_attempts_report_safe_recovery_paths() {
    use beadroll_test_support::events::{Event, id};
    use beadroll_test_support::json;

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

    // Unrelated JSON stays ignored.
    std::fs::write(claims_dir.join("notes.json"), b"{\"note\": 1}\n").unwrap();
    let mut claims = Claims::default();
    assert!(claims.files(&events).unwrap().is_empty());

    // Uppercase UUID filename triggers case-only rename recovery advice.
    let upper = claims_dir.join(format!("{}.json", claim_id.to_ascii_uppercase()));
    std::fs::write(&upper, &bytes).unwrap();
    let text = claims.files_afresh(&events).unwrap_err().to_string();
    assert!(text.contains(&claim_id.to_ascii_uppercase()), "{text}");
    assert!(text.contains(&format!("{claim_id}.json")), "{text}");
    assert!(text.contains("temporary name"), "{text}");
    std::fs::remove_file(&upper).unwrap();

    // Misplaced attempt when canonical target already exists must not advise overwriting.
    let canonical = claims_dir.join(format!("{claim_id}.json"));
    std::fs::write(&canonical, &bytes).unwrap();
    let restored = claims_dir.join("restored.json");
    std::fs::write(&restored, &bytes).unwrap();
    let text = claims.files_afresh(&events).unwrap_err().to_string();
    assert!(text.contains("restored.json"), "{text}");
    assert!(text.contains("already exists"), "{text}");
    assert!(!text.contains("rename "), "{text}");
    std::fs::remove_file(&canonical).unwrap();

    // When an uppercase spelling exists (no lowercase canonical yet), name the actual conflict.
    let upper_conflict = claims_dir.join(format!("{}.json", claim_id.to_ascii_uppercase()));
    std::fs::write(&upper_conflict, b"{\"not_an_attempt\": true}\n").unwrap();
    let text = claims.files_afresh(&events).unwrap_err().to_string();
    assert!(text.contains("restored.json"), "{text}");
    assert!(text.contains(&claim_id.to_ascii_uppercase()), "{text}");
    assert!(text.contains("conflicts with the canonical name"), "{text}");
    assert!(!text.contains("already exists"), "{text}");
}

#[test]
fn mixed_replica_and_unreadable_json_files_in_claims_are_surfaced() {
    use beadroll_test_support::events::{Event, id};
    use beadroll_test_support::json;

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
    assert!(text.contains("another replica"), "{text}");
    assert!(
        text.contains("do not move records into another replica's claims directory"),
        "{text}"
    );
    assert!(
        text.contains("whole verified attempts from a trusted journal or published commit"),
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
    use beadroll_test_support::events::{Event, id};
    use beadroll_test_support::json;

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

    // Overwriting an excluded regular file in place does not change the directory key.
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
    assert!(err.contains(&format!("{claim_id}.json")), "{err}");
    std::fs::remove_file(&notes).unwrap();

    // Modifying a symlink target in place does not change the directory key either.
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
    assert!(err.contains("symlink"), "{err}");
}

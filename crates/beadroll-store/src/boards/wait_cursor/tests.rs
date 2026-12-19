use std::os::unix::fs::PermissionsExt as _;
use std::time::Duration;

use super::*;

#[test]
fn sibling_locks_keep_the_existing_short_and_long_name_protocol() {
    let short = "x".repeat(200);
    assert_eq!(
        sibling_lock_name(OsStr::new(&short)),
        OsString::from(format!(".{short}.lock"))
    );
    let long = "x".repeat(201);
    assert_eq!(
        sibling_lock_name(OsStr::new(&long)),
        ".bead-wait-e7b5f423d4969ef3666fee9b430c6717.lock"
    );
    assert_eq!(
        sibling_lock_name(OsStr::from_bytes(b"raw\xff")).as_bytes(),
        b".raw\xff.lock"
    );
}

#[test]
fn a_moved_parent_cannot_put_a_cursor_or_lock_inside_bead_home() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("outside");
    let home = tmp.path().join("home");
    std::fs::create_dir(&dir).unwrap();
    std::fs::create_dir(&home).unwrap();
    let cursor = PinnedCursorDir::resolve(Path::new("cursor"), &dir, home.clone()).unwrap();
    let moved = home.join("moved");
    std::fs::rename(&dir, &moved).unwrap();
    assert!(matches!(
        cursor.lock_sibling(Deadline::after(Duration::ZERO), None),
        Err(Error::Timeout)
    ));
    let cancel = Cancel::new().unwrap();
    cancel.cancel();
    assert!(matches!(
        cursor.lock_sibling(Deadline::Never, Some(&cancel)),
        Err(Error::Cancelled)
    ));
    assert!(matches!(
        cursor.lock_sibling(Deadline::Never, None),
        Err(Error::Validation(_))
    ));
    assert!(crate::fs::dir_entries(&moved).unwrap().is_empty());

    std::fs::rename(&moved, &dir).unwrap();
    let guard = cursor.lock_sibling(Deadline::Never, None).unwrap();
    std::fs::rename(&dir, &moved).unwrap();
    assert!(matches!(guard.read(10), Err(Error::Validation(_))));
    assert!(matches!(
        guard.write_atomic(b"no", &Failpoints::none(), None),
        Err(Error::Validation(_))
    ));
    assert!(!moved.join("cursor").exists());
}

#[test]
fn locked_cursor_checks_limits_replacements_and_the_installed_file_identity() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("x".repeat(224));
    let cursor = PinnedCursorDir::resolve(&path, tmp.path(), tmp.path().join("home")).unwrap();
    let guard = cursor.lock_sibling(Deadline::Never, None).unwrap();
    assert_eq!(guard.read(3).unwrap(), None);
    let faults = crate::testing::failpoints(
        "wait.cursor.before-rename=count;wait.cursor.after-rename=count",
    );
    let key = guard.write_atomic(b"old", &faults, None).unwrap().unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(guard.matches(&key));
    assert!(matches!(guard.read(2), Err(Error::Config(_))));
    let expired = crate::Settings::at_home(tmp.path(), None)
        .git
        .tighten_limits(Deadline::after(Duration::ZERO), None);
    assert_eq!(
        guard.write_atomic(b"new", &faults, Some(&expired)),
        Err(Error::Timeout)
    );
    assert_eq!(faults.hits("wait.cursor.before-rename"), 2);
    assert_eq!(faults.hits("wait.cursor.after-rename"), 1);
    assert_eq!(guard.read(3).unwrap().unwrap(), b"old");
    assert!(guard.matches(&key));
    assert_eq!(crate::fs::dir_entries(tmp.path()).unwrap().len(), 2);

    let other = tmp.path().join("other");
    std::fs::rename(&path, &other).unwrap();
    std::os::unix::fs::symlink(&other, &path).unwrap();
    assert!(!guard.matches(&key));
    assert!(guard.read(3).is_err());
    assert!(matches!(
        guard.write_atomic(b"new", &faults, None),
        Err(Error::Validation(_))
    ));
    std::fs::remove_file(&path).unwrap();
    std::fs::write(&path, b"new").unwrap();
    assert!(!guard.matches(&key));
    std::fs::remove_file(tmp.path().join(&cursor.lock_name)).unwrap();
    assert!(guard.write_atomic(b"bad", &faults, None).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"new");
}

#[test]
fn the_written_cursor_key_never_adopts_an_edit_after_rename() {
    use beadroll_test_support::{Gate, alongside};

    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("cursor");
    let cursor = PinnedCursorDir::resolve(&path, tmp.path(), tmp.path().join("home")).unwrap();
    let guard = cursor.lock_sibling(Deadline::Never, None).unwrap();
    let gate = Gate::from_path(tmp.path().join("gate"));
    let faults = crate::testing::failpoints(&gate.at("wait.cursor.after-rename"));
    let (result, met) = alongside(
        || guard.write_atomic(b"old", &faults, None),
        |finished| gate.meet(finished, || std::fs::write(&path, b"edited").unwrap()),
    );
    assert_eq!(met, Some(()));
    assert!(!guard.matches(&result.unwrap().unwrap()));
}

#[test]
fn the_cursor_refuses_an_unverifiable_home_or_parent_chain() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("outside");
    let home = tmp.path().join("home");
    std::fs::create_dir(&dir).unwrap();
    let cursor = PinnedCursorDir::resolve(Path::new("cursor"), &dir, home.clone()).unwrap();
    std::os::unix::fs::symlink(&home, &home).unwrap();
    let error = cursor.lock_sibling(Deadline::Never, None).unwrap_err();
    assert!(
        error.to_string().contains(home.to_str().unwrap()),
        "{error}"
    );
    std::fs::remove_file(&home).unwrap();

    let mut deep = home;
    for _ in 0..MAX_ANCESTOR_STEPS {
        deep.push("d");
    }
    std::fs::create_dir_all(&deep).unwrap();
    let moved = deep.join("moved");
    std::fs::rename(&dir, &moved).unwrap();
    assert!(matches!(
        cursor.lock_sibling(Deadline::Never, None),
        Err(Error::Validation(_))
    ));
    assert!(crate::fs::dir_entries(&moved).unwrap().is_empty());
}

#[test]
fn reaching_the_root_on_the_last_allowed_step_verifies_the_parent() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir(&home).unwrap();
    let mut deep = tmp.path().canonicalize().unwrap();
    while deep.ancestors().count() <= MAX_ANCESTOR_STEPS {
        deep.push("d");
    }
    std::fs::create_dir_all(&deep).unwrap();
    PinnedCursorDir::resolve(Path::new("cursor"), &deep, home.clone()).unwrap();
    deep.push("d");
    std::fs::create_dir(&deep).unwrap();
    assert!(matches!(
        PinnedCursorDir::resolve(Path::new("cursor"), &deep, home),
        Err(Error::Validation(_))
    ));
}

#[test]
fn search_only_ancestors_outside_the_store_allow_a_cursor() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let top = tmp.path().join("top");
    let dir = top.join("inside");
    std::fs::create_dir(&home).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&top, std::fs::Permissions::from_mode(0o111)).unwrap();
    let resolved = PinnedCursorDir::resolve(Path::new("cursor"), &dir, home);
    let result = resolved
        .as_ref()
        .map(|cursor| cursor.lock_sibling(Deadline::Never, None));
    std::fs::set_permissions(&top, std::fs::Permissions::from_mode(0o700)).unwrap();
    drop(result.unwrap().unwrap());
}

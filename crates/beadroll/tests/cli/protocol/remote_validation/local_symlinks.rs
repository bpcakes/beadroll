use std::os::unix::fs::{PermissionsExt as _, symlink};

use beadroll_test_support::{Machine, RestoreMode, code, skipped_as_root};

use super::fixture::{error_message, set_up};

#[derive(Clone, Copy)]
enum SymlinkKind {
    Live,
    Dangling,
}

#[test]
fn symlinked_claims_directories_are_rejected_before_push_and_during_merge() {
    for kind in [SymlinkKind::Live, SymlinkKind::Dangling] {
        let sandbox = crate::sandbox();
        let a = set_up(&sandbox);
        let key = a.bead(["list", "--all"]).unwrap()["issues"][0]["id"]
            .as_str()
            .expect("an issue key")
            .to_owned();
        let b = Machine::new(&sandbox, "symlink-claim-b");
        std::fs::create_dir_all(b.home()).unwrap();
        std::fs::write(
            b.home().join("replica.json"),
            "{\"id\": \"0000bb02\", \"alias\": \"symlink-claim-b\"}",
        )
        .unwrap();
        b.bead(["sync"]);

        let outside = sandbox.root().join("outside-claims");
        let link_target = match kind {
            SymlinkKind::Live => {
                std::fs::create_dir(&outside).unwrap();
                outside.clone()
            }
            SymlinkKind::Dangling => outside.join("missing"),
        };
        let b_machine = b.store().join("events").join(b.replica_id());
        std::fs::create_dir_all(&b_machine).unwrap();
        symlink(&link_target, b_machine.join("claims")).unwrap();

        let tip_before = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
        let failed = b.run(["claim", &key, "--json"]);
        assert_eq!(code(&failed), "IO", "{}", failed.stderr);
        let message = error_message(&failed);
        assert!(message.contains("not symbolic links"), "{message}");
        assert_eq!(
            sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
            tip_before,
            "claim must fail before pushing to the remote"
        );
        let pending_left = std::fs::read_dir(b.store().join("pending"))
            .map(|entries| entries.count())
            .unwrap_or(0);
        assert_eq!(pending_left, 0);
        if outside.exists() {
            assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
        }

        // Now have machine A publish an accepted claim, and verify C's sequential merge rejects
        // a symlinked claims directory for A rather than following it outside the store.
        a.bead(["claim", &key]);
        let c = Machine::new(&sandbox, "symlink-merge-c");
        c.bead(["sync"]);
        let c_a_claims = c.store().join("events").join(a.replica_id()).join("claims");
        std::fs::remove_dir_all(&c_a_claims).unwrap();
        let merge_outside = sandbox.root().join("outside-merge");
        let merge_target = match kind {
            SymlinkKind::Live => {
                std::fs::create_dir(&merge_outside).unwrap();
                merge_outside.clone()
            }
            SymlinkKind::Dangling => merge_outside.join("missing"),
        };
        symlink(&merge_target, &c_a_claims).unwrap();
        a.bead(["release", &key]);

        let synced = c.run(["sync", "--json"]);
        assert_eq!(code(&synced), "IO", "{}", synced.stderr);
        let sync_msg = error_message(&synced);
        assert!(sync_msg.contains("not symbolic links"), "{sync_msg}");
        if merge_outside.exists() {
            assert_eq!(std::fs::read_dir(&merge_outside).unwrap().count(), 0);
        }
    }
}

#[test]
fn symlinked_pending_directory_is_rejected_without_deleting_external_files() {
    let sandbox = crate::sandbox();
    let a = set_up(&sandbox);
    let key = a.bead(["list", "--all"]).unwrap()["issues"][0]["id"]
        .as_str()
        .expect("an issue key")
        .to_owned();
    let b = Machine::new(&sandbox, "pending-symlink-b");
    b.bead(["sync"]);

    let outside = sandbox.root().join("outside-pending");
    std::fs::create_dir(&outside).unwrap();
    let keep_json = outside.join("keep.json");
    let keep_command = outside.join("keep.command");
    std::fs::write(&keep_json, b"not an attempt\n").unwrap();
    std::fs::write(&keep_command, b"not a receipt\n").unwrap();
    let pending = b.store().join("pending");
    if pending.exists() {
        std::fs::remove_dir_all(&pending).unwrap();
    }
    symlink(&outside, &pending).unwrap();

    for args in [
        vec!["sync", "--json"],
        vec!["claim", &key, "--json"],
        vec!["create", "after-pending-link", "--json"],
        vec!["info", "--json"],
    ] {
        let run = b.run(&args);
        assert_eq!(code(&run), "IO", "{args:?}: {}", run.stderr);
        let message = error_message(&run);
        assert!(
            message.contains("not symbolic links"),
            "{args:?}: {message}"
        );
        assert_eq!(
            std::fs::read(&keep_json).unwrap(),
            b"not an attempt\n",
            "{args:?} must not remove external .json files"
        );
        assert_eq!(
            std::fs::read(&keep_command).unwrap(),
            b"not a receipt\n",
            "{args:?} must not remove external .command files"
        );
    }

    // Verify that the failed `create` did NOT durably append a local event before rejecting `pending`.
    std::fs::remove_file(&pending).unwrap();
    let listed = b.bead(["list", "--all"]).unwrap();
    let titles: Vec<&str> = listed["issues"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|issue| issue["title"].as_str())
        .collect();
    assert_eq!(
        titles,
        vec!["published"],
        "failed create must not append to the local journal"
    );

    if !skipped_as_root("chmod 0000 on pending/ does not block reading as root") {
        std::fs::create_dir(&pending).unwrap();
        std::fs::set_permissions(&pending, std::fs::Permissions::from_mode(0o000)).unwrap();
        let _restore = RestoreMode(pending, 0o700);
        let denied = b.run(["create", "after-unreadable-pending", "--json"]);
        assert_eq!(code(&denied), "IO", "{}", denied.stderr);
        drop(_restore);
        let listed = b.bead(["list", "--all"]).unwrap();
        let titles: Vec<&str> = listed["issues"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|issue| issue["title"].as_str())
            .collect();
        assert_eq!(
            titles,
            vec!["published"],
            "create with unreadable pending/ must fail before appending"
        );
    }
}

#[test]
fn symlinked_claim_file_in_real_claims_dir_is_rejected_before_hash_or_publish() {
    let sandbox = crate::sandbox();
    let a = set_up(&sandbox);
    let key = a.bead(["list", "--all"]).unwrap()["issues"][0]["id"]
        .as_str()
        .expect("an issue key")
        .to_owned();
    let tip_before = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);

    let outside = sandbox.root().join("external-claim.json");
    std::fs::write(&outside, b"external secret bytes\n").unwrap();
    let claims_dir = a.store().join("events").join(a.replica_id()).join("claims");
    std::fs::create_dir_all(&claims_dir).unwrap();
    let claim_link = claims_dir.join("019a5555-5555-7000-8000-000000000055.json");
    symlink(&outside, &claim_link).unwrap();

    for args in [
        vec!["sync", "--json"],
        vec!["claim", &key, "--json"],
        vec!["info", "--json"],
    ] {
        let run = a.run(&args);
        assert_eq!(code(&run), "IO", "{args:?}: {}", run.stderr);
        let message = error_message(&run);
        assert!(
            message.contains("not symbolic links"),
            "{args:?}: {message}"
        );
        assert_eq!(
            sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
            tip_before,
            "{args:?} must not publish external bytes through a symlinked claim file"
        );
    }

    // Even when a remote accepted claim already has the exact same bytes/hash, sync must reject
    // a local symlink standing in for that claim file.
    std::fs::remove_file(&claim_link).unwrap();
    a.bead(["claim", &key]);
    let b = Machine::new(&sandbox, "claim-link-b");
    b.bead(["sync"]);
    let b_claims = b.store().join("events").join(a.replica_id()).join("claims");
    let accepted = std::fs::read_dir(&b_claims)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.extension().and_then(|e| e.to_str()) == Some("json"))
        .expect("synced accepted claim");
    let copied = sandbox.root().join("copied-claim.json");
    std::fs::copy(&accepted, &copied).unwrap();
    std::fs::remove_file(&accepted).unwrap();
    symlink(&copied, &accepted).unwrap();

    let synced = b.run(["sync", "--json"]);
    assert_eq!(code(&synced), "IO", "{}", synced.stderr);
    let message = error_message(&synced);
    assert!(message.contains("not symbolic links"), "{message}");
}

#[test]
fn symlinked_canonical_segment_is_rejected_before_tail_repair_or_publish() {
    let sandbox = crate::sandbox();
    let a = set_up(&sandbox);
    let tip_before = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    let outside = sandbox.root().join("external.json");
    std::fs::write(&outside, br#"{"external":"secret"}"#).unwrap();

    let machine_dir = a.store().join("events").join(a.replica_id());
    let seg_link = machine_dir.join("000002.jsonl");
    symlink(&outside, &seg_link).unwrap();

    for args in [
        vec!["create", "should-not-repair-symlink", "--json"],
        vec!["sync", "--json"],
        vec!["info", "--json"],
    ] {
        let run = a.run(&args);
        assert_eq!(code(&run), "IO", "{args:?}: {}", run.stderr);
        let message = error_message(&run);
        assert!(
            message.contains("not symbolic links"),
            "{args:?}: {message}"
        );
        assert!(
            std::fs::symlink_metadata(&seg_link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "{args:?} must not replace the segment symlink with a regular file"
        );
        assert_eq!(
            std::fs::read(&outside).unwrap(),
            br#"{"external":"secret"}"#
        );
    }
    let torn_files: Vec<_> = std::fs::read_dir(&machine_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().contains(".torn-"))
        .collect();
    assert!(torn_files.is_empty(), "{torn_files:?}");
    assert_eq!(
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
        tip_before
    );
}

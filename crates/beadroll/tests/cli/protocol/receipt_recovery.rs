use std::fs;

use beadroll_test_support::PublishedPair;

use crate::fixtures::{crash_after_push, crash_before_push, pending_attempts};

fn check_unapplied_release(change: fn(&str) -> String) {
    for sync_first in [false, true] {
        let pair = PublishedPair::with_machines(
            crate::sandbox(),
            ["recovery-a", "recovery-b"],
            "release target",
            crate::this_build,
        );
        let PublishedPair { a, b, key, .. } = pair;
        // After sync, check a batch whose first event replayed successfully.
        let earlier = sync_first.then(|| a.create("another release target"));
        let mut uids = Vec::new();
        for issue in earlier.iter().chain([&key]) {
            a.bead(["claim", issue]);
            uids.push(a.show(issue)["uid"].as_str().unwrap().to_owned());
        }
        let mut release = vec!["release", "--by-uid"];
        release.extend(uids.iter().map(String::as_str));
        crash_before_push(a.cmd(&release));
        let [pending]: [_; 1] = pending_attempts(&a).try_into().unwrap();
        let original = fs::read_to_string(&pending).unwrap();
        fs::write(&pending, "{").unwrap();
        let last = original.lines().last().unwrap();
        assert!(last.contains(uids.last().unwrap()));
        let damaged = original.replace(last, &change(last));
        assert_ne!(damaged, original);
        let path = std::path::Path::new("events")
            .join(a.replica_id())
            .join("claims")
            .join(pending.file_name().unwrap());
        let published = b.store().join(&path);
        fs::create_dir_all(published.parent().unwrap()).unwrap();
        fs::write(published, &damaged).unwrap();
        b.sync();

        if sync_first {
            let sync = a.expect_json(["sync"]);
            assert!(sync["confirmed"].as_array().unwrap().is_empty(), "{sync:?}");
        }
        a.run_json(release).assert_error_code("UNRESOLVED");
        assert!(pending.with_extension("command").exists());
        assert_eq!(fs::read_to_string(a.store().join(path)).unwrap(), damaged);
        assert!(a.show(&key).get("claim").is_some());
        if let Some(earlier) = earlier {
            assert!(a.show(&earlier).get("claim").is_none());
        }
    }
}

#[test]
fn a_release_waiting_for_a_dependency_cannot_be_confirmed() {
    check_unapplied_release(|bytes| {
        bytes.replacen(
            "\"deps\":[",
            "\"deps\":[\"01900000-0000-7000-8000-000000000000\",",
            1,
        )
    });
}

#[test]
fn an_unfamiliar_release_is_preserved_without_confirming_it() {
    check_unapplied_release(|bytes| bytes.replacen("\"v\":1", "\"v\":2", 1));
}

#[test]
fn an_intact_pending_attempt_identifies_its_writer_independently_of_the_replica_file() {
    let (_sandbox, a) = crate::this_build_tracker("recover-writer");
    let key = a.create("release target");
    let replica = a.home().join("replica.json");
    for replacement in [None, Some(r#"{"id":"aaaa0001"}"#)] {
        a.bead(["claim", &key]);
        let release = ["release", &key];
        crash_after_push(&a, &release);
        let [pending]: [_; 1] = pending_attempts(&a).try_into().unwrap();
        let saved = fs::read(&replica).unwrap();
        match replacement {
            None => fs::remove_file(&replica).unwrap(),
            Some(other) => fs::write(&replica, other).unwrap(),
        }
        let sync = a.expect_json(["sync"]);
        fs::write(&replica, saved).unwrap();
        let [confirmed] = sync["confirmed"].as_array().unwrap() else {
            panic!("expected exactly the accepted release, got {sync:?}");
        };
        assert_eq!(confirmed.as_str(), pending.file_stem().unwrap().to_str());
        assert!(pending.with_extension("command").exists());
        a.run_json(release).assert_ok();
        assert!(a.show(&key).get("claim").is_none());
    }
}

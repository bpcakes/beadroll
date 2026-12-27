use std::fs;

use beadroll_test_support::{Gate, Json, PublishedPair, json, json_lines};

use crate::fixtures::{crash_after_confirm, crash_after_push, crash_before_push, pending_attempts};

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
fn a_release_naming_a_different_claim_cannot_be_confirmed() {
    check_unapplied_release(|bytes| {
        let event = beadroll_test_support::parse_json(bytes).unwrap();
        bytes.replace(
            event["data"]["claim"].as_str().unwrap(),
            "01900000-0000-7000-8000-000000000000",
        )
    });
}

#[test]
fn a_release_whose_target_did_not_exist_at_replay_cannot_be_confirmed() {
    check_unapplied_release(|bytes| {
        let event = beadroll_test_support::parse_json(bytes).unwrap();
        bytes.replace(
            event["issue"].as_str().unwrap(),
            "01900000-0000-7000-8000-000000000000",
        )
    });
}

#[test]
fn a_release_before_its_targets_creation_cannot_answer_a_retry_with_matching_uids() {
    for sync_first in [false, true] {
        let PublishedPair { sandbox, a, b, key } = PublishedPair::with_machines(
            crate::sandbox(),
            ["early-a", "early-b"],
            "first target",
            crate::this_build,
        );
        let other = a.create("second target");
        let [one, two] = [&key, &other].map(|issue| {
            a.bead(["claim", issue]);
            a.show(issue)["uid"].as_str().unwrap().to_owned()
        });
        let release = ["release", "--by-uid", &one, &two];
        crash_before_push(a.cmd(release));
        let [pending]: [_; 1] = pending_attempts(&a).try_into().unwrap();
        let [first, second]: [_; 2] = crate::fixtures::events(&pending).try_into().unwrap();
        let early = "00000000-0000-7000-8000-000000000001";
        let bridge = "00000000-0000-7000-8000-000000000002";
        let mut deps = vec![early];
        deps.extend(
            first["deps"]
                .as_array()
                .unwrap()
                .iter()
                .map(|id| id.as_str().unwrap()),
        );
        crate::fixtures::plant_foreign_comments(&b, &one, &[(bridge, &deps, "between releases")]);
        let (Json::Object(mut first), Json::Object(mut second)) = (first, second) else {
            panic!("expected two release events");
        };
        first.insert("id".into(), json!(early));
        first.insert("deps".into(), json!([]));
        second.insert("deps".into(), json!([bridge]));
        let batch = json_lines(&[Json::Object(first), Json::Object(second)]);
        let renamed = pending.with_file_name(format!("{early}.json"));
        let receipt = renamed.with_extension("command");
        fs::rename(pending.with_extension("command"), &receipt).unwrap();
        fs::remove_file(pending).unwrap();
        fs::write(&renamed, "{").unwrap();
        let folder = b.store().join("events").join(a.replica_id()).join("claims");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join(renamed.file_name().unwrap()), batch).unwrap();
        b.sync();
        let before = sandbox.journal_tip();
        if sync_first {
            let sync = a.expect_json(["sync"]);
            assert!(sync["confirmed"].as_array().unwrap().is_empty(), "{sync:?}");
        }
        for _ in 0..2 {
            a.run_json(release).assert_error_code("UNRESOLVED");
            assert!(receipt.exists());
            assert!(a.show(&key).get("claim").is_some());
            assert!(a.show(&other).get("claim").is_none());
            assert_eq!(sandbox.journal_tip(), before);
        }
    }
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

#[test]
fn an_accepted_attempt_with_an_unknown_operation_keeps_its_receipt() {
    for sync_first in [false, true] {
        let PublishedPair { sandbox, a, b, key } = PublishedPair::with_machines(
            crate::sandbox(),
            ["unknown-a", "unknown-b"],
            "release target",
            crate::this_build,
        );
        a.bead(["claim", &key]);
        let uid = a.show(&key)["uid"].as_str().unwrap().to_owned();
        let release = ["release", "--by-uid", &uid];
        crash_before_push(a.cmd(release));
        let [pending]: [_; 1] = pending_attempts(&a).try_into().unwrap();
        let original = fs::read_to_string(&pending).unwrap();
        let id = pending.file_stem().unwrap().to_str().unwrap();
        let extra = original
            .replace(id, "01900000-0000-7000-8000-000000000001")
            .replace("\"op\":\"release\"", "\"op\":\"future_op\"");
        assert!(extra.contains("future_op"));
        let batch = original + &extra;
        fs::write(&pending, &batch).unwrap();
        let folder = b.store().join("events").join(a.replica_id()).join("claims");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join(pending.file_name().unwrap()), &batch).unwrap();
        b.sync();
        let before = sandbox.journal_tip();
        if sync_first {
            let sync = a.expect_json(["sync"]);
            assert!(sync["confirmed"].as_array().unwrap().is_empty(), "{sync:?}");
        }
        for _ in 0..2 {
            a.run_json(release).assert_error_code("UNRESOLVED");
            assert!(pending.with_extension("command").exists());
            assert!(a.show(&key).get("claim").is_some());
            assert_eq!(sandbox.journal_tip(), before);
        }
    }
}

fn change_writer(record: &str, writer: &str) -> String {
    let foreign = if writer == "aaaa0001" {
        "aaaa0002"
    } else {
        "aaaa0001"
    };
    let changed = record.replace(
        &format!("\"replica\":\"{writer}\""),
        &format!("\"replica\":\"{foreign}\""),
    );
    assert_ne!(changed, record);
    changed
}

#[test]
fn a_conflicting_pending_writer_cannot_lose_an_accepted_claim_next() {
    for installed in [false, true] {
        let (sandbox, a) = crate::this_build_tracker("conflicting-writer");
        let issues = ["first", "second"].map(|title| a.create(title));
        let claim = ["claim", "--next"];
        if installed {
            crash_after_confirm(a.cmd(claim));
        } else {
            crash_after_push(&a, &claim);
        }
        let [pending]: [_; 1] = pending_attempts(&a).try_into().unwrap();
        let original = fs::read_to_string(&pending).unwrap();
        let damaged = change_writer(&original, &a.replica_id());
        fs::write(&pending, &damaged).unwrap();
        let before = sandbox.journal_tip();
        for command in [&claim[..], &["sync"][..]] {
            a.run_json(command).assert_error_code("ATTEMPT_FORK");
            assert_eq!(fs::read_to_string(&pending).unwrap(), damaged);
            assert!(pending.with_extension("command").exists());
            assert_eq!(sandbox.journal_tip(), before);
        }
        fs::write(&pending, original).unwrap();
        a.run_json(claim).assert_ok();
        assert_eq!(sandbox.journal_tip(), before);
        assert_eq!(
            issues
                .iter()
                .filter(|key| a.show(key).get("claim").is_some())
                .count(),
            1
        );
    }
}

#[test]
fn a_damaged_pending_copy_is_confirmed_once_even_when_already_installed() {
    let (_sandbox, a) = crate::this_build_tracker("installed-claim");
    let key = a.create("target");
    let claim = ["claim", &key];
    crash_after_confirm(a.cmd(claim));
    let [pending]: [_; 1] = pending_attempts(&a).try_into().unwrap();
    fs::write(&pending, "{").unwrap();
    let sync = a.expect_json(["sync"]);
    let [confirmed] = sync["confirmed"].as_array().unwrap() else {
        panic!("expected exactly the accepted claim, got {sync:?}");
    };
    assert_eq!(confirmed.as_str(), pending.file_stem().unwrap().to_str());
    assert!(!pending.exists());
    assert!(pending.with_extension("command").exists());
    assert!(
        a.expect_json(["sync"])["confirmed"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    a.run_json(claim).assert_ok();
}

#[test]
fn a_broken_foreign_chain_cannot_confirm_a_quarantined_release() {
    let pair = PublishedPair::with_machines(
        crate::sandbox(),
        ["broken-a", "broken-b"],
        "target",
        crate::this_build,
    );
    let PublishedPair { a, b, key, .. } = pair;
    let issue = a.show(&key);
    let uid = issue["uid"].as_str().unwrap();
    a.bead(["claim", &key]);
    crash_after_confirm(a.cmd(["release", &key]));
    let [pending]: [_; 1] = pending_attempts(&a).try_into().unwrap();
    fs::write(&pending, "{").unwrap();
    let id = pending.file_stem().unwrap().to_str().unwrap();
    let first = beadroll_test_support::events::id(42);
    crate::fixtures::plant_foreign_comments(
        &b,
        uid,
        &[(&first, &[uid], "first"), (id, &[uid], "same id")],
    );
    b.sync();
    assert_eq!(a.expect_json(["sync"])["confirmed"], json!([]));
    assert!(a.show(&key).get("claim").is_some());
    a.run_json(["release", &key])
        .assert_error_code("UNRESOLVED");
    assert!(pending.with_extension("command").exists());
}

#[test]
fn sync_reports_a_recovered_claim_once_across_a_rejected_push() {
    let PublishedPair { sandbox, a, b, key } = PublishedPair::with_machines(
        crate::sandbox(),
        ["retry-a", "retry-b"],
        "target",
        crate::this_build,
    );
    crash_after_confirm(a.cmd(["claim", &key]));
    let [pending]: [_; 1] = pending_attempts(&a).try_into().unwrap();
    fs::write(&pending, "{").unwrap();
    a.bead(["create", "local work", "--offline"]);
    let gate = Gate::new(&sandbox, "sync-race");
    let faults = format!("{};backoff@always=skip", gate.at("push.before"));
    let sync = a.cmd(["sync", "--json"]).failpoints(&faults);
    let (answer, ()) = gate.run_paused(sync, || {
        b.create("concurrent change");
        b.sync();
    });
    let report = answer.assert_json();
    assert_eq!(report["attempts"].as_i64(), Some(2));
    let id = pending.file_stem().unwrap().to_str().unwrap();
    assert_eq!(report["confirmed"], json!([id]));
    assert_eq!(a.expect_json(["sync"])["confirmed"], json!([]));
}

#[test]
fn a_mixed_release_cannot_answer_its_own_retry_but_allows_a_later_claim_to_answer() {
    let pair = PublishedPair::with_machines(
        crate::sandbox(),
        ["mixed-a", "mixed-b"],
        "first",
        crate::this_build,
    );
    let PublishedPair { a, b, key, .. } = pair;
    let other = a.create("second");
    a.bead(["claim", &key, &other]);
    let release = ["release", &key, &other];
    crash_before_push(a.cmd(release));
    let [pending]: [_; 1] = pending_attempts(&a).try_into().unwrap();
    let original = fs::read_to_string(&pending).unwrap();
    let (first, second) = original.split_once('\n').unwrap();
    let writer = a.replica_id();
    let batch = format!("{first}\n{}", change_writer(second, &writer));
    let folder = b.store().join("events").join(writer).join("claims");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join(pending.file_name().unwrap()), batch).unwrap();
    b.sync();
    fs::remove_file(&pending).unwrap();
    a.run_json(release).assert_error_code("UNRESOLVED");
    assert!(pending.with_extension("command").exists());
    assert!(a.show(&key).get("claim").is_none());
    assert!(a.show(&other).get("claim").is_some());

    a.sync();
    let third = a.create("next");
    let claim = ["claim", &third];
    crash_after_push(&a, &claim);
    a.run_json(claim).assert_ok();
    assert!(a.show(&third).get("claim").is_some());
}

#[test]
fn a_mixed_writer_pending_update_cannot_overwrite_a_later_edit_on_retry() {
    for sync_first in [false, true] {
        let PublishedPair { sandbox, a, b, key } = PublishedPair::with_machines(
            crate::sandbox(),
            ["recover-a", "recover-b"],
            "original",
            crate::this_build,
        );
        let update = ["update", &key, "--claim", "--title", "accepted"];
        crash_after_push(&a, &update);
        let [pending]: [_; 1] = pending_attempts(&a).try_into().unwrap();
        let original = fs::read_to_string(&pending).unwrap();
        let (first, rest) = original.split_once('\n').unwrap();
        let writer = a.replica_id();
        assert!(rest.contains(&writer));
        let batch = format!("{}\n{rest}", change_writer(first, &writer));
        fs::write(&pending, batch).unwrap();
        b.sync();
        b.bead(["update", &key, "--title", "later edit"]);
        b.sync();
        let before = sandbox.journal_tip();
        if sync_first {
            let sync = a.expect_json(["sync"]);
            assert_eq!(
                sync["confirmed"][0].as_str(),
                pending.file_stem().unwrap().to_str()
            );
            assert!(pending.with_extension("command").exists());
        }
        a.run_json(update).assert_ok();
        assert_eq!(a.show(&key)["title"].as_str(), Some("later edit"));
        assert_eq!(sandbox.journal_tip(), before);
        assert!(!pending.with_extension("command").exists());
    }
}

#[test]
fn a_malformed_pending_claim_payload_can_be_recovered_from_the_published_claim() {
    let (_sandbox, a) = crate::this_build_tracker("recover-mode");
    let key = a.create("target");
    let claim = ["claim", &key];
    crash_after_push(&a, &claim);
    let [pending]: [_; 1] = pending_attempts(&a).try_into().unwrap();
    let original = fs::read_to_string(&pending).unwrap();
    let broken = original.replace("\"mode\":\"online\"", "\"mode\":false");
    assert_ne!(broken, original);
    fs::write(&pending, broken).unwrap();
    let sync = a.expect_json(["sync"]);
    let [confirmed] = sync["confirmed"].as_array().unwrap() else {
        panic!("expected exactly the accepted claim, got {sync:?}");
    };
    assert_eq!(confirmed.as_str(), pending.file_stem().unwrap().to_str());
    assert!(!pending.exists());
    assert!(pending.with_extension("command").exists());
    a.run_json(claim).assert_ok();
    assert!(a.show(&key).get("claim").is_some());
}

#[test]
fn a_truncated_second_record_can_be_recovered_from_the_published_batch() {
    let (_sandbox, a) = crate::this_build_tracker("partial-batch");
    let [one, two] = ["first", "second"].map(|title| a.create(title));
    a.bead(["claim", &one, &two]);
    let release = ["release", &one, &two];
    crash_after_push(&a, &release);
    let [pending]: [_; 1] = pending_attempts(&a).try_into().unwrap();
    let original = fs::read_to_string(&pending).unwrap();
    let (first, rest) = original.split_once('\n').unwrap();
    assert!(rest.starts_with('{'));
    fs::write(&pending, format!("{first}\n{{")).unwrap();
    a.run_json(release).assert_ok();
    assert!(a.show(&one).get("claim").is_none());
    assert!(a.show(&two).get("claim").is_none());
}

#[test]
fn a_batch_is_confirmed_whether_or_not_sync_rebuilds_the_projection() {
    for rebuild in [false, true] {
        let (_sandbox, a) = crate::this_build_tracker("confirm-batch");
        let [one, two] =
            ["first", "second"].map(|title| a.create_with(title, &["--labels", "urgent"]));
        crash_after_confirm(a.cmd(["update", &one, &two, "--claim", "--remove-label", "urgent"]));
        let [pending]: [_; 1] = pending_attempts(&a).try_into().unwrap();
        if rebuild {
            fs::remove_file(a.store().join("projection")).unwrap();
        }
        let sync = a.expect_json(["sync"]);
        let [confirmed] = sync["confirmed"].as_array().unwrap() else {
            panic!("expected confirmation with rebuild={rebuild}, got {sync:?}");
        };
        assert_eq!(confirmed.as_str(), pending.file_stem().unwrap().to_str());
        for key in [one, two] {
            let shown = a.show(&key);
            assert!(shown.get("claim").is_some());
            assert!(shown.get("labels").is_none());
        }
    }
}

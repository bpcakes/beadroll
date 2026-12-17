use beadroll_store::{Clock, uuid7};
use beadroll_test_support::events::Event;
use beadroll_test_support::{git, json, json_ids};

use super::fixtures::{attempt_path, count, local_tracker, ops};
use crate::fixtures::{crash_after_push, pending_receipts, plant_ascii_journal};

const COMMANDS: [(&str, &str, &str); 2] = [
    ("duplicate", "--of", "duplicates"),
    ("supersede", "--with", "supersedes"),
];

#[test]
fn linked_close_publishes_one_pair_of_events_with_the_default_reason_and_feedback() {
    let (sandbox, a) = crate::tracker("links");
    for (command, option, kind) in COMMANDS {
        let epic = a.create_with("epic", &["-t", "epic"]);
        let old = a.create_with("old", &["--parent", &epic]);
        let new = a.create("new");
        let waiting = a.create_with("waiting", &["--deps", &old]);
        let (from, to, reason) = if command == "duplicate" {
            (&old, &new, format!("Duplicate of {new}"))
        } else {
            (&new, &old, format!("Superseded by {new}"))
        };
        let before = a.info()["events"].as_i64().unwrap();
        let tip = sandbox.journal_tip();
        let result = a.expect_json([command, &old, option, &new]);
        let parent = git(["rev-parse", "refs/beads/journal^"], Some(sandbox.origin()));
        assert_eq!(parent.trim(), tip);
        assert_eq!(a.info()["events"].as_i64(), Some(before + 2));
        assert_eq!(json_ids(&result), [old.as_str()]);
        let row = &result[0];
        assert_eq!(row["status"].as_str(), Some("closed"));
        assert_eq!(row["link"]["issue_id"].as_str(), Some(from.as_str()));
        assert_eq!(row["link"]["depends_on_id"].as_str(), Some(to.as_str()));
        assert_eq!(row["link"]["type"].as_str(), Some(kind));
        let unblocked = json_ids(&row["unblocked"]);
        assert!(unblocked.contains(&waiting) && unblocked.contains(&epic));
        assert_eq!(json_ids(&row["epic_progress"]), [epic.as_str()]);
        assert_eq!(a.show(&old)["close_reason"].as_str(), Some(reason.as_str()));
        assert_eq!(a.show(&new)["status"].as_str(), Some("open"));
        let deps = a.expect_json(["dep", from]);
        assert!(deps["dependencies"].as_array().unwrap().iter().any(|edge| {
            edge["id"].as_str() == Some(to.as_str())
                && edge["dependency_type"].as_str() == Some(kind)
        }));
        let landed = sandbox.journal_tip();
        let repeated = a.expect_json([command, &old, option, &new, "-r", "retry"]);
        assert_eq!(repeated[0]["unchanged"].as_str(), Some("already closed"));
        assert!(repeated[0].get("link").is_none());
        assert_eq!(sandbox.journal_tip(), landed);
        assert_eq!(a.info()["events"].as_i64(), Some(before + 2));
    }
}

#[test]
fn linked_close_resolves_both_uids_and_prints_the_link_and_unblocked_work() {
    let (_sandbox, a) = local_tracker("links");
    for (command, option, kind) in COMMANDS {
        let old = a.create("old");
        let new = a.create("new");
        let waiting = a.create_with("waiting", &["--deps", &old]);
        let old_issue = a.show(&old);
        let new_issue = a.show(&new);
        let old_uid = old_issue["uid"].as_str().unwrap();
        let new_uid = new_issue["uid"].as_str().unwrap();
        a.run_json([command, "--by-uid", old_uid, option, &new])
            .assert_error_code("VALIDATION");
        let human = a.run([
            command,
            "--by-uid",
            old_uid,
            option,
            new_uid,
            "-r",
            "consolidated",
        ]);
        for word in ["Closed", &old, kind, &new, "Unblocked", &waiting] {
            assert!(human.assert_ok().stdout.contains(word), "{human:?}");
        }
        assert_eq!(a.show(&old)["close_reason"].as_str(), Some("consolidated"));
    }
}

#[test]
fn invalid_links_refuse_the_whole_transaction_and_parse_target_uid_upfront() {
    let (_uninit_sandbox, uninit) = crate::fresh_machine("uninit");
    let valid_uid = uuid7(&Clock::system()).to_string();
    for (command, option, _) in COMMANDS {
        uninit
            .run_json([command, "--by-uid", &valid_uid, option, "not-a-uid"])
            .assert_exit(1)
            .assert_error_code("VALIDATION");
    }
    let (_sandbox, a) = local_tracker("refused");
    let id = a.create("old");
    let deleted = a.create("deleted");
    a.bead(["delete", &deleted]);
    let before = a.info()["frontier"].clone();
    for (command, option, _) in COMMANDS {
        a.run_json([command, &id])
            .assert_exit(2)
            .assert_error_code("USAGE");
        for (one, other, error) in [
            (&id[..], id.strip_prefix("ex-").unwrap(), "VALIDATION"),
            (&id, &deleted, "VALIDATION"),
            (&deleted, &id, "VALIDATION"),
            (&id, "ex-missing", "ISSUE_NOT_FOUND"),
            ("ex-missing", &id, "ISSUE_NOT_FOUND"),
        ] {
            a.run_json([command, one, option, other])
                .assert_exit(1)
                .assert_error_code(error);
        }
    }
    assert_eq!(a.info()["frontier"], before);
}

#[test]
fn already_closed_prelinked_closed_target_empty_reason_and_reverse_link_behave_cleanly() {
    let (_sandbox, a) = crate::tracker("edges");
    for (command, option, kind) in COMMANDS {
        // Already closed without the link: records the missing link cleanly.
        let closed_first = a.create("closed first");
        let canon = a.create("canon");
        a.bead(["close", &closed_first]);
        let before = a.info()["events"].as_i64().unwrap();
        let linked = a.expect_json([command, &closed_first, option, &canon]);
        assert_eq!(linked[0]["unchanged"].as_str(), Some("already closed"));
        assert_eq!(linked[0]["link"]["type"].as_str(), Some(kind));
        assert_eq!(a.info()["events"].as_i64(), Some(before + 1));
        // Second call is now a pure no-op.
        let retry = a.expect_json([command, &closed_first, option, &canon]);
        assert_eq!(retry[0]["unchanged"].as_str(), Some("already closed"));
        assert!(retry[0].get("link").is_none());
        assert_eq!(a.info()["events"].as_i64(), Some(before + 1));
        // Reverse same-kind link is rejected.
        a.run_json([command, &canon, option, &closed_first])
            .assert_exit(1)
            .assert_error_code("VALIDATION");

        // Pre-existing link on an open issue skips redundant dep_add, and empty -r falls back.
        let prelinked = a.create("prelinked");
        let closed_target = a.create("closed target");
        a.bead(["close", &closed_target]);
        let (from, to, default_reason) = if command == "duplicate" {
            (
                &prelinked,
                &closed_target,
                format!("Duplicate of {closed_target}"),
            )
        } else {
            (
                &closed_target,
                &prelinked,
                format!("Superseded by {closed_target}"),
            )
        };
        a.bead(["dep", "add", from, to, "--type", kind]);
        let before_close = a.info()["events"].as_i64().unwrap();
        let closed = a.expect_json([command, &prelinked, option, &closed_target, "-r", ""]);
        assert_eq!(closed[0]["status"].as_str(), Some("closed"));
        assert_eq!(closed[0]["link"]["type"].as_str(), Some(kind));
        assert_eq!(a.info()["events"].as_i64(), Some(before_close + 1));
        assert_eq!(
            a.show(&prelinked)["close_reason"].as_str(),
            Some(default_reason.as_str())
        );
        // Whitespace-only -r also falls back to default reason.
        let ws = a.create("ws");
        a.bead([command, &ws, option, &closed_target, "-r", "   "]);
        assert_eq!(
            a.show(&ws)["close_reason"].as_str(),
            Some(default_reason.as_str())
        );
    }
}

#[test]
fn linked_close_guards_foreign_claims_and_recognizes_both_events_on_retry() {
    let (sandbox, a) = crate::rust_only_tracker("guard");
    for (command, option, _) in COMMANDS {
        let old = a.create("old");
        let other = a.create("other");
        a.bead(["claim", &old, "--actor", "holder"]);
        let tip = sandbox.journal_tip();
        let args = [command, &old, option, &other];
        a.run_json(args).assert_error_code("CLAIMED_BY_OTHER");
        for mode in [vec![], vec!["--offline"]] {
            a.run_json(
                args.into_iter()
                    .chain(["--expect-owner", "holder"])
                    .chain(mode.clone()),
            )
            .assert_error_code("CLAIMED_BY_OTHER");
            a.run_json(
                args.into_iter()
                    .chain(["--expect-owner", "stale", "--force"])
                    .chain(mode),
            )
            .assert_error_code("EXPECTATION_MISMATCH");
        }
        assert_eq!(sandbox.journal_tip(), tip);
        assert_eq!(a.show(&old)["status"].as_str(), Some("in_progress"));
        let guarded = [
            command,
            &old,
            option,
            &other,
            "--expect-owner",
            "holder",
            "--force",
        ];
        crash_after_push(&a, &guarded);
        let landed = sandbox.journal_tip();
        let result = a.expect_json(guarded);
        assert_eq!(result[0]["status"].as_str(), Some("closed"));
        assert!(result[0].get("link").is_some());
        assert_eq!(sandbox.journal_tip(), landed);
        assert!(pending_receipts(&a).is_empty());
        assert_eq!(count(&ops(&a, &old), "close"), 1);
        let from = if command == "duplicate" { &old } else { &other };
        assert_eq!(count(&ops(&a, from), "dep_add"), 1);
    }
}

#[test]
fn foreign_claim_on_the_other_issue_does_not_block_and_survives_the_link() {
    let (_sandbox, a) = crate::tracker("other");
    let other = a.create("other");
    a.bead(["claim", &other, "--actor", "holder"]);
    for (command, option, kind) in COMMANDS {
        let old = a.create("old");
        let closed = a.expect_json([command, &old, option, &other]);
        assert_eq!(closed[0]["status"].as_str(), Some("closed"));
        assert_eq!(closed[0]["link"]["type"].as_str(), Some(kind));
        assert_eq!(a.show(&other)["claim"]["owner"].as_str(), Some("holder"));
    }
}

#[test]
fn remote_takeover_blocks_online_linked_close_without_leaving_an_orphaned_link() {
    let (_sandbox, a, b) = crate::tracker_with_new_peer();
    b.sync();
    for (command, option, _) in COMMANDS {
        let old = a.create("old");
        let other = a.create("other");
        a.bead(["claim", &old, "--actor", "alice"]);
        b.bead(["takeover", &old, "-r", "resuming", "--actor", "bob"]);
        // Machine A has not synced yet and runs online without --expect-owner.
        a.run_json([command, &old, option, &other, "--actor", "alice"])
            .assert_exit(1)
            .assert_error_code("CLAIMED_BY_OTHER");
        assert_eq!(a.show(&old)["status"].as_str(), Some("in_progress"));
        assert_eq!(a.show(&old)["claim"]["owner"].as_str(), Some("bob"));
        let from = if command == "duplicate" { &old } else { &other };
        assert_eq!(count(&ops(&a, from), "dep_add"), 0);
    }
}

#[test]
fn receipt_recovery_rejects_mismatched_dep_target_or_type_and_keeps_receipt() {
    let (_sandbox, a) = crate::rust_only_tracker("mismatch");
    let old = a.create("old");
    let canon = a.create("canon");
    let wrong = a.create("wrong");
    let old_uid = a.show(&old)["uid"].as_str().unwrap().to_owned();
    let canon_uid = a.show(&canon)["uid"].as_str().unwrap().to_owned();
    let wrong_uid = a.show(&wrong)["uid"].as_str().unwrap().to_owned();
    let args = ["duplicate", &old, "--of", &canon];
    let crashed = a
        .cmd(args)
        .failpoints("ownership.before-publish=exit(98)")
        .run();
    crashed.assert_exit(98);
    let [receipt] = pending_receipts(&a).try_into().expect("one receipt");
    let first_id = receipt.file_stem().unwrap().to_str().unwrap().to_owned();
    let second_id = uuid7(&Clock::system()).to_string();
    std::fs::remove_file(receipt.with_extension("json")).unwrap();
    let attempt = attempt_path(&a, &first_id);
    std::fs::create_dir_all(attempt.parent().unwrap()).unwrap();
    for (bad_to, bad_type) in [
        (wrong_uid.as_str(), "duplicates"),
        (canon_uid.as_str(), "blocks"),
    ] {
        let dep = Event::new(&first_id, "dep_add")
            .issue(&old_uid)
            .replica(&a.id())
            .actor(json!({"agent": "codex", "thread": (a.default_thread())}))
            .data(json!({"to": bad_to, "type": bad_type}))
            .json();
        let close = Event::new(&second_id, "close")
            .issue(&old_uid)
            .replica(&a.id())
            .actor(json!({"agent": "codex", "thread": (a.default_thread())}))
            .deps(&[first_id.as_str()])
            .data(json!({"reason": "wrong"}))
            .json();
        std::fs::write(
            &attempt,
            beadroll_store::encode_events([dep, close]).unwrap(),
        )
        .unwrap();
        a.run_json(args)
            .assert_exit(1)
            .assert_error_code("UNRESOLVED");
        assert!(receipt.exists());
    }
}

#[test]
fn offline_linked_close_writes_an_atomic_attempt_not_a_torn_segment_append() {
    let (_sandbox, a) = crate::rust_only_tracker("atomic-attempt");
    let old = a.create("old");
    let other = a.create("other");
    let long_reason = "x".repeat(400);
    let closed = a
        .cmd([
            "duplicate",
            &old,
            "--of",
            &other,
            "-r",
            &long_reason,
            "--offline",
        ])
        .failpoints("append.mid=torn-sigkill")
        .expect_json();
    assert_eq!(closed[0]["status"].as_str(), Some("closed"));
    assert_eq!(closed[0]["link"]["type"].as_str(), Some("duplicates"));
    assert_eq!(a.show(&old)["status"].as_str(), Some("closed"));
}

#[test]
fn offline_linked_close_fails_when_an_accepted_attempt_cannot_be_read() {
    let (_sandbox, a) = crate::rust_only_tracker("strict-close");
    let old = a.create("old");
    let other = a.create("other");
    a.bead(["claim", &old, "--actor", "holder"]);
    let projection = a.store().join("projection");
    for (command, option, _) in COMMANDS {
        if projection.exists() {
            std::fs::remove_file(&projection).unwrap();
        }
        a.cmd([command, &old, option, &other, "--offline"])
            .failpoints("journal.read-attempt@always=errno(EIO)")
            .run_json()
            .assert_exit(1)
            .assert_error_code("IO");
    }
    assert_eq!(a.show(&old)["status"].as_str(), Some("in_progress"));
}

#[test]
fn waiting_causal_head_reports_linked_close_as_waiting_without_claiming_an_active_link() {
    let (_sandbox, a) = local_tracker("waiting");
    let old = a.create("old");
    let other = a.create("other");
    let id = uuid7(&Clock::system()).to_string();
    let missing = uuid7(&Clock::system()).to_string();
    let waiting = Event::new(&id, "create")
        .issue(&id)
        .replica("feedface")
        .deps(&[missing.as_str()])
        .data(json!({"key": "ex-wait", "fields": {"title": "waiting"}}))
        .json();
    plant_ascii_journal(&a, "feedface", &[waiting]);
    let result = a.expect_json(["duplicate", &old, "--of", &other, "--offline"]);
    assert_eq!(result[0]["waiting"], json!(true));
    assert!(result[0].get("link").is_none());
    assert_eq!(result[0]["status"].as_str(), Some("open"));
}

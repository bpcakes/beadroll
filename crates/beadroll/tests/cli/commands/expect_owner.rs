use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;

use beadroll_test_support::{Gate, Json, Machine, Sandbox, json_ids};

use super::fixtures::{count, local_tracker, non_retryable_error, ops};
use crate::fixtures::{confirmed_attempts, crash_after_push, pending_attempts, pending_receipts};

const GUARDED: [&str; 5] = ["takeover", "close", "reopen", "delete", "reclaim"];
const UNREADABLE_RELEASE: &str = "journal.read-attempt@nth(2)=errno(EIO)";

fn guarded<'a>(verb: &'a str, key: &'a str, owner: &'a str) -> Vec<&'a str> {
    let mut args = vec![verb, key, "--expect-owner", owner, "-r", "session ended"];
    if matches!(verb, "close" | "reopen" | "delete") {
        args.push("--force");
    }
    args
}

fn hold(a: &Machine, key: &str) -> String {
    let claimed = a.cmd(["claim", key]).thread("original").expect_json();
    claimed[0]["claim"]["owner"].as_str().unwrap().to_owned()
}

fn released_issue() -> (Sandbox, Machine, String, PathBuf) {
    let (sandbox, a) = crate::this_build_tracker("released");
    let key = a.create("handed back");
    a.bead(["claim", &key, "--actor", "alice"]);
    a.bead(["release", &key, "--actor", "alice"]);
    let mut files = confirmed_attempts(&a);
    files.sort();
    assert_eq!(files.len(), 2);
    let release = files.pop().unwrap();
    assert!(
        std::fs::read_to_string(&release)
            .unwrap()
            .contains("\"op\":\"release\"")
    );
    (sandbox, a, key, release)
}

fn forget_projection(a: &Machine) {
    let projection = a.store().join("projection");
    if projection.exists() {
        std::fs::remove_file(projection).unwrap();
    }
}

#[test]
fn owner_guards_refuse_to_write_when_an_accepted_release_cannot_be_read() {
    let (sandbox, a, key, release) = released_issue();
    let tip = sandbox.journal_tip();
    let before = a.show(&key);
    for (verb, network) in [
        ("close", Some("--offline")),
        ("reopen", Some("--offline")),
        ("delete", Some("--offline")),
        ("close", None),
        ("takeover", None),
        ("reclaim", None),
    ] {
        forget_projection(&a);
        let mut args = guarded(verb, &key, "alice");
        args.extend(network);
        let error = a.cmd(&args).failpoints(UNREADABLE_RELEASE).run_json();
        error.assert_exit(1).assert_error_code("IO");
        assert!(
            error.stderr.contains(&release.display().to_string()),
            "{}",
            error.stderr
        );
        assert_eq!(a.show(&key), before);
        assert_eq!(sandbox.journal_tip(), tip);
        a.run_json(args).assert_error_code("EXPECTATION_MISMATCH");
    }
}

#[test]
fn reclaim_previews_and_filter_writes_refuse_an_incomplete_journal() {
    let (sandbox, a, key, release) = released_issue();
    let tip = sandbox.journal_tip();
    forget_projection(&a);
    a.cmd(["show", &key])
        .failpoints(UNREADABLE_RELEASE)
        .run_json()
        .assert_ok();
    for args in [
        vec![
            "reclaim",
            &key,
            "-r",
            "left",
            "--dry-run",
            "--expect-owner",
            "alice",
        ],
        vec!["reclaim", "--idle", "0m", "-r", "left"],
        vec!["reclaim", "--idle", "0m", "-r", "left", "--apply"],
    ] {
        forget_projection(&a);
        let error = a.cmd(args).failpoints(UNREADABLE_RELEASE).run_json();
        error.assert_exit(1).assert_error_code("IO");
        assert!(
            error.stderr.contains(&release.display().to_string()),
            "{}",
            error.stderr
        );
        assert_eq!(sandbox.journal_tip(), tip);
        assert!(pending_attempts(&a).is_empty());
        assert!(pending_receipts(&a).is_empty());
    }
    let preview = a.expect_json(["reclaim", "--idle", "0m", "-r", "left"]);
    assert_eq!(preview["count"].as_i64(), Some(0));
}

#[test]
fn the_guard_checks_every_target_before_writing_and_force_never_overrides_it() {
    let (sandbox, a) = crate::this_build_tracker("guard");
    let held = a.create("confirmed");
    let free = a.create("unclaimed");
    let pending = a.create("provisional");
    let owner = hold(&a, &held);
    a.cmd(["claim", &pending, "--offline"])
        .thread("original")
        .expect_json();
    let tip = sandbox.journal_tip();
    let before = a.show(&held);
    for verb in GUARDED {
        let wrong = a.run_json(guarded(verb, &held, "stale"));
        let error = non_retryable_error(&wrong, "EXPECTATION_MISMATCH");
        assert_eq!(error["details"]["issue"].as_str(), Some(held.as_str()));
        assert_eq!(error["details"]["expected_owner"].as_str(), Some("stale"));
        assert_eq!(
            error["details"]["actual_owner"].as_str(),
            Some(owner.as_str())
        );
        for other in [&free, &pending] {
            let mut args = guarded(verb, &held, &owner);
            args.insert(2, other);
            let error = non_retryable_error(&a.run_json(args), "EXPECTATION_MISMATCH");
            assert_eq!(error["details"]["issue"].as_str(), Some(other.as_str()));
            assert_eq!(error["details"].get("actual_owner"), Some(&Json::Null));
        }
    }
    assert_eq!(sandbox.journal_tip(), tip);
    assert_eq!(a.show(&held), before);
    assert!(pending_attempts(&a).is_empty());
    assert!(pending_receipts(&a).is_empty());
}

#[test]
fn a_new_owner_winning_the_push_race_invalidates_each_guard_without_a_local_write() {
    let (sandbox, a) = crate::this_build_tracker("writer");
    let b = crate::this_build(&sandbox, "operator").synced();
    for verb in GUARDED {
        let key = a.create(verb);
        let owner = hold(&a, &key);
        let mut args = guarded(verb, &key, &owner);
        args.push("--json");
        let gate = Gate::new(&sandbox, verb);
        let (failed, (new_owner, tip)) =
            gate.run_at("ownership.before-publish@nth(1)", b.cmd(args), || {
                let taken = a
                    .cmd(["takeover", &key, "-r", "resuming"])
                    .thread("live")
                    .expect_json();
                (taken[0]["claim"]["owner"].clone(), sandbox.journal_tip())
            });
        let error = non_retryable_error(&failed, "EXPECTATION_MISMATCH");
        assert_eq!(error["details"]["actual_owner"], new_owner);
        assert_eq!(sandbox.journal_tip(), tip);
        let shown = b.show(&key);
        assert_eq!(shown["claim"]["owner"], new_owner);
        assert_eq!(shown["status"].as_str(), Some("in_progress"));
        assert_eq!(shown["claim_history"].as_array().unwrap().len(), 1);
        assert!(pending_attempts(&b).is_empty());
        assert!(pending_receipts(&b).is_empty());
    }
}

#[test]
fn matching_an_owner_does_not_grant_permission_and_successful_retries_are_idempotent() {
    let (sandbox, a) = crate::this_build_tracker("holder");
    let b = crate::this_build(&sandbox, "operator").synced();
    for verb in GUARDED {
        let key = a.create(verb);
        let owner = hold(&a, &key);
        if matches!(verb, "close" | "reopen" | "delete") {
            b.run_json([verb, &key, "--expect-owner", &owner])
                .assert_error_code("CLAIMED_BY_OTHER");
        }
        let args = guarded(verb, &key, &owner);
        crash_after_push(&b, &args);
        let tip = sandbox.journal_tip();
        let reply = b.expect_json(&args);
        let rows = if verb == "reclaim" {
            &reply["issues"]
        } else {
            &reply
        };
        assert_eq!(json_ids(rows), [key.as_str()]);
        assert_eq!(sandbox.journal_tip(), tip);
        assert!(pending_receipts(&b).is_empty());
        a.sync();
        let actual = a.show(&key);
        assert_eq!(actual["status"], rows[0]["status"]);
        let expected = match verb {
            "takeover" => "in_progress",
            "close" => "closed",
            "delete" => "tombstone",
            _ => "open",
        };
        assert_eq!(actual["status"].as_str(), Some(expected));
        if verb == "takeover" {
            assert_ne!(actual["claim"]["owner"].as_str(), Some(owner.as_str()));
        } else {
            assert!(actual.get("claim").is_none());
        }
    }
}

#[test]
fn guarded_subtrees_check_descendants_and_report_close_feedback() {
    let (sandbox, a) = crate::this_build_tracker("recursive");
    let parent = a.create_with("epic", &["-t", "epic"]);
    let child = a.create_with("child", &["--parent", &parent]);
    let waiting = a.create_with("waiting", &["--deps", &parent]);
    let held = a.expect_json(["claim", &parent]);
    let owner = held[0]["claim"]["owner"].as_str().unwrap();
    let args = ["close", &parent, "--recursive", "--expect-owner", owner];
    let error = non_retryable_error(&a.run_json(args), "EXPECTATION_MISMATCH");
    assert_eq!(error["details"]["issue"].as_str(), Some(child.as_str()));
    assert_eq!(count(&ops(&a, &parent), "close"), 0);
    a.bead(["claim", &child]);
    crash_after_push(&a, &args);
    let tip = sandbox.journal_tip();
    let closed = a.expect_json(args);
    assert_eq!(json_ids(&closed), [child.as_str(), parent.as_str()]);
    assert_eq!(json_ids(&closed[1]["unblocked"]), [waiting.as_str()]);
    assert_eq!(sandbox.journal_tip(), tip);
    for key in [&parent, &child] {
        assert_eq!(count(&ops(&a, key), "close"), 1);
    }
}

#[test]
fn offline_status_changes_still_check_the_last_confirmed_owner() {
    let (sandbox, a) = crate::this_build_tracker("offline");
    let key = a.create("held");
    let owner = hold(&a, &key);
    let tip = sandbox.journal_tip();
    for verb in ["close", "delete", "reopen"] {
        a.run_json([
            verb,
            &key,
            "--force",
            "--offline",
            "--expect-owner",
            "someone",
        ])
        .assert_error_code("EXPECTATION_MISMATCH");
    }
    a.cmd(["close", &key, "--offline", "--expect-owner", &owner])
        .thread("original")
        .expect_json();
    assert_eq!(a.show(&key)["status"].as_str(), Some("closed"));
    assert_eq!(sandbox.journal_tip(), tip);
}

#[test]
fn owner_guards_validate_utf8_upfront_and_handle_local_and_unreachable_remotes() {
    let (sandbox, a) = local_tracker("local-guard");
    let key = a.create("local held");
    let owner = hold(&a, &key);
    let bad = OsStr::from_bytes(b"bad\xffowner");
    let missing = sandbox.root().join("missing.git");

    for argv in [
        vec![
            OsStr::new("reclaim"),
            OsStr::new("--idle"),
            OsStr::new("999d"),
            OsStr::new("--expect-owner"),
            bad,
            OsStr::new("-r"),
            OsStr::new("left"),
            OsStr::new("--remote"),
            missing.as_os_str(),
        ],
        vec![
            OsStr::new("takeover"),
            OsStr::new(&key),
            OsStr::new("--expect-owner"),
            bad,
            OsStr::new("-r"),
            OsStr::new("taking"),
            OsStr::new("--remote"),
            missing.as_os_str(),
        ],
        vec![
            OsStr::new("close"),
            OsStr::new(&key),
            OsStr::new("--force"),
            OsStr::new("--expect-owner"),
            bad,
            OsStr::new("--remote"),
            missing.as_os_str(),
        ],
    ] {
        a.cmd(argv).run_json().assert_error_code("VALIDATION");
    }

    for verb in ["close", "reopen", "delete"] {
        let mut args = guarded(verb, &key, &owner);
        args.extend(["--remote", missing.to_str().unwrap()]);
        a.run_json(args).assert_error_code("REMOTE_UNREACHABLE");
        assert_eq!(a.show(&key)["status"].as_str(), Some("in_progress"));
        assert_eq!(
            a.show(&key)["claim"]["owner"].as_str(),
            Some(owner.as_str())
        );
        assert!(pending_attempts(&a).is_empty());
        assert!(pending_receipts(&a).is_empty());
    }

    a.expect_json(guarded("close", &key, &owner));
    assert_eq!(a.show(&key)["status"].as_str(), Some("closed"));
    assert!(a.show(&key).get("claim").is_none());
}

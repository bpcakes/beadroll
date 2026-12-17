use beadroll_test_support::{git, json_ids};

use super::fixtures::{count, local_tracker, ops};
use crate::fixtures::{crash_after_push, pending_receipts};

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
fn invalid_links_refuse_the_whole_transaction() {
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
fn foreign_claim_on_the_other_issue_requires_force_and_survives_the_link() {
    let (_sandbox, a) = crate::tracker("other");
    let other = a.create("other");
    a.bead(["claim", &other, "--actor", "holder"]);
    for (command, option, _) in COMMANDS {
        let old = a.create("old");
        a.run_json([command, &old, option, &other])
            .assert_error_code("CLAIMED_BY_OTHER");
        assert_eq!(a.show(&old)["status"].as_str(), Some("open"));
        a.bead([command, &old, option, &other, "--force"]);
        assert_eq!(a.show(&other)["claim"]["owner"].as_str(), Some("holder"));
    }
}

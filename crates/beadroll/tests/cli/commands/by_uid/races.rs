use beadroll_test_support::{Json, Machine, json_id, parse_json};

use super::{assert_code, bead_json, uid_of};
use crate::fixtures::{crashing_after_push, pending_receipts};

pub(super) fn two_machines(
    sandbox: &beadroll_test_support::Sandbox,
) -> (Machine, Machine, String, String) {
    let a = crate::rust_only(sandbox, "a");
    let b = crate::rust_only(sandbox, "b");
    a.bead(["init", "--prefix", "ex"]);
    let parent = a.bead(["create", "Parent", "-t", "epic"]).unwrap();
    let parent_key = json_id(&parent);
    let parent_uid = uid_of(&parent);
    b.bead(["sync"]);
    (a, b, parent_key, parent_uid)
}

#[test]
fn coordinated_claim_and_update_by_uid_survive_remote_key_renumbering() {
    let sandbox = crate::sandbox();
    let (a, b, parent_key, parent_uid) = two_machines(&sandbox);

    let child_a = a
        .bead([
            "create",
            "From A",
            "--by-uid",
            "--parent",
            &parent_uid,
            "--offline",
        ])
        .unwrap();
    let child_a_uid = uid_of(&child_a);

    let child_b = b
        .bead([
            "create",
            "From B",
            "--by-uid",
            "--parent",
            &parent_uid,
            "--offline",
        ])
        .unwrap();
    let child_b_uid = uid_of(&child_b);
    let first = format!("{parent_key}.1");
    let second = format!("{parent_key}.2");
    assert_eq!(json_id(&child_a), first);
    assert_eq!(json_id(&child_b), first);

    a.bead(["sync"]);

    // B has not synced yet, so child_b still has key `<parent>.1` locally.
    // Claiming by UID fetches A's `<parent>.1`, renumbers child_b to `<parent>.2`,
    // and still claims child_b rather than A's issue.
    let claimed = b
        .bead(["claim", "--by-uid", &child_b_uid.to_ascii_uppercase()])
        .unwrap();
    assert_eq!(claimed[0]["uid"].as_str(), Some(child_b_uid.as_str()));
    assert_eq!(claimed[0]["id"].as_str(), Some(second.as_str()));
    assert_eq!(claimed[0]["title"].as_str(), Some("From B"));

    let shown_a = b.bead(["show", "--by-uid", &child_a_uid]).unwrap();
    assert_eq!(shown_a[0]["id"].as_str(), Some(first.as_str()));
    assert!(shown_a[0].get("claim").is_none(), "{shown_a:?}");

    let updated = b
        .bead([
            "update",
            "--by-uid",
            &child_b_uid,
            "--notes",
            "still mine after rename",
        ])
        .unwrap();
    assert_eq!(updated[0]["uid"].as_str(), Some(child_b_uid.as_str()));
    assert_eq!(updated[0]["id"].as_str(), Some(second.as_str()));

    let released = b.bead(["release", "--by-uid", &child_b_uid]).unwrap();
    assert_eq!(released[0]["uid"].as_str(), Some(child_b_uid.as_str()));
    assert_eq!(released[0]["id"].as_str(), Some(second.as_str()));
}

#[test]
fn claim_next_by_uid_stays_scoped_to_renamed_parent_subtree() {
    let sandbox = crate::sandbox();
    let (a, b, parent_key, parent_uid) = two_machines(&sandbox);

    let sub_a = a
        .bead([
            "create",
            "Epic A",
            "-t",
            "epic",
            "--by-uid",
            "--parent",
            &parent_uid,
            "--offline",
        ])
        .unwrap();
    let sub_a_uid = uid_of(&sub_a);
    let task_a = a
        .bead([
            "create",
            "Task under A",
            "--by-uid",
            "--parent",
            &sub_a_uid,
            "--offline",
        ])
        .unwrap();
    let task_a_uid = uid_of(&task_a);

    let sub_b = b
        .bead([
            "create",
            "Epic B",
            "-t",
            "epic",
            "--by-uid",
            "--parent",
            &parent_uid,
            "--offline",
        ])
        .unwrap();
    let sub_b_uid = uid_of(&sub_b);
    let task_b = b
        .bead([
            "create",
            "Task under B",
            "--by-uid",
            "--parent",
            &sub_b_uid,
            "--offline",
        ])
        .unwrap();
    let task_b_uid = uid_of(&task_b);

    assert_eq!(json_id(&sub_a), format!("{parent_key}.1"));
    assert_eq!(json_id(&sub_b), format!("{parent_key}.1"));

    a.bead(["sync"]);

    let claimed = b
        .bead([
            "claim",
            "--next",
            "--by-uid",
            &sub_b_uid.to_ascii_uppercase(),
        ])
        .unwrap();
    assert_eq!(claimed[0]["uid"].as_str(), Some(task_b_uid.as_str()));
    assert_eq!(claimed[0]["title"].as_str(), Some("Task under B"));
    assert_ne!(claimed[0]["uid"].as_str(), Some(task_a_uid.as_str()));
}

#[test]
fn crashed_by_uid_claim_recognizes_case_folded_retry_and_never_matches_key_claim() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let created = a.bead(["create", "Issue A"]).unwrap();
    let a_uid = uid_of(&created);

    let export = sandbox.root().join("b.jsonl");
    let line = format!(
        "{{\"id\":\"{a_uid}\",\"title\":\"Issue B\",\"status\":\"open\",\"priority\":2,\
         \"issue_type\":\"task\",\"created_at\":\"2026-01-01T00:00:00Z\",\
         \"updated_at\":\"2026-01-01T00:00:00Z\",\"created_by\":\"seed\"}}\n"
    );
    std::fs::write(&export, line).expect("import file");
    a.bead(["import", export.to_str().expect("UTF-8 path")]);

    let crashed =
        crashing_after_push(&a, &["claim", "--by-uid", &a_uid.to_ascii_uppercase()]).run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);

    // Retry with lowercase --by-uid must recognise the receipt before starting a transaction.
    let retried_run = a
        .cmd(["claim", "--by-uid", &a_uid, "--json"])
        .env("BEAD_FAILPOINTS", "ownership.before-transaction=exit(97)")
        .run();
    assert_eq!(retried_run.returncode(), 0, "{}", retried_run.stderr);
    let retried = parse_json(&retried_run.stdout).unwrap();
    assert_eq!(retried[0]["uid"].as_str(), Some(a_uid.as_str()));
    assert_eq!(retried[0]["claim"]["generation"], Json::from(1));
    assert!(pending_receipts(&a).is_empty());

    // A takeover by another thread using --by-uid targets A, leaving B untouched.
    let other = a
        .cmd([
            "takeover",
            "--by-uid",
            &a_uid,
            "-r",
            "new session",
            "--json",
        ])
        .env("BEAD_THREAD", "other-thread")
        .run();
    assert_eq!(other.returncode(), 0, "{}", other.stderr);
    let taken: Json = beadroll_test_support::parse_json(&other.stdout).unwrap();
    assert_eq!(taken[0]["uid"].as_str(), Some(a_uid.as_str()));
    assert_eq!(taken[0]["claim"]["generation"], Json::from(2));
    assert!(a.show(&a_uid).get("claim").is_none());

    // Without --by-uid, claiming by A's UID string claims B by key instead.
    let claimed_b = bead_json(&a, &["claim", "--", &a_uid]);
    assert_eq!(claimed_b[0]["id"].as_str(), Some(a_uid.as_str()));
    assert_ne!(claimed_b[0]["uid"].as_str(), Some(a_uid.as_str()));

    // Original thread trying to release A now gets NOT_OWNER (not B).
    assert_code(&a, &["release", "--by-uid", &a_uid], "NOT_OWNER");
}

#[test]
fn crashed_by_uid_claim_receipt_does_not_match_key_claim_of_same_string() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let created = a.bead(["create", "Issue A"]).unwrap();
    let a_uid = uid_of(&created);

    let export = sandbox.root().join("b.jsonl");
    let line = format!(
        "{{\"id\":\"{a_uid}\",\"title\":\"Issue B\",\"status\":\"open\",\"priority\":2,\
         \"issue_type\":\"task\",\"created_at\":\"2026-01-01T00:00:00Z\",\
         \"updated_at\":\"2026-01-01T00:00:00Z\",\"created_by\":\"seed\"}}\n"
    );
    std::fs::write(&export, line).expect("import file");
    a.bead(["import", export.to_str().expect("UTF-8 path")]);

    let crashed = crashing_after_push(&a, &["claim", "--by-uid", &a_uid]).run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);

    // Claiming without --by-uid must NOT treat the --by-uid receipt as a match:
    // it proceeds as a new command and claims B by key.
    let claimed_b = bead_json(&a, &["claim", "--", &a_uid]);
    assert_eq!(claimed_b[0]["id"].as_str(), Some(a_uid.as_str()));
    assert_eq!(claimed_b[0]["title"].as_str(), Some("Issue B"));
    assert_ne!(claimed_b[0]["uid"].as_str(), Some(a_uid.as_str()));
    assert!(claimed_b[0].get("claim").is_some());

    // And A is still claimed from the accepted first attempt.
    let shown_a = a.bead(["show", "--by-uid", &a_uid]).unwrap();
    assert!(shown_a[0].get("claim").is_some(), "{shown_a:?}");
}

#[test]
fn crashed_unscoped_claim_next_recognizes_retry_regardless_of_by_uid() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let first = a.bead(["create", "First ready", "-p", "1"]).unwrap();
    let second = a.bead(["create", "Second ready", "-p", "2"]).unwrap();
    let first_uid = uid_of(&first);
    let second_uid = uid_of(&second);

    let crashed = crashing_after_push(&a, &["claim", "--next"]).run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);

    // Retrying with --by-uid added must recognize the accepted unscoped claim rather than
    // claiming the second ready issue.
    let retried_run = a
        .cmd(["claim", "--next", "--by-uid", "--json"])
        .env("BEAD_FAILPOINTS", "ownership.before-transaction=exit(97)")
        .run();
    assert_eq!(retried_run.returncode(), 0, "{}", retried_run.stderr);
    let retried = parse_json(&retried_run.stdout).expect("JSON output");
    assert_eq!(retried[0]["uid"].as_str(), Some(first_uid.as_str()));
    assert!(pending_receipts(&a).is_empty());

    let second_after = a.bead(["show", "--by-uid", &second_uid]).unwrap();
    assert!(
        second_after[0].get("claim").is_none(),
        "second ready issue must remain unclaimed: {second_after:?}"
    );
}

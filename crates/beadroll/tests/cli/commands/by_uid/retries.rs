use beadroll_test_support::{Gate, Json, Machine, Sandbox, beside, code, json_id, parse_json};

use super::races::two_machines;
use super::recovery::{LATER_VALID_ID, TARGET_MISMATCH, plant_matching_attempt};
use super::uid_of;
use crate::fixtures::{crashing_after_push, pending_receipts};

pub(super) const NO_REBUILD: &str = "ownership.before-transaction=exit(97)";

pub(super) struct RenumberedChildren {
    pub(super) a: Machine,
    pub(super) b: Machine,
    pub(super) first: String,
    pub(super) second: String,
    pub(super) child_a_uid: String,
    pub(super) child_b_uid: String,
}

pub(super) fn setup_renumbered_children(sandbox: &Sandbox) -> RenumberedChildren {
    let (a, b, parent_key, parent_uid) = two_machines(sandbox);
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
        .bead(["create", "From B", "--by-uid", "--parent", &parent_uid])
        .unwrap();
    let child_b_uid = uid_of(&child_b);

    let first = format!("{parent_key}.1");
    let second = format!("{parent_key}.2");
    assert_eq!(json_id(&child_a), first);
    assert_eq!(json_id(&child_b), first);

    RenumberedChildren {
        a,
        b,
        first,
        second,
        child_a_uid,
        child_b_uid,
    }
}

fn run_overlapping(
    sandbox: &Sandbox,
    name: &str,
    b: &Machine,
    args: &[&str],
    before_publish: impl FnOnce(),
    between_rounds: impl FnOnce(),
) -> Json {
    let publish_gate = Gate::new(sandbox, &format!("{name}-before-publish"));
    let backoff_gate = Gate::new(sandbox, &format!("{name}-between-rounds"));
    let failpoints = format!(
        "{};{}",
        publish_gate.at("ownership.before-publish@nth(1)"),
        backoff_gate.at("backoff@nth(1)"),
    );
    let (run, met) = beside(
        || {
            let mut full = Vec::with_capacity(args.len() + 1);
            full.push("--json");
            full.extend_from_slice(args);
            b.cmd(full).env("BEAD_FAILPOINTS", &failpoints).run()
        },
        |finished| {
            let first_hit = publish_gate.meet(finished, before_publish).is_some();
            let second_hit = backoff_gate.meet(finished, between_rounds).is_some();
            (first_hit, second_hit)
        },
    );
    assert_eq!(met, (true, true), "both gates must fire: {}", run.stderr);
    assert_eq!(run.returncode(), 0, "{args:?}: {}", run.stderr);
    parse_json(&run.stdout).expect("JSON output")
}

#[test]
fn overlapping_key_takeover_after_renumbering_answers_from_accepted_attempt() {
    let sandbox = crate::sandbox();
    let setup = setup_renumbered_children(&sandbox);

    let args = ["takeover", &setup.first, "-r", "same task, new session"];
    let taken = run_overlapping(
        &sandbox,
        "takeover",
        &setup.b,
        &args,
        || {
            setup.a.bead(["sync"]);
            let claimed = setup
                .a
                .cmd(["claim", &setup.first, "--json"])
                .thread("other-thread")
                .run();
            assert_eq!(claimed.returncode(), 0, "{}", claimed.stderr);
        },
        || {
            let crashed = crashing_after_push(&setup.b, &args).run();
            assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
            assert_eq!(pending_receipts(&setup.b).len(), 1);
        },
    );

    assert_eq!(taken[0]["uid"].as_str(), Some(setup.child_a_uid.as_str()));
    assert_eq!(taken[0]["id"].as_str(), Some(setup.first.as_str()));
    assert_eq!(taken[0]["title"].as_str(), Some("From A"));
    assert_eq!(taken[0]["claim"]["generation"], Json::from(2));
    assert!(taken[0].get("unchanged").is_none(), "{taken:?}");
    assert!(pending_receipts(&setup.b).is_empty());

    let untouched = setup
        .b
        .bead(["show", "--by-uid", &setup.child_b_uid])
        .unwrap();
    assert_eq!(untouched[0]["id"].as_str(), Some(setup.second.as_str()));
    assert!(untouched[0].get("claim").is_none(), "{untouched:?}");
}

#[test]
fn overlapping_key_claim_after_renumbering_answers_from_accepted_attempt() {
    let sandbox = crate::sandbox();
    let setup = setup_renumbered_children(&sandbox);

    let args = ["claim", &setup.first];
    let claimed = run_overlapping(
        &sandbox,
        "claim",
        &setup.b,
        &args,
        || {
            setup.a.bead(["sync"]);
        },
        || {
            let crashed = crashing_after_push(&setup.b, &args).run();
            assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
        },
    );

    assert_eq!(claimed[0]["uid"].as_str(), Some(setup.child_a_uid.as_str()));
    assert_eq!(claimed[0]["id"].as_str(), Some(setup.first.as_str()));
    assert_eq!(claimed[0]["title"].as_str(), Some("From A"));
    assert!(pending_receipts(&setup.b).is_empty());

    let untouched = setup
        .b
        .bead(["show", "--by-uid", &setup.child_b_uid])
        .unwrap();
    assert_eq!(untouched[0]["id"].as_str(), Some(setup.second.as_str()));
    assert!(untouched[0].get("claim").is_none(), "{untouched:?}");
}

#[test]
fn single_interrupted_key_claim_after_renumbering_answers_the_claimed_issue() {
    let sandbox = crate::sandbox();
    let setup = setup_renumbered_children(&sandbox);

    let crashed = crashing_after_push(&setup.b, &["claim", &setup.first]).run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);

    setup.a.bead(["sync"]);

    let retried_run = setup
        .b
        .cmd(["claim", &setup.first, "--json"])
        .env("BEAD_FAILPOINTS", NO_REBUILD)
        .run();
    assert_eq!(retried_run.returncode(), 0, "{}", retried_run.stderr);
    let retried = parse_json(&retried_run.stdout).expect("JSON output");
    assert_eq!(retried[0]["uid"].as_str(), Some(setup.child_b_uid.as_str()));
    assert_eq!(retried[0]["id"].as_str(), Some(setup.second.as_str()));
    assert_eq!(retried[0]["title"].as_str(), Some("From B"));
    assert_eq!(retried[0]["claim"]["generation"], Json::from(1));
    assert!(pending_receipts(&setup.b).is_empty());

    let untouched = setup
        .b
        .bead(["show", "--by-uid", &setup.child_a_uid])
        .unwrap();
    assert_eq!(untouched[0]["id"].as_str(), Some(setup.first.as_str()));
    assert!(untouched[0].get("claim").is_none(), "{untouched:?}");
}

#[test]
fn overlapping_key_release_after_renumbering_answers_from_accepted_attempt() {
    let sandbox = crate::sandbox();
    let setup = setup_renumbered_children(&sandbox);
    setup.b.bead(["claim", &setup.first]);

    let args = ["release", &setup.first];
    let released = run_overlapping(
        &sandbox,
        "release",
        &setup.b,
        &args,
        || {
            setup.a.bead(["sync"]);
        },
        || {
            setup.b.bead(["claim", &setup.first]);
            let crashed = crashing_after_push(&setup.b, &args).run();
            assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
        },
    );

    assert_eq!(
        released[0]["uid"].as_str(),
        Some(setup.child_a_uid.as_str())
    );
    assert_eq!(released[0]["id"].as_str(), Some(setup.first.as_str()));
    assert_eq!(released[0]["title"].as_str(), Some("From A"));
    assert!(pending_receipts(&setup.b).is_empty());

    let still_claimed = setup
        .b
        .bead(["show", "--by-uid", &setup.child_b_uid])
        .unwrap();
    assert_eq!(still_claimed[0]["id"].as_str(), Some(setup.second.as_str()));
    assert!(
        still_claimed[0].get("claim").is_some(),
        "B's claim must remain intact: {still_claimed:?}"
    );
}

#[test]
fn overlapping_key_update_claim_after_renumbering_answers_from_accepted_attempt() {
    let sandbox = crate::sandbox();
    let setup = setup_renumbered_children(&sandbox);

    let args = ["update", &setup.first, "--claim", "--title", "Updated"];
    let updated = run_overlapping(
        &sandbox,
        "update-claim",
        &setup.b,
        &args,
        || {
            setup.a.bead(["sync"]);
        },
        || {
            let crashed = crashing_after_push(&setup.b, &args).run();
            assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
        },
    );

    assert_eq!(updated[0]["uid"].as_str(), Some(setup.child_a_uid.as_str()));
    assert_eq!(updated[0]["id"].as_str(), Some(setup.first.as_str()));
    assert_eq!(updated[0]["title"].as_str(), Some("Updated"));
    assert!(updated[0].get("claim").is_some(), "{updated:?}");
    assert!(pending_receipts(&setup.b).is_empty());

    let untouched = setup
        .b
        .bead(["show", "--by-uid", &setup.child_b_uid])
        .unwrap();
    assert_eq!(untouched[0]["id"].as_str(), Some(setup.second.as_str()));
    assert_eq!(untouched[0]["title"].as_str(), Some("From B"));
    assert!(untouched[0].get("claim").is_none(), "{untouched:?}");
}

#[test]
fn interrupted_partial_multi_target_takeover_without_renumbering_recovers() {
    let sandbox = crate::sandbox();
    let setup = setup_renumbered_children(&sandbox);

    let keep = setup.b.bead(["create", "Already held"]).unwrap();
    let keep_key = json_id(&keep);
    let keep_uid = uid_of(&keep);
    setup.b.bead(["claim", &keep_key]);

    let other = setup
        .b
        .cmd(["claim", &setup.first, "--json"])
        .thread("other-thread")
        .run();
    assert_eq!(other.returncode(), 0, "{}", other.stderr);

    let args = ["takeover", &keep_key, &setup.first, "-r", "resume work"];
    let crashed = crashing_after_push(&setup.b, &args).run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);

    let retried_run = setup
        .b
        .cmd([
            "--json",
            "takeover",
            &keep_key,
            &setup.first,
            "-r",
            "resume work",
        ])
        .env("BEAD_FAILPOINTS", NO_REBUILD)
        .run();
    assert_eq!(retried_run.returncode(), 0, "{}", retried_run.stderr);
    let retried = parse_json(&retried_run.stdout).expect("JSON output");
    assert_eq!(retried[0]["uid"].as_str(), Some(keep_uid.as_str()));
    assert_eq!(retried[0]["id"].as_str(), Some(keep_key.as_str()));
    assert_eq!(retried[0]["unchanged"].as_str(), Some("already yours"));
    assert_eq!(retried[1]["uid"].as_str(), Some(setup.child_b_uid.as_str()));
    assert_eq!(retried[1]["id"].as_str(), Some(setup.first.as_str()));
    assert_eq!(retried[1]["claim"]["generation"], Json::from(2));
    assert!(retried[1].get("unchanged").is_none(), "{retried:?}");
    assert!(pending_receipts(&setup.b).is_empty());
}

#[test]
fn release_receipt_paired_with_wrong_issue_attempt_returns_unresolved_and_keeps_receipt() {
    let sandbox = crate::sandbox();
    let (_, b, _, _) = two_machines(&sandbox);
    let issue_a = b.bead(["create", "Issue A"]).unwrap();
    let issue_b = b.bead(["create", "Issue B"]).unwrap();
    let a_key = json_id(&issue_a);
    let b_key = json_id(&issue_b);
    let a_uid = uid_of(&issue_a);
    let b_uid = uid_of(&issue_b);
    b.bead(["claim", &a_key, &b_key]);

    let crashed = crashing_after_push(&b, &["release", &a_key]).run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
    b.bead(["sync"]);

    // Plant a valid one-event release of B paired with A's release receipt.
    let wrong_target = format!(
        "{{\"v\":1,\"id\":\"{LATER_VALID_ID}\",\"replica\":\"{}\",\"deps\":[\"{a_uid}\",\"{b_uid}\"],\
         \"actor\":{{\"agent\":\"codex\",\"thread\":\"b-thread-0001\"}},\"op\":\"release\",\
         \"issue\":\"{b_uid}\",\"data\":{{}}}}\n",
        b.id(),
    );
    let (_, bad_receipt) = plant_matching_attempt(&b, LATER_VALID_ID, wrong_target.as_bytes());

    let retried = b
        .cmd(["--json", "release", &a_key])
        .env("BEAD_FAILPOINTS", NO_REBUILD)
        .run();
    assert_eq!(retried.returncode(), 1, "{}", retried.stdout);
    assert_eq!(code(&retried), "UNRESOLVED", "{}", retried.stderr);
    assert!(
        retried.stderr.contains(TARGET_MISMATCH),
        "{}",
        retried.stderr
    );
    assert!(bad_receipt.exists());
}

#[test]
fn damaged_update_claim_close_missing_close_event_returns_unresolved_and_keeps_receipt() {
    let sandbox = crate::sandbox();
    let (_, b, _, _) = two_machines(&sandbox);
    let issue = b.bead(["create", "Close target"]).unwrap();
    let u_uid = uid_of(&issue);

    let args = [
        "update", "--by-uid", &u_uid, "--claim", "--status", "closed",
    ];
    let crashed = crashing_after_push(&b, &args).run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
    b.bead(["sync"]);

    // Plant a damaged attempt that kept only the Claim line and lost the mandatory Close line.
    let claim_only = format!(
        "{{\"v\":1,\"id\":\"{LATER_VALID_ID}\",\"replica\":\"{}\",\"deps\":[\"{u_uid}\"],\
         \"actor\":{{\"agent\":\"codex\",\"thread\":\"b-thread-0001\"}},\"op\":\"claim\",\
         \"issue\":\"{u_uid}\",\"data\":{{\"mode\":\"online\",\"generation\":1}}}}\n",
        b.id(),
    );
    let (_, bad_receipt) = plant_matching_attempt(&b, LATER_VALID_ID, claim_only.as_bytes());

    let mut json_args = vec!["--json"];
    json_args.extend_from_slice(&args);
    let retried = b.cmd(json_args).env("BEAD_FAILPOINTS", NO_REBUILD).run();
    assert_eq!(retried.returncode(), 1, "{}", retried.stdout);
    assert_eq!(code(&retried), "UNRESOLVED", "{}", retried.stderr);
    assert!(
        retried
            .stderr
            .contains("does not match the requested targets"),
        "{}",
        retried.stderr
    );
    assert!(bad_receipt.exists());
}

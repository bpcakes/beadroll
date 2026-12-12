use beadroll_test_support::{Gate, Json, Machine, Sandbox, beside, json_id, parse_json};

use super::fixtures::{CollidingChildren, retry_without_rebuild, uid_of};
use crate::fixtures::{crash_after_push, pending_receipts};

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
    let setup = CollidingChildren::new(&sandbox, &[]);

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
            crash_after_push(&setup.b, &args);
            assert_eq!(pending_receipts(&setup.b).len(), 1);
        },
    );

    assert_eq!(taken[0]["uid"].as_str(), Some(setup.child_a_uid.as_str()));
    assert_eq!(taken[0]["id"].as_str(), Some(setup.first.as_str()));
    assert_eq!(taken[0]["title"].as_str(), Some("From A"));
    assert_eq!(taken[0]["claim"]["generation"], Json::from(2));
    assert!(taken[0].get("unchanged").is_none(), "{taken:?}");
    assert!(pending_receipts(&setup.b).is_empty());

    setup.assert_untouched(&setup.child_b_uid, &setup.second, "From B");
}

#[test]
fn overlapping_key_claim_after_renumbering_answers_from_accepted_attempt() {
    let sandbox = crate::sandbox();
    let setup = CollidingChildren::new(&sandbox, &[]);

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
            crash_after_push(&setup.b, &args);
        },
    );

    assert_eq!(claimed[0]["uid"].as_str(), Some(setup.child_a_uid.as_str()));
    assert_eq!(claimed[0]["id"].as_str(), Some(setup.first.as_str()));
    assert_eq!(claimed[0]["title"].as_str(), Some("From A"));
    assert!(pending_receipts(&setup.b).is_empty());

    setup.assert_untouched(&setup.child_b_uid, &setup.second, "From B");
}

#[test]
fn single_interrupted_key_claim_after_renumbering_answers_the_claimed_issue() {
    let sandbox = crate::sandbox();
    let setup = CollidingChildren::new(&sandbox, &[]);

    crash_after_push(&setup.b, &["claim", &setup.first]);

    setup.a.bead(["sync"]);

    let retried = retry_without_rebuild(&setup.b, &["claim", &setup.first, "--json"]);
    assert_eq!(retried[0]["uid"].as_str(), Some(setup.child_b_uid.as_str()));
    assert_eq!(retried[0]["id"].as_str(), Some(setup.second.as_str()));
    assert_eq!(retried[0]["title"].as_str(), Some("From B"));
    assert_eq!(retried[0]["claim"]["generation"], Json::from(1));
    assert!(pending_receipts(&setup.b).is_empty());

    setup.assert_untouched(&setup.child_a_uid, &setup.first, "From A");
}

#[test]
fn overlapping_key_release_after_renumbering_answers_from_accepted_attempt() {
    let sandbox = crate::sandbox();
    let setup = CollidingChildren::new(&sandbox, &[]);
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
            crash_after_push(&setup.b, &args);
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
    let setup = CollidingChildren::new(&sandbox, &[]);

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
            crash_after_push(&setup.b, &args);
        },
    );

    assert_eq!(updated[0]["uid"].as_str(), Some(setup.child_a_uid.as_str()));
    assert_eq!(updated[0]["id"].as_str(), Some(setup.first.as_str()));
    assert_eq!(updated[0]["title"].as_str(), Some("Updated"));
    assert!(updated[0].get("claim").is_some(), "{updated:?}");
    assert!(pending_receipts(&setup.b).is_empty());

    setup.assert_untouched(&setup.child_b_uid, &setup.second, "From B");
}

#[test]
fn interrupted_partial_multi_target_takeover_without_renumbering_recovers() {
    let sandbox = crate::sandbox();
    let setup = CollidingChildren::new(&sandbox, &[]);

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
    crash_after_push(&setup.b, &args);

    let retried = retry_without_rebuild(
        &setup.b,
        &[
            "--json",
            "takeover",
            &keep_key,
            &setup.first,
            "-r",
            "resume work",
        ],
    );
    assert_eq!(retried[0]["uid"].as_str(), Some(keep_uid.as_str()));
    assert_eq!(retried[0]["id"].as_str(), Some(keep_key.as_str()));
    assert_eq!(retried[0]["unchanged"].as_str(), Some("already yours"));
    assert_eq!(retried[1]["uid"].as_str(), Some(setup.child_b_uid.as_str()));
    assert_eq!(retried[1]["id"].as_str(), Some(setup.first.as_str()));
    assert_eq!(retried[1]["claim"]["generation"], Json::from(2));
    assert!(retried[1].get("unchanged").is_none(), "{retried:?}");
    assert!(pending_receipts(&setup.b).is_empty());
}

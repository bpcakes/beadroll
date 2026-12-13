use beadroll_test_support::{Gate, Json, Machine, Sandbox, beside, json_id};

use super::fixtures::{CollidingChildren, json_args, retry_without_rebuild, uid_of};
use crate::fixtures::{crash_after_push, pending_receipts};

fn claim_on_another_thread(machine: &Machine, key: &str) {
    machine
        .cmd(["claim", key, "--json"])
        .thread("other-thread")
        .run()
        .assert_ok();
}

/// Returns the retry answer after a competing publish changes the meaning of the key.
#[track_caller]
fn run_overlapping(
    sandbox: &Sandbox,
    setup: &CollidingChildren,
    args: &[&str],
    after_sync: impl FnOnce(),
    before_crash: impl FnOnce(),
) -> Json {
    let name = args[0];
    let publish_gate = Gate::new(sandbox, &format!("{name}-before-publish"));
    let backoff_gate = Gate::new(sandbox, &format!("{name}-between-rounds"));
    let failpoints = format!(
        "{};{}",
        publish_gate.at("ownership.before-publish@nth(1)"),
        backoff_gate.at("backoff@nth(1)"),
    );
    let (run, met) = beside(
        || setup.b.cmd(json_args(args)).failpoints(&failpoints).run(),
        |finished| {
            let first_hit = publish_gate
                .meet(finished, || {
                    setup.a.bead(["sync"]);
                    after_sync();
                })
                .is_some();
            let second_hit = backoff_gate
                .meet(finished, || {
                    before_crash();
                    crash_after_push(&setup.b, args);
                    assert_eq!(pending_receipts(&setup.b).len(), 1);
                })
                .is_some();
            (first_hit, second_hit)
        },
    );
    assert_eq!(met, (true, true), "both gates must fire: {}", run.stderr);
    run.assert_json()
}

#[test]
fn overlapping_key_takeover_after_renumbering_answers_from_accepted_attempt() {
    let sandbox = crate::sandbox();
    let setup = CollidingChildren::new(&sandbox, &[]);

    let args = ["takeover", &setup.first, "-r", "same task, new session"];
    let taken = run_overlapping(
        &sandbox,
        &setup,
        &args,
        || claim_on_another_thread(&setup.a, &setup.first),
        || (),
    );
    setup.assert_recovered(&taken, &setup.child_a_uid, &setup.first, "From A");
    assert_eq!(taken[0]["claim"]["generation"], Json::from(2));
    assert!(taken[0].get("unchanged").is_none(), "{taken:?}");

    setup.assert_untouched(&setup.child_b_uid, &setup.second, "From B");
}

#[test]
fn overlapping_key_claim_after_renumbering_answers_from_accepted_attempt() {
    let sandbox = crate::sandbox();
    let setup = CollidingChildren::new(&sandbox, &[]);

    let args = ["claim", &setup.first];
    let claimed = run_overlapping(&sandbox, &setup, &args, || (), || ());
    setup.assert_recovered(&claimed, &setup.child_a_uid, &setup.first, "From A");
    setup.assert_untouched(&setup.child_b_uid, &setup.second, "From B");
}

#[test]
fn single_interrupted_key_claim_after_renumbering_answers_the_claimed_issue() {
    let sandbox = crate::sandbox();
    let setup = CollidingChildren::new(&sandbox, &[]);

    crash_after_push(&setup.b, &["claim", &setup.first]);

    setup.a.bead(["sync"]);

    let retried = retry_without_rebuild(&setup.b, &["claim", &setup.first, "--json"]);
    setup.assert_recovered(&retried, &setup.child_b_uid, &setup.second, "From B");
    assert_eq!(retried[0]["claim"]["generation"], Json::from(1));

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
        &setup,
        &args,
        || (),
        || {
            setup.b.bead(["claim", &setup.first]);
        },
    );
    setup.assert_recovered(&released, &setup.child_a_uid, &setup.first, "From A");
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
    let updated = run_overlapping(&sandbox, &setup, &args, || (), || ());
    setup.assert_recovered(&updated, &setup.child_a_uid, &setup.first, "Updated");
    assert!(updated[0].get("claim").is_some(), "{updated:?}");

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

    claim_on_another_thread(&setup.b, &setup.first);

    let args = ["takeover", &keep_key, &setup.first, "-r", "resume work"];
    crash_after_push(&setup.b, &args);

    let retried = retry_without_rebuild(&setup.b, &json_args(&args));
    assert_eq!(retried[0]["uid"].as_str(), Some(keep_uid.as_str()));
    assert_eq!(retried[0]["id"].as_str(), Some(keep_key.as_str()));
    assert_eq!(retried[0]["unchanged"].as_str(), Some("already yours"));
    assert_eq!(retried[1]["uid"].as_str(), Some(setup.child_b_uid.as_str()));
    assert_eq!(retried[1]["id"].as_str(), Some(setup.first.as_str()));
    assert_eq!(retried[1]["claim"]["generation"], Json::from(2));
    assert!(retried[1].get("unchanged").is_none(), "{retried:?}");
    assert!(pending_receipts(&setup.b).is_empty());
}

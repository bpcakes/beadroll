use std::path::PathBuf;

use beadroll_test_support::{
    Gate, Machine, Sandbox, beside, code, json, json_id, json_lines, parse_json,
};

use super::races::two_machines;
use super::retries::{NO_REBUILD, setup_renumbered_children};
use super::uid_of;
use crate::commands::fixtures::record;
use crate::fixtures::{crashing_after_push, pending_receipts};

// Valid UUIDv7 at MAX_MILLIS (2100-01-01) so it passes timestamp checks and sorts after real IDs.
pub(super) const LATER_VALID_ID: &str = "03bb2b08-0000-7000-8000-000000000001";
pub(super) const TARGET_MISMATCH: &str = "targets can no longer be matched";

struct ShiftedPair {
    a: Machine,
    b: Machine,
    first: String,
    second: String,
    third: String,
    x_uid: String,
    a_uid: String,
    b_uid: String,
}

fn setup_shifted_pair(sandbox: &Sandbox) -> ShiftedPair {
    let (a, b, parent_key, parent_uid) = two_machines(sandbox);
    let sibling_x = a
        .bead([
            "create",
            "Sibling X",
            "--by-uid",
            "--parent",
            &parent_uid,
            "--offline",
        ])
        .unwrap();
    let child_a = b
        .bead(["create", "Child A", "--by-uid", "--parent", &parent_uid])
        .unwrap();
    let child_b = b
        .bead(["create", "Child B", "--by-uid", "--parent", &parent_uid])
        .unwrap();
    let first = format!("{parent_key}.1");
    let second = format!("{parent_key}.2");
    let third = format!("{parent_key}.3");
    assert_eq!(json_id(&child_a), first);
    assert_eq!(json_id(&child_b), second);
    ShiftedPair {
        a,
        b,
        first,
        second,
        third,
        x_uid: uid_of(&sibling_x),
        a_uid: uid_of(&child_a),
        b_uid: uid_of(&child_b),
    }
}

pub(super) fn plant_matching_attempt(
    machine: &Machine,
    event_id: &str,
    attempt_bytes: &[u8],
) -> (PathBuf, PathBuf) {
    let receipts = pending_receipts(machine);
    assert_eq!(receipts.len(), 1, "{receipts:?}");
    let receipt_bytes = std::fs::read(&receipts[0]).expect("receipt bytes");
    let attempt = machine
        .store()
        .join("events")
        .join(machine.id())
        .join("claims")
        .join(format!("{event_id}.json"));
    let receipt = machine
        .store()
        .join("pending")
        .join(format!("{event_id}.command"));
    std::fs::write(&attempt, attempt_bytes).expect("plant attempt");
    std::fs::write(&receipt, &receipt_bytes).expect("plant matching receipt");
    (attempt, receipt)
}

#[test]
fn interrupted_partial_claim_after_settled_sibling_collision_recovers() {
    let sandbox = crate::sandbox();
    let (a, b, parent_key, parent_uid) = two_machines(&sandbox);

    a.bead([
        "create",
        "Earlier sibling",
        "--by-uid",
        "--parent",
        &parent_uid,
        "--offline",
    ]);
    b.bead([
        "create",
        "Colliding sibling",
        "--by-uid",
        "--parent",
        &parent_uid,
        "--offline",
    ]);
    a.bead(["sync"]);
    b.bead(["sync"]);

    let third = b
        .bead(["create", "Child 3", "--by-uid", "--parent", &parent_uid])
        .unwrap();
    let fourth = b
        .bead(["create", "Child 4", "--by-uid", "--parent", &parent_uid])
        .unwrap();
    let k3 = format!("{parent_key}.3");
    let k4 = format!("{parent_key}.4");
    let u3 = uid_of(&third);
    let u4 = uid_of(&fourth);
    assert_eq!(json_id(&third), k3);
    assert_eq!(json_id(&fourth), k4);

    b.bead(["claim", &k3]);
    let crashed = crashing_after_push(&b, &["claim", &k3, &k4]).run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);

    let retried_run = b
        .cmd(["--json", "claim", &k3, &k4])
        .env("BEAD_FAILPOINTS", NO_REBUILD)
        .run();
    assert_eq!(retried_run.returncode(), 0, "{}", retried_run.stderr);
    let retried = parse_json(&retried_run.stdout).expect("JSON output");
    assert_eq!(retried[0]["uid"].as_str(), Some(u3.as_str()));
    assert_eq!(retried[0]["id"].as_str(), Some(k3.as_str()));
    assert_eq!(retried[1]["uid"].as_str(), Some(u4.as_str()));
    assert_eq!(retried[1]["id"].as_str(), Some(k4.as_str()));
    assert!(pending_receipts(&b).is_empty());
}

#[test]
fn interrupted_partial_claim_with_shortened_key_survives_exact_key_import() {
    let sandbox = crate::sandbox();
    let (a, b, _, _) = two_machines(&sandbox);

    let issue_x = b.bead(["create", "Owned X"]).unwrap();
    let issue_y = b.bead(["create", "Claimed Y"]).unwrap();
    let x_key = json_id(&issue_x);
    let y_key = json_id(&issue_y);
    let x_uid = uid_of(&issue_x);
    let y_uid = uid_of(&issue_y);
    let short_x = x_key.strip_prefix("ex-").expect("ex- prefix");
    let short_y = y_key.strip_prefix("ex-").expect("ex- prefix");

    b.bead(["claim", &x_key]);
    let crashed = crashing_after_push(&b, &["claim", short_x, short_y]).run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);

    // Another machine imports an issue whose exact key equals the shortened bare key `short_x`
    // without causing any rename in the tracker.
    let export = sandbox.root().join("shadow.jsonl");
    let imported = record(short_x, "Shadow exact key", json!({}));
    std::fs::write(&export, json_lines(&[imported])).expect("write import");
    a.bead(["import", export.to_str().expect("UTF-8 path")]);
    a.bead(["sync"]);

    let retried_run = b
        .cmd(["--json", "claim", short_x, short_y])
        .env("BEAD_FAILPOINTS", NO_REBUILD)
        .run();
    assert_eq!(retried_run.returncode(), 0, "{}", retried_run.stderr);
    let retried = parse_json(&retried_run.stdout).expect("JSON output");
    assert_eq!(retried[0]["uid"].as_str(), Some(x_uid.as_str()));
    assert_eq!(retried[0]["id"].as_str(), Some(x_key.as_str()));
    assert_eq!(retried[1]["uid"].as_str(), Some(y_uid.as_str()));
    assert_eq!(retried[1]["id"].as_str(), Some(y_key.as_str()));
    assert!(pending_receipts(&b).is_empty());

    let shadow = b.show(short_x);
    assert_eq!(shadow["title"].as_str(), Some("Shadow exact key"));
    assert!(shadow.get("claim").is_none(), "{shadow:?}");
}

#[test]
fn interrupted_partial_claim_and_update_after_key_shift_recover_original_order() {
    for command in [
        ["claim", "", ""].as_slice(),
        ["update", "", "", "--claim"].as_slice(),
    ] {
        let sandbox = crate::sandbox();
        let pair = setup_shifted_pair(&sandbox);
        pair.b.bead(["claim", &pair.first]);

        let mut args: Vec<&str> = command.to_vec();
        args[1] = &pair.first;
        args[2] = &pair.second;
        let crashed = crashing_after_push(&pair.b, &args).run();
        assert_eq!(crashed.returncode(), 99, "{args:?}: {}", crashed.stderr);

        pair.a.bead(["sync"]);

        let mut json_args = vec!["--json"];
        json_args.extend_from_slice(&args);
        let retried_run = pair
            .b
            .cmd(json_args)
            .env("BEAD_FAILPOINTS", NO_REBUILD)
            .run();
        assert_eq!(
            retried_run.returncode(),
            0,
            "{args:?}: {}",
            retried_run.stderr
        );
        let retried = parse_json(&retried_run.stdout).expect("JSON output");
        assert_eq!(retried[0]["uid"].as_str(), Some(pair.a_uid.as_str()));
        assert_eq!(retried[0]["id"].as_str(), Some(pair.second.as_str()));
        assert_eq!(retried[1]["uid"].as_str(), Some(pair.b_uid.as_str()));
        assert_eq!(retried[1]["id"].as_str(), Some(pair.third.as_str()));
        assert!(pending_receipts(&pair.b).is_empty());

        let shown_x = pair.b.bead(["show", "--by-uid", &pair.x_uid]).unwrap();
        assert_eq!(shown_x[0]["id"].as_str(), Some(pair.first.as_str()));
        assert!(shown_x[0].get("claim").is_none(), "{shown_x:?}");
    }
}

#[test]
fn repeated_unresolved_target_match_retries_keep_receipt_and_never_rebuild() {
    for command in [
        ["claim", "", ""].as_slice(),
        ["update", "", "", "--claim"].as_slice(),
    ] {
        let sandbox = crate::sandbox();
        let pair = setup_shifted_pair(&sandbox);
        pair.b.bead(["claim", &pair.first]);

        let mut args: Vec<&str> = command.to_vec();
        args[1] = &pair.first;
        args[2] = &pair.second;
        let crashed = crashing_after_push(&pair.b, &args).run();
        assert_eq!(crashed.returncode(), 99, "{args:?}: {}", crashed.stderr);

        pair.a.bead(["sync"]);
        pair.b.bead(["sync"]);

        // Plant a valid-timestamp, matching-stem attempt whose dep is missing so
        // read_validated_attempt succeeds and causal_past_of returns None in targets.rs.
        let missing_dep = "01900000-0000-7000-8000-000000000000";
        let line = format!(
            "{{\"v\":1,\"id\":\"{LATER_VALID_ID}\",\"replica\":\"{}\",\"deps\":[\"{missing_dep}\"],\
             \"actor\":{{\"agent\":\"codex\",\"thread\":\"b-thread-0001\"}},\"op\":\"claim\",\
             \"issue\":\"{}\",\"data\":{{\"mode\":\"online\",\"generation\":1}}}}\n",
            pair.b.id(),
            pair.b_uid,
        );
        let (_, bad_receipt) = plant_matching_attempt(&pair.b, LATER_VALID_ID, line.as_bytes());

        let mut json_args = vec!["--json"];
        json_args.extend_from_slice(&args);
        for attempt in 1..=2 {
            let retried = pair
                .b
                .cmd(json_args.iter().copied())
                .env("BEAD_FAILPOINTS", NO_REBUILD)
                .run();
            assert_eq!(retried.returncode(), 1, "{args:?} retry {attempt}");
            assert_eq!(
                code(&retried),
                "UNRESOLVED",
                "{args:?} retry {attempt}: {}",
                retried.stderr
            );
            assert!(
                retried.stderr.contains(TARGET_MISMATCH),
                "{args:?} retry {attempt} must hit target reconstruction: {}",
                retried.stderr
            );
            assert!(
                bad_receipt.exists(),
                "{args:?} retry {attempt} must keep its receipt on UNRESOLVED"
            );
        }
        let shown_x = pair.b.bead(["show", "--by-uid", &pair.x_uid]).unwrap();
        assert!(shown_x[0].get("claim").is_none(), "{shown_x:?}");
    }
}

#[test]
fn damaged_two_issue_release_missing_second_event_returns_unresolved_and_keeps_receipt() {
    for mode in ["key", "uid"] {
        let sandbox = crate::sandbox();
        let (_, b, _, _) = two_machines(&sandbox);
        let issue_a = b.bead(["create", "Release A"]).unwrap();
        let issue_b = b.bead(["create", "Release B"]).unwrap();
        let a_key = json_id(&issue_a);
        let b_key = json_id(&issue_b);
        let a_uid = uid_of(&issue_a);
        let b_uid = uid_of(&issue_b);
        b.bead(["claim", &a_key, &b_key]);

        let (args, expected_msg): (Vec<&str>, &str) = if mode == "uid" {
            (
                vec!["release", "--by-uid", &a_uid, &b_uid],
                "does not match the requested targets",
            )
        } else {
            (vec!["release", &a_key, &b_key], TARGET_MISMATCH)
        };
        let crashed = crashing_after_push(&b, &args).run();
        assert_eq!(crashed.returncode(), 99, "{mode}: {}", crashed.stderr);
        b.bead(["sync"]);

        // Plant a valid-timestamp matching-stem release attempt whose causal past sees both A and B,
        // but whose body only retained A's release line.
        let single_line = format!(
            "{{\"v\":1,\"id\":\"{LATER_VALID_ID}\",\"replica\":\"{}\",\"deps\":[\"{a_uid}\",\"{b_uid}\"],\
             \"actor\":{{\"agent\":\"codex\",\"thread\":\"b-thread-0001\"}},\"op\":\"release\",\
             \"issue\":\"{a_uid}\",\"data\":{{}}}}\n",
            b.id(),
        );
        let (_, bad_receipt) = plant_matching_attempt(&b, LATER_VALID_ID, single_line.as_bytes());

        let mut json_args = vec!["--json"];
        json_args.extend_from_slice(&args);
        let retried = b.cmd(json_args).env("BEAD_FAILPOINTS", NO_REBUILD).run();
        assert_eq!(retried.returncode(), 1, "{mode}: {}", retried.stdout);
        assert_eq!(code(&retried), "UNRESOLVED", "{mode}: {}", retried.stderr);
        assert!(
            retried.stderr.contains(expected_msg),
            "{mode}: {}",
            retried.stderr
        );
        assert!(bad_receipt.exists(), "{mode}: receipt must remain");
    }
}

#[test]
fn interrupted_update_claim_with_partial_label_removal_survives_key_shift() {
    let sandbox = crate::sandbox();
    let pair = setup_shifted_pair(&sandbox);
    pair.b
        .bead(["update", &pair.second, "--add-label", "urgent"]);

    let args = [
        "update",
        &pair.first,
        &pair.second,
        "--claim",
        "--remove-label",
        "urgent",
    ];
    let crashed = crashing_after_push(&pair.b, &args).run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);

    pair.a.bead(["sync"]);

    let mut json_args = vec!["--json"];
    json_args.extend_from_slice(&args);
    let retried = pair
        .b
        .cmd(json_args)
        .env("BEAD_FAILPOINTS", NO_REBUILD)
        .run();
    assert_eq!(retried.returncode(), 0, "{}", retried.stderr);
    let updated = parse_json(&retried.stdout).expect("JSON output");
    assert_eq!(updated[0]["uid"].as_str(), Some(pair.a_uid.as_str()));
    assert_eq!(updated[0]["id"].as_str(), Some(pair.second.as_str()));
    assert_eq!(updated[1]["uid"].as_str(), Some(pair.b_uid.as_str()));
    assert_eq!(updated[1]["id"].as_str(), Some(pair.third.as_str()));
    assert!(updated[1].get("labels").is_none(), "{updated:?}");
    assert!(pending_receipts(&pair.b).is_empty());

    let shown_x = pair.b.bead(["show", "--by-uid", &pair.x_uid]).unwrap();
    assert_eq!(shown_x[0]["id"].as_str(), Some(pair.first.as_str()));
    assert!(shown_x[0].get("claim").is_none(), "{shown_x:?}");
}

#[test]
fn corrupt_mismatched_or_unreadable_attempt_on_release_retry_keeps_receipt_and_fails() {
    let sandbox = crate::sandbox();
    let setup = setup_renumbered_children(&sandbox);
    setup.b.bead(["claim", &setup.first]);

    let crashed = crashing_after_push(&setup.b, &["release", &setup.first]).run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);

    setup.a.bead(["sync"]);
    setup.b.bead(["sync"]);

    let receipts = pending_receipts(&setup.b);
    assert_eq!(receipts.len(), 1, "{receipts:?}");
    let stem = receipts[0]
        .file_stem()
        .expect("receipt stem")
        .to_str()
        .expect("UTF-8 stem");
    let attempt = setup
        .b
        .store()
        .join("events")
        .join(setup.b.id())
        .join("claims")
        .join(format!("{stem}.json"));
    let original = std::fs::read(&attempt).expect("confirmed attempt bytes");

    // Both malformed bytes and a valid attempt copied from another filename must fail with
    // UNRESOLVED before retiring any receipt.
    let (bad_attempt, bad_receipt) =
        plant_matching_attempt(&setup.b, LATER_VALID_ID, b"not valid json\n");
    for planted in [&b"not valid json\n"[..], &original[..]] {
        std::fs::write(&bad_attempt, planted).expect("plant attempt");
        let failed = setup
            .b
            .cmd(["release", &setup.first, "--json"])
            .env("BEAD_FAILPOINTS", NO_REBUILD)
            .run();
        assert_eq!(failed.returncode(), 1, "{}", failed.stdout);
        assert_eq!(code(&failed), "UNRESOLVED", "{}", failed.stderr);
        assert_eq!(pending_receipts(&setup.b).len(), 2);
    }
    std::fs::remove_file(&bad_attempt).expect("remove planted attempt");
    std::fs::remove_file(&bad_receipt).expect("remove extra receipt");

    // Unreadable attempt path (replaced with a directory after merge_listing, right before
    // settle_before_build) must fail with IO naming the path and keep the receipt.
    let gate = Gate::new(&sandbox, "unreadable-attempt");
    let failpoints = format!("{NO_REBUILD};{}", gate.at("projection.read@nth(1)"));
    let (unreadable, met) = beside(
        || {
            setup
                .b
                .cmd(["release", &setup.first, "--json"])
                .env("BEAD_FAILPOINTS", &failpoints)
                .run()
        },
        |finished| {
            gate.meet(finished, || {
                std::fs::remove_file(&attempt).expect("remove attempt file");
                std::fs::create_dir(&attempt).expect("directory at attempt path");
            })
            .is_some()
        },
    );
    assert!(met, "projection.read gate must fire: {}", unreadable.stderr);
    assert_eq!(unreadable.returncode(), 1, "{}", unreadable.stdout);
    assert_eq!(code(&unreadable), "IO", "{}", unreadable.stderr);
    assert!(
        unreadable.stderr.contains(&attempt.display().to_string()),
        "{}",
        unreadable.stderr
    );
    assert_eq!(pending_receipts(&setup.b).len(), 1);

    // Restoring the attempt lets the retry answer with B (now p.2) and retire the receipt.
    std::fs::remove_dir(&attempt).expect("remove attempt dir");
    std::fs::write(&attempt, &original).expect("restore attempt");
    let recovered = setup
        .b
        .cmd(["release", &setup.first, "--json"])
        .env("BEAD_FAILPOINTS", NO_REBUILD)
        .run();
    assert_eq!(recovered.returncode(), 0, "{}", recovered.stderr);
    let released = parse_json(&recovered.stdout).expect("JSON output");
    assert_eq!(
        released[0]["uid"].as_str(),
        Some(setup.child_b_uid.as_str())
    );
    assert_eq!(released[0]["id"].as_str(), Some(setup.second.as_str()));
    assert_eq!(released[0]["title"].as_str(), Some("From B"));
    assert!(pending_receipts(&setup.b).is_empty());
}

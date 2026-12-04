//! A claim of an issue that something blocks succeeds as it did, and its text says what blocks it:
//! after the issues' lines, one line for each blocked issue naming its blockers, each with who
//! holds it or else its status, from `claim`, `update --claim` and `update --status in_progress`
//! alike. Before, the text read as any other claim's and only `--json` said `blocked`
//! (roll-yc9c); the JSON is as it was.

use beadroll_test_support::{Json, Machine, Sandbox, json};

use super::fixtures::{as_written, linked_record as issue, ok};

/// Machine `a`, its tracker `ex`: `ex-1`, which another thread holds; `ex-2`, waiting for it;
/// `ex-3`, waiting for it and for `ex-4`; `ex-4` and `ex-5`, which nothing blocks; `ex-6`, waiting
/// for the closed `ex-7`. With the owner of `ex-1`.
fn tracker(sandbox: &Sandbox) -> (Machine, String) {
    let a = Machine::new(sandbox, "a");
    let done = json!({"status": "closed", "closed_at": "2026-01-02T00:00:00Z"});
    let rows = [
        issue("ex-1", json!({}), &[], &[]),
        issue("ex-2", json!({}), &[], &["ex-1"]),
        issue("ex-3", json!({}), &[], &["ex-1", "ex-4"]),
        issue("ex-4", json!({}), &[], &[]),
        issue("ex-5", json!({}), &[], &[]),
        issue("ex-6", json!({}), &[], &["ex-7"]),
        issue("ex-7", done, &[], &[]),
    ];
    let rows = sandbox.records("issues.jsonl", &rows);
    a.bead(["init", "--prefix", "ex", "--import", rows.to_str().unwrap()]);
    let other = a.cmd(["claim", "ex-1"]).thread("another-thread").run();
    assert_eq!(other.returncode(), 0, "{}", other.stderr);
    let owner = a.show("ex-1")["claim"]["owner"]
        .as_str()
        .unwrap()
        .to_owned();
    (a, owner)
}

/// The lines `bead ARGS` printed on `machine`, which must succeed.
fn lines(machine: &Machine, args: &[&str]) -> Vec<String> {
    ok(machine, args).lines().map(str::to_owned).collect()
}

/// `key`'s claim on `machine` is this machine's default thread's first, confirmed by the remote.
fn assert_claimed_by_me(machine: &Machine, key: &str) {
    let claim = machine.show(key)["claim"].clone();
    let owner = claim["owner"].as_str().unwrap_or_default();
    assert!(owner.contains("a-thread-0001"), "{key}: {claim:?}");
    assert_eq!(claim["generation"], json!(1), "{key}");
    assert_eq!(claim["mode"], json!("online"), "{key}");
}

/// `bead claim` of an issue a `blocks` dependency holds back takes the claim, exit 0, and adds a
/// line naming the blocker and who holds it; the blocker's own claim is as it was.
#[test]
fn claiming_a_blocked_issue_succeeds_and_names_what_blocks_it() {
    let sandbox = crate::sandbox();
    let (a, owner) = tracker(&sandbox);
    assert_eq!(
        lines(&a, &["claim", "ex-2"]),
        [
            "Claimed ex-2: ex-2 (confirmed)".to_owned(),
            format!("ex-2 is blocked by ex-1 (held by {owner})"),
        ]
    );
    assert_claimed_by_me(&a, "ex-2");
    assert_eq!(a.show("ex-2")["status"], json!("in_progress"));
    assert_eq!(a.show("ex-1")["claim"]["owner"].as_str(), Some(&*owner));
    // said again of a claim already held, which is answered as claimed
    assert_eq!(lines(&a, &["claim", "ex-2"]).len(), 2);
}

/// `bead update --claim` and `bead update --status in_progress`, which claim too, add the same
/// line after theirs, each blocker with its holder or else its status.
#[test]
fn an_update_that_claims_a_blocked_issue_names_what_blocks_it() {
    let sandbox = crate::sandbox();
    let (a, owner) = tracker(&sandbox);
    assert_eq!(
        lines(&a, &["update", "ex-2", "--claim"]),
        [
            "Updated ex-2: ex-2".to_owned(),
            format!("ex-2 is blocked by ex-1 (held by {owner})"),
        ]
    );
    assert_claimed_by_me(&a, "ex-2");
    assert_eq!(
        lines(&a, &["update", "ex-3", "--status", "in_progress"]),
        [
            "Updated ex-3: ex-3".to_owned(),
            format!("ex-3 is blocked by ex-1 (held by {owner}), ex-4 (open)"),
        ]
    );
    assert_claimed_by_me(&a, "ex-3");
    // an update that claims nothing says nothing of what blocks the issue it changes
    assert_eq!(
        lines(&a, &["update", "ex-3", "--priority", "1"]),
        ["Updated ex-3: ex-3"]
    );
}

#[test]
fn a_blocker_note_identifies_a_provisional_claimant() {
    let sandbox = crate::sandbox();
    let (a, confirmed) = tracker(&sandbox);
    a.bead(["claim", "ex-4", "--offline"]);
    let blocker = a.show("ex-4");
    let provisional = blocker["provisional_claims"][0]["owner"].as_str().unwrap();
    let expected = format!(
        "ex-3 is blocked by ex-1 (held by {confirmed}), ex-4 (provisional claim by {provisional})"
    );
    assert!(lines(&a, &["claim", "ex-3", "--offline"]).contains(&expected));
}

#[test]
fn a_blocker_note_shows_confirmed_and_provisional_claimants_together() {
    let sandbox = crate::sandbox();
    let (a, _) = tracker(&sandbox);
    let b = Machine::new(&sandbox, "b");
    b.bead(["sync"]);
    a.bead(["claim", "ex-4"]);
    b.bead(["claim", "ex-4", "--offline"]);
    b.bead(["sync"]);
    a.bead(["sync"]);
    let blocker = a.show("ex-4");
    let held = blocker["claim"]["owner"].as_str().unwrap();
    let provisional = blocker["provisional_claims"][0]["owner"].as_str().unwrap();
    assert_ne!(held, provisional);
    let note = lines(&a, &["claim", "ex-3"]).pop().unwrap();
    assert!(
        note.ends_with(&format!(
            "ex-4 (held by {held}, provisional claim by {provisional})"
        )),
        "{note}"
    );
}

/// Several issues claimed in one command each get their line, after every issue's own, one for an
/// issue named twice and none for an issue nothing blocks.
#[test]
fn each_blocked_issue_of_several_claimed_at_once_gets_its_line() {
    let sandbox = crate::sandbox();
    let (a, owner) = tracker(&sandbox);
    assert_eq!(
        lines(&a, &["claim", "ex-3", "ex-5", "ex-2", "ex-3"]),
        [
            "Claimed ex-3: ex-3 (confirmed)".to_owned(),
            "Claimed ex-5: ex-5 (confirmed)".to_owned(),
            "Claimed ex-2: ex-2 (confirmed)".to_owned(),
            "Claimed ex-3: ex-3 (confirmed)".to_owned(),
            format!("ex-3 is blocked by ex-1 (held by {owner}), ex-4 (open)"),
            format!("ex-2 is blocked by ex-1 (held by {owner})"),
        ]
    );
    for key in ["ex-2", "ex-3", "ex-5"] {
        assert_claimed_by_me(&a, key);
    }
    assert_eq!(
        lines(&a, &["update", "ex-2", "ex-4", "ex-3", "--claim"]),
        [
            "Updated ex-2: ex-2".to_owned(),
            "Updated ex-4: ex-4".to_owned(),
            "Updated ex-3: ex-3".to_owned(),
            format!("ex-2 is blocked by ex-1 (held by {owner})"),
            // held by this thread now, as the line says of any holder
            format!(
                "ex-3 is blocked by ex-1 (held by {owner}), ex-4 (held by {})",
                a.show("ex-4")["claim"]["owner"].as_str().unwrap()
            ),
        ]
    );
}

#[test]
fn a_batch_of_descendants_names_the_shared_prerequisite_in_request_order() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let rows = [
        issue("ex-gate", json!({}), &[], &[]),
        issue("ex-root", json!({}), &[], &["ex-gate"]),
        issue("ex-left", json!({}), &["ex-root"], &[]),
        issue("ex-leaf", json!({}), &["ex-left"], &[]),
    ];
    let rows = sandbox.records("issues.jsonl", &rows);
    a.bead(["init", "--prefix", "ex", "--import", rows.to_str().unwrap()]);
    let output = lines(&a, &["claim", "ex-leaf", "ex-root", "ex-left", "ex-leaf"]);
    assert_eq!(
        &output[4..],
        [
            "ex-leaf is blocked by ex-gate (open)",
            "ex-root is blocked by ex-gate (open)",
            "ex-left is blocked by ex-gate (open)",
        ]
    );
}

/// A claim of an issue nothing blocks, one whose only prerequisite is closed included, is
/// answered with its own line alone, from `claim` and from the updates that claim.
#[test]
fn claiming_an_issue_nothing_blocks_adds_no_line() {
    let sandbox = crate::sandbox();
    let (a, _) = tracker(&sandbox);
    assert_eq!(
        lines(&a, &["claim", "ex-4"]),
        ["Claimed ex-4: ex-4 (confirmed)"]
    );
    assert_eq!(
        lines(&a, &["update", "ex-5", "--claim"]),
        ["Updated ex-5: ex-5"]
    );
    assert_eq!(
        lines(&a, &["update", "ex-6", "--status", "in_progress"]),
        ["Updated ex-6: ex-6"]
    );
    assert_eq!(a.show("ex-6")["blocked"], json!(false));
}

/// An epic claimed while its children are not done is blocked as `--json` has always said of it,
/// so its claim names them, as `bead blocked` lists them: the first five, and how many more there
/// are.
#[test]
fn a_claim_names_at_most_five_blockers_and_counts_the_rest() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let mut rows = vec![issue("ex-e", json!({"issue_type": "epic"}), &[], &[])];
    rows.extend((1..=7).map(|n| issue(&format!("ex-c{n}"), json!({}), &["ex-e"], &[])));
    let rows = sandbox.records("issues.jsonl", &rows);
    a.bead(["init", "--prefix", "ex", "--import", rows.to_str().unwrap()]);
    assert_eq!(
        lines(&a, &["claim", "ex-e"]),
        [
            "Claimed ex-e: ex-e (confirmed)",
            "ex-e is blocked by ex-c1 (open), ex-c2 (open), ex-c3 (open), ex-c4 (open), \
             ex-c5 (open) and 2 more (bead blocked)",
        ]
    );
    let blocked = a.bead(["blocked"]).expect("a list");
    assert_eq!(
        blocked[0]["blocked_by"].as_array().map(<[Json]>::len),
        Some(7)
    );
    a.bead(["close", "ex-c1", "ex-c2"]);
    assert_eq!(
        lines(&a, &["claim", "ex-e"])[1],
        "ex-e is blocked by ex-c3 (open), ex-c4 (open), ex-c5 (open), ex-c6 (open), ex-c7 (open)"
    );
}

/// `--json` is as it was: the claim of a blocked issue is one document on standard output, each
/// issue the detail `show` gives of it, `blocked` true among its members, and nothing naming the
/// blockers that the detail did not already carry.
#[test]
fn the_json_of_a_blocked_claim_is_the_detail_show_gives() {
    let sandbox = crate::sandbox();
    let (a, _) = tracker(&sandbox);
    let claimed = a.bead(["claim", "ex-2", "ex-4"]).expect("the claims");
    let shown = Json::Array(vec![a.show("ex-2"), a.show("ex-4")]);
    assert_eq!(as_written(&claimed), as_written(&shown));
    assert_eq!(claimed[0]["blocked"], json!(true));
    assert_eq!(claimed[1]["blocked"], json!(false));
    for args in [
        &["update", "ex-3", "--claim"][..],
        &["update", "ex-3", "--status", "in_progress"],
    ] {
        let updated = a.bead(args).expect("the update");
        let shown = Json::Array(vec![a.show("ex-3")]);
        assert_eq!(as_written(&updated), as_written(&shown), "{args:?}");
        assert_eq!(updated[0]["blocked"], json!(true), "{args:?}");
    }
}

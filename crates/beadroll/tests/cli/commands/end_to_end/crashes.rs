//! Crashes: a claim that stopped before its push, or after it with the acknowledgement lost (the
//! crash hooks any bead under test has: `BEAD_TEST_CRASH_BEFORE_PUSH` exits with status 98,
//! `BEAD_TEST_CRASH_AFTER_PUSH` with 99), and an append torn halfway through.

use std::fs::OpenOptions;
use std::io::Write as _;

use beadroll_store::glob_ending;
use beadroll_test_support::{Gate, Json, Machine, beside, parse_json, segments};

use super::{column, owner, settle, two_machines};

/// The hook that stops a claim after the remote took its push, before bead hears back.
const CRASH_AFTER_PUSH: &str = "BEAD_TEST_CRASH_AFTER_PUSH";

/// A claim the remote accepted but never acknowledged is not counted until a retry finds it
/// there; the retry claims nothing again, and every machine sees the same owner.
#[test]
fn lost_acknowledgement_is_recovered_on_retry() {
    let sandbox = crate::sandbox();
    let (a, b, x, _) = two_machines(&sandbox);
    // the remote accepted; a never heard back
    let crashed = a.cmd(["claim", &x]).env(CRASH_AFTER_PUSH, "1").run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
    assert!(a.show(&x).get("claim").is_none());
    let again = a.bead(["claim", &x]).unwrap()[0]["claim"].clone();
    assert_eq!(again["generation"].as_i64(), Some(1));
    let ops = column(&a.bead(["log", &x]).unwrap(), "op");
    let claims = ops.iter().filter(|op| op.as_str() == Some("claim"));
    assert_eq!(claims.count(), 1, "{ops:?}"); // found, not repeated
    b.bead(["sync"]);
    assert_eq!(b.show(&x)["claim"]["owner"], again["owner"]);
}

/// After a claim's acknowledgement is lost, the claim shows as unconfirmed and later work appends
/// after it; the next sync has nothing to pull, since the remote already had the claim, and finds
/// the claim the other machine sees, with no fork in the journal.
#[test]
fn local_work_after_a_lost_acknowledgement_does_not_fork_the_journal() {
    let sandbox = crate::sandbox();
    let (a, b, x, _) = two_machines(&sandbox);
    let crashed = a.cmd(["claim", &x]).env(CRASH_AFTER_PUSH, "1").run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
    // not counted until the remote confirms it
    assert!(a.show(&x).get("claim").is_none());
    let claims = a.bead(["claims"]).unwrap();
    assert_eq!(
        claims["claims"][0]["state"].as_str(),
        Some("unconfirmed claim")
    );
    // appends after the claim, no gap
    a.bead(["comments", "add", &x, "work continues before anyone syncs"]);
    b.bead(["sync"]);
    let accepted = b.show(&x)["claim"].clone();
    // nothing to pull: the remote already had our claim
    assert_eq!(a.bead(["sync"]).unwrap()["pulled"].as_i64(), Some(0));
    assert_eq!(a.show(&x)["claim"], accepted);
    settle(&[&a, &b]);
    let comments = column(&b.show(&x)["comments"], "text");
    assert_eq!(comments, [Json::from("work continues before anyone syncs")]);
}

/// An update made while a claim of this machine awaits the remote answers with the issue as `show`
/// gives it, the unconfirmed claim listed, from the state its write left (roll-lqjj.29) as from the
/// store read again.
#[test]
fn an_update_answers_with_the_unconfirmed_claim_as_show_does() {
    let sandbox = crate::sandbox();
    let (a, _, x, _) = two_machines(&sandbox);
    let crashed = a.cmd(["claim", &x]).env(CRASH_AFTER_PUSH, "1").run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
    let updated = a.bead(["update", &x, "--title", "Retitled", "--offline"]);
    let updated = updated.unwrap()[0].clone();
    assert_eq!(updated["title"].as_str(), Some("Retitled"));
    assert_eq!(column(&updated["unconfirmed"], "op"), [Json::from("claim")]);
    assert_eq!(updated, a.show(&x));
}

/// A claim that stopped after writing its attempt as pending, before pushing it, leaves no false
/// owner: the remote was never claimed, so another machine's claim succeeds, the stopped
/// machine's next sync finds no integrity problem, and it agrees on the new owner.
#[test]
fn a_claim_stopped_before_its_push_leaves_no_false_owner() {
    let sandbox = crate::sandbox();
    let (a, b, x, _) = two_machines(&sandbox);
    // written as pending, never pushed
    let crashed = a
        .cmd(["claim", &x])
        .env("BEAD_TEST_CRASH_BEFORE_PUSH", "1")
        .run();
    assert_eq!(crashed.returncode(), 98, "{}", crashed.stderr);
    assert!(a.show(&x).get("claim").is_none());
    let claimed = b.bead(["claim", &x]).unwrap();
    // the remote was never claimed
    assert!(owner(&claimed[0]).contains("b-thread"), "{claimed:?}");
    assert_eq!(a.bead(["sync"]).unwrap()["integrity"].as_i64(), Some(0));
    settle(&[&a, &b]);
    let issue = a.show(&x);
    assert!(owner(&issue).contains("b-thread"), "{issue:?}");
}

/// The ids of the attempts `machine` has pending: written, and not yet found on the remote.
fn pending_attempts(machine: &Machine) -> Vec<Json> {
    let files = glob_ending(&machine.store().join("pending"), ".json");
    let stems = files.iter().map(|path| path.file_stem().unwrap().to_str());
    stems.map(|id| Json::from(id.unwrap())).collect()
}

/// A sync whose fetch read the remote before a claim of this machine landed there, the claim's
/// acknowledgement lost, settles that claim against the head as it is under the store lock, not
/// the one it fetched: its first round confirms the claim, which stands everywhere. Settled against
/// the head it fetched, which lacks the claim, the round would push a fence that the remote refuses,
/// the claim being on it already, and only a second round would confirm the claim.
#[test]
fn a_sync_that_fetched_before_a_lost_acknowledgement_confirms_it_in_its_first_round() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let x = a.bead(["create", "Issue X"]).unwrap()["id"].clone();
    let x = x.as_str().unwrap();
    a.bead(["sync"]);
    let b = Machine::new(&sandbox, "b");
    b.bead(["sync"]);
    let head = || {
        let head = sandbox.origin_git(["rev-parse", "refs/beads/journal"]);
        head.trim().to_owned()
    };
    let fetched = Gate::new(&sandbox, "fetched");
    let failpoints = fetched.at("fetch.fetched");
    let (synced, met) = beside(
        || {
            let sync = a.cmd(["sync", "--json"]).thread("a-sync");
            sync.env("BEAD_FAILPOINTS", &failpoints).run()
        },
        |finished| {
            fetched.meet(finished, || {
                // the sync has fetched, before taking the lock: the head it fetched is this one
                let stale = head();
                let claim = a.cmd(["claim", x]).env(CRASH_AFTER_PUSH, "1");
                let crashed = claim.thread("a-claimer").run(); // accepted, unacknowledged
                (stale, head(), crashed, pending_attempts(&a))
            })
        },
    );
    let (stale, claimed, crashed, attempts) = met.expect("the sync never reached its fetch");
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
    // the claim landed after the sync's fetch: the head the sync goes on with is stale
    assert_ne!(stale, claimed);
    assert_eq!(attempts.len(), 1, "{attempts:?}");
    assert_eq!(synced.returncode(), 0, "{}", synced.stderr);
    let report = parse_json(&synced.stdout).expect("the sync's report");
    // settled against the head the lock found: confirmed by the first round, with no fence over it
    assert_eq!(report["attempts"].as_i64(), Some(1), "{report:?}");
    assert_eq!(report["confirmed"], Json::Array(attempts), "{report:?}");
    assert_eq!(report["tip"].as_str(), Some(claimed.as_str()), "{report:?}");
    assert!(pending_attempts(&a).is_empty());
    b.bead(["sync"]);
    let issue = b.show(x);
    // the accepted claim stands everywhere
    assert!(owner(&issue).contains("a-claimer"), "{issue:?}");
    assert_eq!(a.show(x)["claim"], issue["claim"]);
}

/// The torn tail a crash leaves halfway through an append is skipped by readers, and set aside
/// before the next write appends, kept for diagnosis.
#[test]
fn an_interrupted_append_is_repaired_before_the_next_write() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["create", "complete record"]);
    let segment = segments(&a.store()).remove(0);
    let mut file = OpenOptions::new().append(true).open(&segment).unwrap();
    // a crash mid-write
    let torn = br#"{"v": 1, "id": "01a0c450-0000-7000-8000-00000000"#;
    file.write_all(torn).unwrap();
    drop(file);
    // readers skip the torn tail
    assert_eq!(a.bead(["list"]).unwrap()["total"].as_i64(), Some(1));
    a.bead(["create", "written after the interruption"]);
    // and the next write did not poison the file
    assert_eq!(a.bead(["list"]).unwrap()["total"].as_i64(), Some(2));
    let folder = std::fs::read_dir(segment.parent().unwrap()).unwrap();
    let names: Vec<String> = folder
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    // the fragment is kept for diagnosis
    assert!(
        names.iter().any(|name| name.contains(".torn-")),
        "{names:?}"
    );
}

use std::fs::OpenOptions;
use std::io::Write as _;

use beadroll_store::glob_ending;
use beadroll_test_support::{Gate, Json, Machine, beside, parse_json, segments};

use super::{TwoMachines, column, owner, settle, two_machines};

const CRASH_AFTER_PUSH: &str = "BEAD_TEST_CRASH_AFTER_PUSH";

#[test]
fn lost_acknowledgement_is_recovered_on_retry() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, x, .. } = two_machines(&sandbox);
    let crashed = a.cmd(["claim", &x]).env(CRASH_AFTER_PUSH, "1").run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
    assert!(a.show(&x).get("claim").is_none());
    let again = a.bead(["claim", &x]).unwrap()[0]["claim"].clone();
    assert_eq!(again["generation"].as_i64(), Some(1));
    let ops = column(&a.bead(["log", &x]).unwrap(), "op");
    let claims = ops.iter().filter(|op| op.as_str() == Some("claim"));
    assert_eq!(claims.count(), 1, "{ops:?}");
    b.bead(["sync"]);
    assert_eq!(b.show(&x)["claim"]["owner"], again["owner"]);
}

#[test]
fn local_work_after_a_lost_acknowledgement_does_not_fork_the_journal() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, x, .. } = two_machines(&sandbox);
    let crashed = a.cmd(["claim", &x]).env(CRASH_AFTER_PUSH, "1").run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
    assert!(a.show(&x).get("claim").is_none());
    let claims = a.bead(["claims"]).unwrap();
    assert_eq!(
        claims["claims"][0]["state"].as_str(),
        Some("unconfirmed claim")
    );
    a.bead(["comments", "add", &x, "work continues before anyone syncs"]);
    b.bead(["sync"]);
    let accepted = b.show(&x)["claim"].clone();
    assert_eq!(a.bead(["sync"]).unwrap()["pulled"].as_i64(), Some(0));
    assert_eq!(a.show(&x)["claim"], accepted);
    settle(&[&a, &b]);
    let comments = column(&b.show(&x)["comments"], "text");
    assert_eq!(comments, [Json::from("work continues before anyone syncs")]);
}

#[test]
fn an_update_answers_with_the_unconfirmed_claim_as_show_does() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, x, .. } = two_machines(&sandbox);
    let crashed = a.cmd(["claim", &x]).env(CRASH_AFTER_PUSH, "1").run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
    let updated = a.bead(["update", &x, "--title", "Retitled", "--offline"]);
    let updated = updated.unwrap()[0].clone();
    assert_eq!(updated["title"].as_str(), Some("Retitled"));
    assert_eq!(column(&updated["unconfirmed"], "op"), [Json::from("claim")]);
    assert_eq!(updated, a.show(&x));
}

#[test]
fn a_claim_stopped_before_its_push_leaves_no_false_owner() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, x, .. } = two_machines(&sandbox);
    let crashed = a
        .cmd(["claim", &x])
        .env("BEAD_TEST_CRASH_BEFORE_PUSH", "1")
        .run();
    assert_eq!(crashed.returncode(), 98, "{}", crashed.stderr);
    assert!(a.show(&x).get("claim").is_none());
    let claimed = b.bead(["claim", &x]).unwrap();
    assert!(owner(&claimed[0]).contains("b-thread"), "{claimed:?}");
    assert_eq!(a.bead(["sync"]).unwrap()["integrity"].as_i64(), Some(0));
    settle(&[&a, &b]);
    let issue = a.show(&x);
    assert!(owner(&issue).contains("b-thread"), "{issue:?}");
}

fn pending_attempts(machine: &Machine) -> Vec<Json> {
    let files = glob_ending(&machine.store().join("pending"), ".json");
    let stems = files.iter().map(|path| path.file_stem().unwrap().to_str());
    stems.map(|id| Json::from(id.unwrap())).collect()
}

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
                let stale = head();
                let claim = a.cmd(["claim", x]).env(CRASH_AFTER_PUSH, "1");
                let crashed = claim.thread("a-claimer").run();
                (stale, head(), crashed, pending_attempts(&a))
            })
        },
    );
    let (stale, claimed, crashed, attempts) = met.expect("the sync never reached its fetch");
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
    assert_ne!(stale, claimed);
    assert_eq!(attempts.len(), 1, "{attempts:?}");
    assert_eq!(synced.returncode(), 0, "{}", synced.stderr);
    let report = parse_json(&synced.stdout).expect("the sync's report");
    assert_eq!(report["attempts"].as_i64(), Some(1), "{report:?}");
    assert_eq!(report["confirmed"], Json::Array(attempts), "{report:?}");
    assert_eq!(report["tip"].as_str(), Some(claimed.as_str()), "{report:?}");
    assert!(pending_attempts(&a).is_empty());
    b.bead(["sync"]);
    let issue = b.show(x);
    assert!(owner(&issue).contains("a-claimer"), "{issue:?}");
    assert_eq!(a.show(x)["claim"], issue["claim"]);
}

#[test]
fn an_interrupted_append_is_repaired_before_the_next_write() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["create", "complete record"]);
    let segment = segments(&a.store()).remove(0);
    let mut file = OpenOptions::new().append(true).open(&segment).unwrap();
    let torn = br#"{"v": 1, "id": "01a0c450-0000-7000-8000-00000000"#;
    file.write_all(torn).unwrap();
    drop(file);
    assert_eq!(a.bead(["list"]).unwrap()["total"].as_i64(), Some(1));
    a.bead(["create", "written after the interruption"]);
    assert_eq!(a.bead(["list"]).unwrap()["total"].as_i64(), Some(2));
    let folder = std::fs::read_dir(segment.parent().unwrap()).unwrap();
    let names: Vec<String> = folder
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(
        names.iter().any(|name| name.contains(".torn-")),
        "{names:?}"
    );
}

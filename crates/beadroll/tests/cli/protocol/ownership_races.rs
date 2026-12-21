use std::sync::Barrier;

use crate::commands::fixtures::set_stamps;
use beadroll_test_support::{
    Json, Machine, Run, Sandbox, code, json, json_member, parse_json, pool_map,
};

fn set_up(sandbox: &Sandbox) -> (Machine, String) {
    set_up_with(sandbox, Machine::new)
}

fn set_up_with(sandbox: &Sandbox, make: fn(&Sandbox, &str) -> Machine) -> (Machine, String) {
    crate::fixtures::published_issue(sandbox, make, "root-a", "root", "ownership check")
}

fn settle(machines: &[&Machine], key: &str) -> Json {
    beadroll_test_support::sync_two_rounds(machines, |machine| {
        let report = machine.expect_json(["sync"]);
        assert_eq!(
            report["forked_journals"],
            Json::Array(Vec::new()),
            "{report:?}"
        );
        assert_eq!(report["waiting_events"].as_i64(), Some(0), "{report:?}");
    });
    let expected = machines[0].show(key);
    for machine in &machines[1..] {
        assert_eq!(machine.show(key), expected, "{} disagrees", machine.name());
    }
    expected
}

fn claim_of(run: &Run) -> Json {
    let printed = parse_json(&run.stdout)
        .unwrap_or_else(|error| panic!("bead printed no JSON ({error}): {}", run.stdout));
    json_member(&printed[0], "claim").clone()
}

fn race(runs: &[(&Machine, &[&str])]) -> Vec<Run> {
    let start = Barrier::new(runs.len());
    pool_map(runs.len(), runs, |&(machine, args)| {
        start.wait();
        machine.run(args)
    })
}

#[test]
fn six_simultaneous_claims_have_one_winner() {
    let sandbox = crate::sandbox();
    let (a, key) = set_up(&sandbox);
    let others: Vec<Machine> = (0..5)
        .map(|n| Machine::new(&sandbox, &format!("root-{n}")).synced())
        .collect();
    let machines: Vec<&Machine> = std::iter::once(&a).chain(&others).collect();
    let claim = ["claim", key.as_str(), "--json"];
    let runs: Vec<(&Machine, &[&str])> = machines.iter().map(|&m| (m, &claim[..])).collect();
    let results = race(&runs);
    let mut codes: Vec<i32> = results.iter().map(Run::returncode).collect();
    codes.sort_unstable();
    assert_eq!(codes, [0, 1, 1, 1, 1, 1], "{results:?}");
    for result in &results {
        if result.returncode() != 0 {
            result.assert_error_code("ALREADY_CLAIMED");
        }
    }
    let won = results
        .iter()
        .find(|r| r.returncode() == 0)
        .expect("a winner");
    let winner = claim_of(won);
    assert_eq!(json_member(&settle(&machines, &key), "claim"), &winner);
}

fn synced_pair(sandbox: &Sandbox) -> (Machine, Machine, String) {
    let (a, key) = set_up(sandbox);
    let b = Machine::new(sandbox, "root-b").synced();
    (a, b, key)
}

#[test]
fn claim_racing_release_matches_accepted_outcome() {
    let sandbox = crate::sandbox();
    let (a, b, key) = synced_pair(&sandbox);
    let claimed = a.expect_json(["claim", &key]);
    let first = json_member(&claimed[0], "claim");
    let generation = first["generation"].as_i64().expect("a generation");
    let raced = race(&[
        (&a, &["release", &key, "--json"]),
        (&b, &["claim", &key, "--json"]),
    ]);
    let (released, claim) = (&raced[0], &raced[1]);
    released.assert_ok();
    let issue = settle(&[&a, &b], &key);
    if claim.returncode() != 0 {
        claim.assert_error_code("ALREADY_CLAIMED");
        assert!(issue.get("claim").is_none(), "{issue:?}");
    } else {
        let held = json_member(&issue, "claim");
        assert_eq!(json_member(held, "id"), json_member(&claim_of(claim), "id"));
        assert_eq!(held["generation"].as_i64(), Some(generation + 1));
    }
}

#[test]
fn two_takeovers_are_serial_and_generation_increases() {
    let sandbox = crate::sandbox();
    let (a, b, key) = synced_pair(&sandbox);
    let c = Machine::new(&sandbox, "root-c").synced();
    a.bead(["claim", &key]);
    let takeover = ["takeover", key.as_str(), "--reason", "synthetic", "--json"];
    let results = race(&[(&b, &takeover), (&c, &takeover)]);
    let codes: Vec<i32> = results.iter().map(Run::returncode).collect();
    assert_eq!(codes, [0, 0], "{results:?}");
    let claims: Vec<Json> = results.iter().map(claim_of).collect();
    let mut generations: Vec<i64> = claims
        .iter()
        .map(|claim| claim["generation"].as_i64().expect("a generation"))
        .collect();
    generations.sort_unstable();
    assert_eq!(generations, [2, 3]);
    let last = claims
        .iter()
        .find(|claim| claim["generation"].as_i64() == Some(3));
    let last = last.expect("the generation 3 claim");
    assert_eq!(json_member(&settle(&[&a, &b, &c], &key), "claim"), last);
}

#[test]
fn takeover_racing_release_ends_at_new_owner() {
    let sandbox = crate::sandbox();
    let (a, b, key) = synced_pair(&sandbox);
    a.bead(["claim", &key]);
    let raced = race(&[
        (&a, &["release", &key, "--json"]),
        (&b, &["takeover", &key, "--reason", "synthetic", "--json"]),
    ]);
    let (released, taken) = (&raced[0], &raced[1]);
    taken.assert_ok();
    if released.returncode() != 0 {
        released.assert_error_code("NOT_OWNER");
    }
    let settled = settle(&[&a, &b], &key);
    let held = json_member(&settled, "claim");
    assert_eq!(json_member(held, "id"), json_member(&claim_of(taken), "id"));
    assert_eq!(held["generation"].as_i64(), Some(2));
}

#[test]
fn forced_close_tombstone_and_reopen_generation() {
    let sandbox = crate::sandbox();
    let (a, b, key) = synced_pair(&sandbox);
    a.bead(["claim", &key]);
    b.sync();
    b.bead(["close", &key, "--force"]);
    a.run_json(["claim", &key]).assert_error_code("VALIDATION");
    let issue = a.show(&key);
    assert!(issue.get("claim").is_none(), "{issue:?}");
    a.bead(["reopen", &key]);
    let claimed = a.expect_json(["claim", &key]);
    assert_eq!(claimed[0]["claim"]["generation"].as_i64(), Some(2));
    a.bead(["release", &key]);
    a.bead(["delete", &key]);
    a.run_json(["claim", &key]).assert_error_code("VALIDATION");
}

#[test]
fn provisional_release_and_same_thread_online_upgrade() {
    let sandbox = crate::sandbox();
    let (a, key) = set_up(&sandbox);
    a.bead(["claim", &key, "--offline"]);
    a.bead(["release", &key, "--offline"]);
    let issue = a.show(&key);
    assert_eq!(issue["status"].as_str(), Some("open"));
    assert!(issue.get("provisional_claims").is_none(), "{issue:?}");
    a.bead(["claim", &key, "--offline"]);
    let claimed = a.expect_json(["claim", &key]);
    let issue = &claimed[0];
    assert_eq!(issue["claim"]["generation"].as_i64(), Some(1));
    assert!(issue.get("provisional_claims").is_none(), "{issue:?}");
}

#[test]
fn sync_names_an_offline_claim_that_lost_until_it_is_dropped() {
    let sandbox = crate::sandbox();
    let (a, key) = set_up(&sandbox);
    a.sync();
    let b = Machine::new(&sandbox, "winner").synced();
    a.bead(["claim", &key, "--offline"]);
    let before = a.expect_json(["sync"]);
    assert!(before.get("offline_claims_lost").is_none(), "{before:?}");
    b.sync();
    b.bead(["claim", &key]);
    let holder = b.show(&key)["claim"]["owner"].as_str().unwrap().to_owned();

    let synced = a.expect_json(["sync"]);
    assert_eq!(
        synced["offline_claims_lost"],
        json!([{"id": (key.as_str()), "owner": (holder.as_str())}])
    );
    let told = a.run(["sync"]);
    told.assert_ok();
    assert!(
        told.stdout.contains(&format!(
            "{key} is held by {holder}: your offline claim did not win (drop it: bead release {key})"
        )),
        "{}",
        told.stdout
    );
    let winner = b.expect_json(["sync"]);
    assert!(winner.get("offline_claims_lost").is_none(), "{winner:?}");

    a.bead(["release", &key]);
    let after = a.expect_json(["sync"]);
    assert!(after.get("offline_claims_lost").is_none(), "{after:?}");
}

fn claimed_by_owner(sandbox: &Sandbox) -> (Machine, String) {
    let (a, key) = set_up(sandbox);
    a.cmd(["claim", &key]).thread("owner-thread").json();
    (a, key)
}

#[track_caller]
fn assert_status_refused(a: &Machine, key: &str, status: &str) {
    let update = ["update", key, "--status", status, "--json"];
    let changed = a.cmd(update).thread("other-thread").run();
    assert_eq!(
        code(&changed),
        "CLAIMED_BY_OTHER",
        "{status}: {}",
        changed.stdout
    );
}

#[test]
fn nonowner_cannot_bypass_close_guard_with_status_update() {
    let sandbox = crate::sandbox();
    let (a, key) = claimed_by_owner(&sandbox);
    let close = a.cmd(["close", &key]).thread("other-thread").run_json();
    close.assert_error_code("CLAIMED_BY_OTHER");
    assert_status_refused(&a, &key, "closed");
    let shown = a.show(&key);
    assert_ne!(shown["status"], Json::from("closed"), "{shown:?}");
    assert!(shown.get("claim").is_some(), "{shown:?}");
}

#[test]
fn claimed_issue_is_not_ready_after_nonowner_status_update() {
    let sandbox = crate::sandbox();
    let (a, key) = claimed_by_owner(&sandbox);
    assert_status_refused(&a, &key, "open");
    assert!(
        !a.ready().contains(&key),
        "ready offers an issue that still has a confirmed owner"
    );
}

#[test]
fn clock_moves_back_but_later_observed_edit_settles_register() {
    let sandbox = crate::sandbox();
    let (a, key) = set_up_with(&sandbox, crate::this_build);
    a.bead(["update", &key, "--priority", "0"]);
    let behind = ("BEAD_FAILPOINTS", "clock@always=offset(-1d)");
    let update = a.cmd(["update", &key, "--priority", "4", "--json"]);
    let p = update.env(behind.0, behind.1).run();
    p.assert_ok();
    let issue = a.show(&key);
    assert_eq!(issue["priority"].as_i64(), Some(4), "{issue:?}");
    assert!(issue.get("conflicts").is_none(), "{issue:?}");
    let stamps = set_stamps(&a, &key);
    assert!(
        matches!(stamps[..], [seen, behind] if seen - behind > 23 * 3600 * 1000),
        "{stamps:?}"
    );
}

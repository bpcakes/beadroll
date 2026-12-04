//! Claims: exclusive online, provisional offline, lasting until release, close or takeover, and
//! leaving no trace when refused.

use beadroll_test_support::{Json, Machine, code, git, json, json_id, path_text, pool_map};

use super::{column, length, owner, settle, sorted_codes, two_machines};

/// `(id, state, generation)` of every claim `bead claims` lists on `machine`.
fn claim_rows(machine: &Machine) -> Vec<(Json, Json, Json)> {
    let listed = machine.bead(["claims"]).unwrap();
    let claims = listed["claims"].as_array().unwrap();
    let row = |c: &Json| (c["id"].clone(), c["state"].clone(), c["generation"].clone());
    claims.iter().map(row).collect()
}

/// An online claim is exclusive across machines: another machine's claim is refused without a
/// sync by hand, and that machine then sees the owner; of two claims made at the same instant
/// through `update --status in_progress`, one wins, and the refused one leaves no trace in the
/// journal.
#[test]
fn online_claim_is_exclusive_across_machines() {
    let sandbox = crate::sandbox();
    let (a, b, x, y) = two_machines(&sandbox);
    let first = a.bead(["claim", &x]).unwrap()[0]["claim"].clone();
    assert_eq!(first["generation"].as_i64(), Some(1));
    let refused = b.run(["claim", &x, "--json"]);
    assert_eq!(code(&refused), "ALREADY_CLAIMED"); // b never synced by hand
    assert_eq!(b.show(&x)["claim"]["owner"], first["owner"]);
    // The same instant, from two machines, the way agents usually claim.
    let attempts = pool_map(2, &[&a, &b], |m| {
        m.run(["update", &y, "--status", "in_progress", "--json"])
    });
    assert_eq!(sorted_codes(&attempts), [0, 1]);
    let refused = attempts.iter().find(|p| p.returncode() != 0).unwrap();
    assert_eq!(code(refused), "ALREADY_CLAIMED");
    settle(&[&a, &b]);
    assert_eq!(a.show(&y)["claim"], b.show(&y)["claim"]);
    // the refused attempt left no trace in the journal
    assert!(a.show(&y).get("lost_claims").is_none());
}

/// A claim lasts until its owner releases the issue or closes it: nobody else may close or release
/// it, a release opens the issue again and the next claim is the next generation, and a close
/// ends it everywhere. An issue cannot be created already in progress.
#[test]
fn claim_lasts_until_its_owner_releases_or_closes_it() {
    let sandbox = crate::sandbox();
    let (a, b, x, _) = two_machines(&sandbox);
    let shortcut = a.run(["create", "shortcut", "--status", "in_progress", "--json"]);
    assert_eq!(code(&shortcut), "VALIDATION");
    a.bead(["claim", &x]);
    assert_eq!(claim_rows(&b), []);
    b.bead(["sync"]);
    let confirmed = (
        Json::from(x.as_str()),
        Json::from("confirmed"),
        Json::from(1),
    );
    assert_eq!(claim_rows(&b), [confirmed]);
    assert_eq!(code(&b.run(["close", &x, "--json"])), "CLAIMED_BY_OTHER");
    assert_eq!(code(&b.run(["release", &x, "--json"])), "NOT_OWNER");
    a.bead(["release", &x, "--reason", "parking it"]);
    assert_eq!(a.show(&x)["status"].as_str(), Some("open"));
    let claimed = b.bead(["claim", &x]).unwrap();
    assert_eq!(claimed[0]["claim"]["generation"].as_i64(), Some(2));
    b.bead(["close", &x, "--reason", "done"]);
    settle(&[&a, &b]);
    for machine in [&a, &b] {
        assert_eq!(machine.show(&x)["status"].as_str(), Some("closed"));
        let claims = machine.bead(["claims"]).unwrap();
        assert_eq!(claims["claims"], Json::Array(Vec::new()));
    }
}

/// `update --status open` on an issue you hold ends your claim as `bead reopen` does, and publishes
/// that at once, as a close does: the other machine's next sync sees neither held.
#[test]
fn update_to_open_ends_your_claim_as_reopen_does() {
    let sandbox = crate::sandbox();
    let (a, b, x, y) = two_machines(&sandbox);
    a.bead(["claim", &x]);
    a.bead(["claim", &y]);
    let updated = a.run(["update", &x, "--status", "open", "--json"]);
    assert_eq!(updated.returncode(), 0, "{}", updated.stderr);
    a.bead(["reopen", &y]);
    assert!(
        a.bead(["info"]).unwrap().get("unpublished").is_none(),
        "not published at once"
    );
    b.bead(["sync"]);
    for machine in [&a, &b] {
        for key in [&x, &y] {
            let shown = machine.show(key);
            assert!(shown.get("claim").is_none(), "{key} still held: {shown:?}");
            assert_eq!(shown["status"].as_str(), Some("open"), "{key}");
        }
    }
}

/// The reason given to `release` is recorded for a provisional claim as for a confirmed one: the
/// release's event holds it, and `recap` shows it.
#[test]
fn releasing_a_provisional_claim_keeps_its_reason() {
    let sandbox = crate::sandbox();
    let (a, _b, x, _) = two_machines(&sandbox);
    a.bead(["claim", &x, "--offline"]);
    let released = a.run([
        "release",
        &x,
        "--reason",
        "parked for now",
        "--offline",
        "--json",
    ]);
    assert_eq!(released.returncode(), 0, "{}", released.stderr);
    let recap = a.bead(["recap"]).expect("a recap");
    let events = recap["workspaces"][0]["events"]
        .as_array()
        .expect("its events");
    let release = (events.iter())
        .find(|event| event["op"] == Json::from("release"))
        .expect("the release");
    let summary = release["summary"].as_str().unwrap_or_default();
    assert!(summary.contains("parked for now"), "{release:?}");
}

/// An issue named twice is claimed once and released once: the answer names it as often as it was
/// named, as `show X X` does, but one claim and one release are written, as `close X X` closes it
/// once.
#[test]
fn an_issue_named_twice_is_claimed_and_released_once() {
    let sandbox = crate::sandbox();
    let (a, _b, x, _) = two_machines(&sandbox);
    let claimed = a.bead(["claim", &x, &x]).expect("the claims");
    assert_eq!(
        claimed.as_array().map(<[Json]>::len),
        Some(2),
        "{claimed:?}"
    );
    assert_eq!(
        claimed[0]["claim"]["generation"].as_i64(),
        Some(1),
        "{claimed:?}"
    );
    a.bead(["release", &x, &x]);
    let log = a.bead(["log", &x, "--limit", "0"]).expect("a log");
    let ops: Vec<&str> = (log.as_array().expect("a list").iter())
        .filter_map(|event| event["op"].as_str())
        .collect();
    assert_eq!(
        ops.iter().filter(|op| **op == "claim").count(),
        1,
        "{ops:?}"
    );
    assert_eq!(
        ops.iter().filter(|op| **op == "release").count(),
        1,
        "{ops:?}"
    );
}

/// A claim refused after its fetch took in another machine's events leaves nothing of them counted
/// as this machine's to publish: no "not yet published" for what the remote already holds, while
/// this machine's own offline write is still counted.
#[test]
fn a_refused_claim_counts_nothing_it_fetched_as_unpublished() {
    let sandbox = crate::sandbox();
    let (a, b, x, _) = two_machines(&sandbox);
    let unpublished = |machine: &Machine| {
        let info = machine.bead(["info"]).expect("bead info prints a record");
        info.get("unpublished").and_then(Json::as_i64).unwrap_or(0)
    };
    a.bead(["claim", &x]);
    let refused = b.run(["claim", &x, "--json"]);
    assert_eq!(code(&refused), "ALREADY_CLAIMED", "{}", refused.stderr);
    assert_eq!(
        unpublished(&b),
        0,
        "what the refused claim fetched counts as b's"
    );
    b.bead(["create", "only here", "--offline"]);
    a.bead(["comments", "add", &x, "more of a's"]);
    let again = b.run(["claim", &x, "--json"]);
    assert_eq!(code(&again), "ALREADY_CLAIMED", "{}", again.stderr);
    assert_eq!(
        unpublished(&b),
        1,
        "b's own offline write is no longer counted"
    );
}

/// A claim of an issue its owner already holds goes through and writes nothing, so nothing is
/// pushed; what its fetch took in of another machine's is not counted as this machine's to publish
/// either, and the answer has no "not yet published" line for what the remote already holds.
#[test]
fn a_claim_already_held_counts_nothing_it_fetched_as_unpublished() {
    let sandbox = crate::sandbox();
    let (a, b, x, y) = two_machines(&sandbox);
    a.bead(["claim", &x]);
    b.bead(["claim", &y]);
    b.bead(["comments", "add", &y, "b's own"]);
    let again = a.run(["claim", &x]);
    assert_eq!(again.returncode(), 0, "{}", again.stderr);
    assert_eq!(again.stdout.lines().count(), 1, "{}", again.stdout);
    assert!(again.stdout.starts_with("Claimed "), "{}", again.stdout);
    let info = a.bead(["info"]).expect("bead info prints a record");
    let unpublished = info.get("unpublished").and_then(Json::as_i64);
    assert_eq!(unpublished.unwrap_or(0), 0, "what it fetched counts as a's");
    assert!(a.show(&y).get("claim").is_some(), "the fetch brought b's");
}

/// The same claim made through a remote other than the one this store's published counts are of
/// (`--remote` for this call alone) leaves those counts as they were: what that remote holds says
/// nothing of what the usual one does, so an event only it has is still not published here.
#[test]
fn a_claim_through_another_remote_credits_nothing_it_fetched_to_the_usual_one() {
    let sandbox = crate::sandbox();
    let (a, b, x, y) = two_machines(&sandbox);
    a.bead(["claim", &x]);
    let mirror = sandbox.root().join("mirror.git");
    let bare = ["init", "-q", "--bare", "-b", "main", path_text(&mirror)];
    git(bare, None);
    for machine in [&a, &b] {
        let add = ["remote", "add", "mirror", path_text(&mirror)];
        git(add, Some(machine.checkout()));
    }
    b.bead(["comments", "add", &y, "only on the mirror", "--offline"]);
    b.bead(["sync", "--remote", "mirror"]);
    let again = a.run(["claim", &x, "--remote", "mirror"]);
    assert_eq!(again.returncode(), 0, "{}", again.stderr);
    assert!(a.show(&y).get("comments").is_some(), "no fetch");
    let info = a.bead(["info"]).expect("bead info prints a record");
    let unpublished = info.get("unpublished").and_then(Json::as_i64);
    assert_eq!(unpublished, Some(1), "counted as on origin");
}

/// A claiming update the remote refuses is not recorded, nor its edits, which land with the claim or
/// not at all: its answer says so and to run it again, never that nothing was lost.
#[test]
fn a_refused_claiming_update_says_its_edits_were_not_recorded() {
    let sandbox = crate::sandbox();
    let (a, _b, x, _) = two_machines(&sandbox);
    let hook = sandbox.origin().join("hooks").join("pre-receive");
    beadroll_test_support::executable(&hook, "#!/bin/sh\nexit 1\n");
    let refused = a.run(["update", &x, "--claim", "--notes", "important", "--json"]);
    std::fs::remove_file(&hook).unwrap();
    assert_eq!(code(&refused), "REMOTE_REFUSED", "{}", refused.stderr);
    assert!(
        refused.stderr.contains("not recorded"),
        "{}",
        refused.stderr
    );
    assert!(
        !refused.stderr.contains("nothing was lost"),
        "{}",
        refused.stderr
    );
    let shown = a.show(&x);
    assert!(
        shown.get("notes").is_none(),
        "the refused edit is there after all: {shown:?}"
    );
    assert!(shown.get("claim").is_none(), "{shown:?}");
}

/// A claim makes its owner the assignee; every end of it but a close gives back the assignee the
/// issue had before (a hand-set one, or none): a release, a reopen, `update --status open`, and a
/// release after a takeover. A reopen left the old owner, so `ready` showed `@owner` as if held,
/// and a release erased the hand-set one.
#[test]
fn ending_a_claim_gives_back_the_assignee_from_before_it() {
    let sandbox = crate::sandbox();
    let (a, b, _, _) = two_machines(&sandbox);
    let assignee = |machine: &Machine, key: &str| machine.show(key).get("assignee").cloned();
    for end in ["release", "reopen", "open", "takeover"] {
        let key = json_id(&a.bead(["create", end, "--assignee", "bob"]).unwrap());
        a.bead(["claim", &key]);
        match end {
            "release" => drop(a.bead(["release", &key])),
            "reopen" => drop(a.bead(["reopen", &key])),
            "open" => drop(a.bead(["update", &key, "--status", "open"])),
            _ => {
                b.bead(["sync"]);
                b.bead(["takeover", &key, "-r", "a went quiet"]);
                b.bead(["release", &key]);
                a.bead(["sync"]);
            }
        }
        assert_eq!(assignee(&a, &key), Some(json!("bob")), "{end}");
    }
    let unassigned = json_id(&a.bead(["create", "nobody's"]).unwrap());
    a.bead(["claim", &unassigned]);
    a.bead(["reopen", &unassigned]);
    assert_eq!(assignee(&a, &unassigned), None);
}

/// A claim the remote accepted whose recording here fails says so: it stands, and `bead sync`
/// records it, where a bare `IO`, which leaves nothing half-done, told its agent nothing was held.
#[test]
fn an_accepted_claim_whose_recording_fails_says_it_stands() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let key = json_id(&a.bead(["create", "x"]).unwrap());
    let failed = a
        .cmd(["claim", &key, "--json"])
        .env("BEAD_FAILPOINTS", "atomic-flush:claims=errno(EIO)")
        .run();
    assert_eq!(code(&failed), "IO", "{}", failed.stderr);
    assert!(
        failed.stderr.contains("the remote accepted this"),
        "{}",
        failed.stderr
    );
    assert!(failed.stderr.contains("bead sync"), "{}", failed.stderr);
    a.bead(["sync"]);
    let shown = a.show(&key);
    assert!(shown["claim"]["owner"].as_str().is_some(), "{shown:?}");
}

/// A takeover is online only: `--offline` is refused as `VALIDATION`, before anything is written,
/// and the owner stays.
#[test]
fn a_takeover_is_refused_offline() {
    let sandbox = crate::sandbox();
    let (a, b, x, _) = two_machines(&sandbox);
    a.bead(["claim", &x]);
    settle(&[&a, &b]);
    let events = |machine: &Machine| machine.bead(["log", &x, "--limit", "0"]).unwrap();
    let before = events(&b);
    let offline = [
        "takeover",
        &x,
        "--reason",
        "owner crashed",
        "--offline",
        "--json",
    ];
    let refused = b.cmd(offline).thread("b-developer").run();
    assert_eq!(code(&refused), "VALIDATION", "{}", refused.stderr);
    assert!(refused.stderr.contains("online"), "{}", refused.stderr);
    assert_eq!(events(&b), before, "a refused takeover wrote an event");
    settle(&[&a, &b]);
    for machine in [&a, &b] {
        let claim = machine.show(&x)["claim"]["generation"].clone();
        assert_eq!(claim.as_i64(), Some(1), "the owner changed");
    }
}

/// A takeover needs a reason, and fences the previous owner: its closes, one written before the
/// takeover and published after it, one written after, are stale everywhere, and the issues stay
/// with the new owner, whose own close counts.
#[test]
fn takeover_fences_the_previous_owner() {
    let sandbox = crate::sandbox();
    let (a, b, x, y) = two_machines(&sandbox);
    a.bead(["claim", &x]);
    a.bead(["claim", &y]);
    let unexplained = b.run(["takeover", &x, "--json"]);
    assert_eq!(code(&unexplained), "VALIDATION"); // a reason is required
    // written before the takeover, not yet published
    a.bead(["close", &y, "--reason", "finished", "--offline"]);
    for key in [&x, &y] {
        let takeover = ["takeover", key, "--reason", "owner crashed; continuing"];
        let taken = b.cmd(takeover).thread("b-developer").json().unwrap();
        assert_eq!(taken[0]["claim"]["generation"].as_i64(), Some(2));
    }
    // The old owner comes back and acts on what it still believes.
    let closed = a.run(["close", &x, "--reason", "finished", "--json"]);
    assert_eq!(closed.returncode(), 0, "{}", closed.stderr);
    assert_eq!(code(&a.run(["release", &x, "--json"])), "NOT_OWNER");
    settle(&[&a, &b]);
    for machine in [&a, &b] {
        for key in [&x, &y] {
            // neither close took effect, whichever was written first
            let issue = machine.show(key);
            assert_eq!(issue["status"].as_str(), Some("in_progress"));
            assert_eq!(issue["claim"]["generation"].as_i64(), Some(2));
            assert!(owner(&issue).contains("b-develo"), "{issue:?}");
            assert_eq!(column(&issue["stale"], "op"), [Json::from("close")]);
        }
    }
    let done = ["close", &x, "--reason", "done"];
    b.cmd(done).thread("b-developer").json();
    settle(&[&a, &b]);
    assert_eq!(a.show(&x)["status"].as_str(), Some("closed"));
}

/// Offline claims are provisional: two of them leave the issue in progress with no owner; a
/// claim made online gives it one; and a provisional claim never displaces a confirmed owner.
#[test]
fn offline_claims_are_provisional() {
    let sandbox = crate::sandbox();
    let (a, b, x, y) = two_machines(&sandbox);
    a.bead(["claim", &x, "--offline"]);
    b.bead(["claim", &x, "--offline"]);
    settle(&[&a, &b]);
    for machine in [&a, &b] {
        let issue = machine.show(&x);
        assert!(issue.get("claim").is_none(), "{issue:?}"); // nobody owns it
        assert_eq!(length(&issue["provisional_claims"]), 2);
        assert_eq!(issue["status"].as_str(), Some("in_progress"));
    }
    a.bead(["claim", &x]); // reconnecting means claiming normally
    settle(&[&a, &b]);
    for machine in [&a, &b] {
        let issue = machine.show(&x);
        assert!(owner(&issue).contains("a-thread"), "{issue:?}");
        assert_eq!(length(&issue["provisional_claims"]), 1);
    }
    a.bead(["claim", &y]);
    b.bead(["claim", &y, "--offline"]); // b cannot see a's claim yet
    settle(&[&a, &b]);
    for machine in [&a, &b] {
        // a provisional claim never displaces a confirmed owner
        let issue = machine.show(&y);
        assert!(owner(&issue).contains("a-thread"), "{issue:?}");
        assert_eq!(length(&machine.show(&y)["provisional_claims"]), 1);
    }
}

/// Of two machines claiming one issue at once, one wins, and the refused attempt leaves no trace
/// anywhere: one claim in the log, the winner's, no lost claim and no integrity problem, on every
/// machine.
#[test]
fn a_refused_claim_leaves_no_trace_anywhere() {
    let sandbox = crate::sandbox();
    let (a, b, x, _) = two_machines(&sandbox);
    let attempts = pool_map(2, &[&a, &b], |m| m.run(["claim", &x, "--json"]));
    assert_eq!(sorted_codes(&attempts), [0, 1]);
    let winner = if attempts[0].returncode() != 0 {
        &b
    } else {
        &a
    };
    settle(&[&a, &b]);
    for machine in [&a, &b] {
        let log = machine.bead(["log", &x]).unwrap();
        let claims: Vec<&Json> = log
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["op"].as_str() == Some("claim"))
            .collect();
        // the refused attempt was taken back, not recorded
        assert_eq!(claims.len(), 1, "{log:?}");
        let thread = claims[0]["thread"].as_str().unwrap();
        let wanted = format!("{}-thread", winner.name());
        assert!(thread.contains(&wanted), "{thread}");
        assert_eq!(machine.show(&x)["claim"], winner.show(&x)["claim"]);
        assert!(machine.show(&x).get("lost_claims").is_none());
        let info = machine.bead(["info"]).unwrap();
        assert_eq!(info["integrity"], Json::Array(Vec::new()));
    }
}

/// Closing an issue through `update --status closed` publishes the close and ends the claim, as
/// `close` does.
#[test]
fn closing_through_update_publishes_like_close() {
    let sandbox = crate::sandbox();
    let (a, b, x, _) = two_machines(&sandbox);
    a.bead(["claim", &x]);
    a.bead([
        "update",
        &x,
        "--status",
        "closed",
        "--notes",
        "done via update",
    ]);
    b.bead(["sync"]);
    assert_eq!(b.show(&x)["status"].as_str(), Some("closed"));
    assert!(b.show(&x).get("claim").is_none());
}

/// A claim needs the remote: when it cannot be reached the claim fails and claims nothing, unless
/// `--offline` asks for a provisional claim.
#[test]
fn claim_needs_the_remote_unless_offline_is_asked_for() {
    let sandbox = crate::sandbox();
    let (a, _, x, _) = two_machines(&sandbox);
    let gone = sandbox.root().join("unreachable.git");
    let gone = gone.to_str().unwrap();
    let refused = a.run(["claim", &x, "--remote", gone, "--json"]);
    assert_eq!(code(&refused), "REMOTE_UNREACHABLE");
    assert!(a.show(&x).get("claim").is_none());
    let claimed = a.bead(["claim", &x, "--offline"]).unwrap();
    assert_eq!(length(&claimed[0]["provisional_claims"]), 1);
}

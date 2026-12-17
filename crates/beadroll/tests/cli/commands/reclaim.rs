mod git;

use std::fs;

use beadroll_test_support::{Json, Machine, json, json_find, json_ids, json_line, parse_json};

use super::claims_git::{merge_no_ff, work_on_branch};
use super::fixtures::{count, empty_commit, local_tracker, ops, validation_errors};
use crate::fixtures::{
    confirmed_attempts, crash_after_push, pending_attempts, pending_receipts, remote_kinds,
};

fn hold(a: &Machine, key: &str, thread: &str) -> Json {
    a.cmd(["claim", key]).thread(thread).expect_json()[0]["claim"].clone()
}

fn assert_reclaimed(issue: &Json, old: &Json, pair: &[Json; 2]) {
    assert_eq!(issue["status"].as_str(), Some("open"));
    assert!(issue.get("claim").is_none());
    assert_eq!(issue["claim_history"][0]["how"].as_str(), Some("takeover"));
    assert_eq!(issue["claim_history"][1]["how"].as_str(), Some("release"));
    for event in pair {
        assert_eq!(event["v"].as_i64(), Some(1));
        assert_eq!(event["issue"], issue["uid"]);
        assert_eq!(event["data"]["reason"].as_str(), Some("sessions ended"));
    }
    assert_eq!(pair[0]["op"].as_str(), Some("claim"));
    assert_eq!(pair[0]["data"]["takeover"], old["id"]);
    assert_eq!(pair[0]["data"]["generation"].as_i64(), Some(2));
    assert_eq!(pair[1]["op"].as_str(), Some("release"));
    assert_eq!(pair[1]["data"]["claim"], pair[0]["id"]);
    assert_eq!(pair[1]["deps"][0], pair[0]["id"]);
}

#[test]
fn explicit_reclaim_publishes_all_takeovers_and_releases_in_one_attempt() {
    let (sandbox, a) = crate::this_build_tracker("operator");
    let x = a.create_with("assigned", &["--assignee", "maintainer"]);
    let y = a.create("unassigned");
    let b = crate::this_build(&sandbox, "other").synced();
    let first = hold(&b, &x, "prior");
    let second = hold(&b, &y, "older");
    let tip = sandbox.journal_tip();
    let before = remote_kinds(&sandbox);
    let args = ["reclaim", &x, &y, &x, "-r", "sessions ended"];
    let result = a.expect_json(args);
    assert_eq!(result["dry_run"], Json::Bool(false));
    assert_eq!(json_ids(&result["issues"]), [x.as_str(), y.as_str()]);
    assert_eq!(result["issues"][0]["owner"], first["owner"]);
    assert_eq!(result["issues"][0]["status"].as_str(), Some("open"));
    assert_eq!(result["issues"][0]["assignee"].as_str(), Some("maintainer"));
    assert_eq!(result["issues"][1]["assignee"], Json::Null);
    assert_eq!(&remote_kinds(&sandbox)[before.len()..], ["claim"]);
    assert_eq!(
        sandbox
            .origin_git(["rev-parse", "refs/beads/journal^"])
            .trim(),
        tip
    );
    let attempt = confirmed_attempts(&a)
        .into_iter()
        .find(|p| fs::read_to_string(p).unwrap().lines().count() == 4)
        .expect("one attempt for both issues");
    let contents = fs::read_to_string(&attempt).unwrap();
    assert_eq!(sandbox.published_bytes(&a, &attempt), contents.as_bytes());
    let events: Vec<_> = contents
        .lines()
        .map(|line| parse_json(line).unwrap())
        .collect();
    b.sync();
    for ((key, old), pair) in [(&x, first), (&y, second)]
        .into_iter()
        .zip(events.as_chunks::<2>().0)
    {
        let issue = b.show(key);
        assert_reclaimed(&issue, &old, pair);
    }
    assert!(pending_receipts(&a).is_empty());
    assert!(pending_attempts(&a).is_empty());
}

#[test]
fn selection_requires_a_reason_and_an_online_foreign_confirmed_claim() {
    let (sandbox, a) = crate::this_build_tracker("explicit");
    let foreign = a.create("theirs");
    let mine = a.create("mine");
    let free = a.create("free");
    let provisional = a.create("offline");
    a.bead(["claim", &mine]);
    hold(&a, &foreign, "other");
    a.cmd(["claim", &provisional, "--offline"])
        .thread("away")
        .expect_json();
    let tip = sandbox.journal_tip();
    for args in [
        vec!["reclaim", &foreign],
        vec!["reclaim", "--idle", "1h"],
        vec!["reclaim", &foreign, "-r", "  "],
        vec!["reclaim", &foreign, "--offline", "-r", "gone"],
        vec!["reclaim", "--idle", "1h", "--offline", "-r", "gone"],
        vec!["reclaim", &foreign, &mine, "-r", "gone"],
        vec!["reclaim", &foreign, &free, "-r", "gone"],
        vec!["reclaim", &provisional, "-r", "gone"],
    ] {
        let _ = validation_errors(&a, &args);
    }
    for duration in ["1", "m", "1.5h", "forever", "18446744073709551615d", "1💤"] {
        let _ = validation_errors(&a, &["reclaim", "--idle", duration, "-r", "gone"]);
    }
    for args in [
        vec!["reclaim", "-r", "gone", "--apply"],
        vec!["reclaim", &foreign, "-r", "gone", "--apply", "--dry-run"],
        vec!["reclaim", &foreign, "-r", "--dry-run"],
        vec!["reclaim", &foreign, "-r", "--offline"],
    ] {
        a.run_json(&args).assert_exit(2).assert_error_code("USAGE");
    }
    assert_eq!(sandbox.journal_tip(), tip);
    assert!(a.show(&foreign).get("claim").is_some());
    let preview = a.expect_json(["reclaim", "--idle", "0m", "-r", "gone"]);
    assert_eq!(json_ids(&preview["issues"]), [foreign.as_str()]);
    assert_eq!(sandbox.journal_tip(), tip);
}

#[test]
fn reclaim_protects_the_operators_provisional_claim_alongside_a_confirmed_holder() {
    let (sandbox, a) = crate::this_build_tracker("holder");
    let key = a.create("two claims");
    let b = crate::this_build(&sandbox, "offline").synced();
    a.bead(["claim", &key]);
    b.bead(["claim", &key, "--offline"]);
    b.sync();
    let before = b.show(&key);
    assert!(before.get("claim").is_some());
    assert!(before["provisional_claims"][0].get("id").is_some());
    let tip = sandbox.journal_tip();
    for mode in ["--dry-run", "--apply"] {
        let (human, _) = validation_errors(&b, &["reclaim", &key, mode, "-r", "left"]);
        assert!(human.stderr.contains("provisional"));
        let filtered = b.expect_json(["reclaim", "--idle", "0m", mode, "-r", "left"]);
        assert_eq!(filtered["count"].as_i64(), Some(0));
        assert_eq!(sandbox.journal_tip(), tip);
        assert_eq!(b.show(&key), before);
    }
    let other = b
        .cmd(["reclaim", "--idle", "0m", "-r", "left"])
        .thread("independent")
        .expect_json();
    assert_eq!(json_ids(&other["issues"]), [key.as_str()]);
    b.bead(["release", &key, "-r", "finished offline work"]);
    b.bead(["reclaim", &key, "-r", "left"]);
    assert_eq!(b.show(&key)["status"].as_str(), Some("open"));
}

#[test]
fn both_modes_require_a_reachable_coordination_remote() {
    let (sandbox, a) = local_tracker("local");
    let key = a.create("local issue");
    let prior = hold(&a, &key, "local-owner");
    let missing = sandbox.root().join("missing.git");
    for action in ["--dry-run", "--apply"] {
        let args = ["reclaim", &key, action, "-r", "left"];
        a.run_json(args).assert_error_code("NO_REMOTE");
        a.run_json(
            args.into_iter()
                .chain(["--remote", missing.to_str().unwrap()]),
        )
        .assert_error_code("REMOTE_UNREACHABLE");
        assert_eq!(a.show(&key)["claim"], prior);
        assert!(pending_attempts(&a).is_empty());
        assert!(pending_receipts(&a).is_empty());
    }
}

#[test]
fn an_owner_guard_checks_the_entire_filter_selection_and_accepts_a_uid() {
    let (sandbox, a) = crate::this_build_tracker("select");
    let x = a.create("first");
    let y = a.create("second");
    let first = hold(&a, &x, "prior");
    let second = hold(&a, &y, "older");
    let owner = first["owner"].as_str().unwrap();
    let tip = sandbox.journal_tip();
    for mode in ["--dry-run", "--apply"] {
        let args = [
            "reclaim",
            "--idle",
            "0m",
            "--expect-owner",
            owner,
            mode,
            "-r",
            "left",
        ];
        a.run_json(args).assert_error_code("EXPECTATION_MISMATCH");
        assert_eq!(sandbox.journal_tip(), tip);
        assert_eq!(a.show(&x)["claim"], first);
        assert_eq!(a.show(&y)["claim"], second);
    }
    let shown = a.show(&x);
    let uid = shown["uid"].as_str().unwrap();
    let result = a.expect_json([
        "reclaim",
        "--by-uid",
        uid,
        "--expect-owner",
        owner,
        "-r",
        "left",
    ]);
    assert_eq!(json_ids(&result["issues"]), [x.as_str()]);
    assert!(a.show(&x).get("claim").is_none());
    assert_eq!(a.show(&y)["claim"], second);
}

#[test]
fn git_filters_intersect_ids_and_idle_time_and_keep_the_previous_work_tip() {
    let (sandbox, a) = crate::this_build_tracker("triage");
    let landed = a.create("landed");
    let absent = a.create("only on peer");
    let active = a.create("unmerged");
    let b = crate::this_build(&sandbox, "peer").synced();
    let commit = work_on_branch(&a, "builder", &landed, "feat/finished");
    let merge = merge_no_ff(&a, "feat/finished");
    a.git(&["branch", "-D", "feat/finished"]);
    work_on_branch(&a, "live", &active, "feat/active");
    work_on_branch(&b, "away", &absent, "feat/away");
    let tip = sandbox.journal_tip();
    let both = a.expect_json(["reclaim", "--landed", "--not-local", "-r", "review"]);
    assert_eq!(both["dry_run"], Json::Bool(true));
    assert_eq!(both["count"].as_i64(), Some(2));
    for (key, status) in [(&absent, "not_local"), (&landed, "landed")] {
        assert_eq!(
            json_find(&both["issues"], "id", key)["git"]["status"].as_str(),
            Some(status)
        );
    }
    let idle = a.expect_json(["reclaim", "--landed", "--idle", "1d", "-r", "review"]);
    assert_eq!(idle["count"].as_i64(), Some(0));
    let limited = a.expect_json([
        "reclaim",
        &active,
        &absent,
        "--not-local",
        "-r",
        "review",
        "--dry-run",
    ]);
    assert_eq!(json_ids(&limited["issues"]), [absent.as_str()]);
    let preview = a.run(["reclaim", "--landed", "-r", "review"]);
    preview.assert_ok();
    assert!(preview.stdout.contains(&format!("Would reclaim {landed}")));
    assert!(preview.stdout.contains("landed ("));
    assert!(!preview.stdout.contains(&active));
    assert_eq!(sandbox.journal_tip(), tip);

    let applied = a.expect_json(["reclaim", "--landed", "-r", "landed", "--apply"]);
    assert_eq!(json_ids(&applied["issues"]), [landed.as_str()]);
    assert!(a.show(&absent).get("claim").is_some());
    assert!(a.show(&active).get("claim").is_some());
    let ready = a.expect_json(["ready"]);
    let work = &json_find(&ready, "id", &landed)["landed"];
    assert_eq!(work["branch"].as_str(), Some("feat/finished"));
    assert_eq!(work["commit"].as_str(), Some(commit.as_str()));
    assert_eq!(work["merge_commit"].as_str(), Some(merge.as_str()));
    assert_eq!(a.expect_json(["claim", "--next"]), Json::Array(Vec::new()));
}

#[test]
fn reclaim_retains_a_verified_merge_after_the_last_tracker_write() {
    let (_sandbox, a) = crate::this_build_tracker("observed");
    let key = a.create("work after claiming");
    a.git(&["checkout", "-q", "-b", "feat/late"]);
    hold(&a, &key, "builder");
    empty_commit(a.checkout(), "work completed");
    let commit = a.git(&["rev-parse", "HEAD"]);
    let merge = merge_no_ff(&a, "feat/late");
    let result = a.expect_json(["reclaim", "--landed", "--apply", "-r", "merged"]);
    assert_eq!(
        result["issues"][0]["git"]["observed_commit"].as_str(),
        Some(commit.as_str())
    );
    a.git(&["branch", "-D", "feat/late"]);
    let ready = a.expect_json(["ready"]);
    let work = &json_find(&ready, "id", &key)["landed"];
    assert_eq!(work["commit"].as_str(), Some(commit.as_str()));
    assert_eq!(work["merge_commit"].as_str(), Some(merge.as_str()));
    assert_eq!(a.expect_json(["claim", "--next"]), Json::Array(Vec::new()));
}

#[test]
fn disabled_location_capture_omits_the_later_merge_and_keeps_recorded_work() {
    let (sandbox, a) = crate::this_build_tracker("private");
    let key = a.create("recorded progress");
    let late = a.create("unrecorded progress");
    let recorded = work_on_branch(&a, "builder", &key, "feat/recorded");
    merge_no_ff(&a, "feat/recorded");
    a.git(&["branch", "-D", "feat/recorded"]);
    a.git(&["checkout", "-q", "-b", "feat/private"]);
    hold(&a, &late, "builder");
    empty_commit(a.checkout(), "work since last tracker event");
    let later = a.git(&["rev-parse", "HEAD"]);
    merge_no_ff(&a, "feat/private");
    let store = a.store();
    let workspace = store.file_name().unwrap().to_str().unwrap();
    fs::write(
        a.checkout().join(".beadroll.json"),
        json_line(&json!({"workspace": workspace, "where": false})),
    )
    .unwrap();
    let result = a.expect_json(["reclaim", "--landed", "--apply", "-r", "merged"]);
    assert_eq!(
        json_find(&result["issues"], "id", &late)["git"]["observed_commit"].as_str(),
        Some(later.as_str())
    );
    let attempt = confirmed_attempts(&a)
        .into_iter()
        .find(|p| fs::read_to_string(p).unwrap().lines().count() == 4)
        .unwrap();
    let bytes = sandbox.published_bytes(&a, &attempt);
    let published = std::str::from_utf8(&bytes).unwrap();
    assert!(!published.contains(&later));
    for line in published.lines() {
        assert!(parse_json(line).unwrap().get("where").is_none());
    }
    a.git(&["branch", "-D", "feat/private"]);
    let ready = a.expect_json(["ready"]);
    let work = &json_find(&ready, "id", &key)["landed"];
    assert_eq!(work["commit"].as_str(), Some(recorded.as_str()));
}

#[test]
fn a_reclaimers_comment_does_not_replace_the_released_work() {
    let (sandbox, a) = crate::this_build_tracker("handoff");
    let key = a.create("finished");
    let commit = work_on_branch(&a, "builder", &key, "feat/merged");
    merge_no_ff(&a, "feat/merged");
    a.git(&["branch", "-D", "feat/merged"]);
    a.bead(["reclaim", &key, "-r", "finished"]);
    a.bead(["comments", "add", &key, "checking the handoff"]);
    let b = crate::this_build(&sandbox, "reader").synced();
    assert_eq!(b.show(&key), a.show(&key));
    let ready = a.expect_json(["ready"]);
    let work = &json_find(&ready, "id", &key)["landed"];
    assert_eq!(work["commit"].as_str(), Some(commit.as_str()));
    assert_eq!(a.expect_json(["claim", "--next"]), Json::Array(Vec::new()));
}

#[test]
fn idle_follows_a_named_owner_across_threads_and_machines() {
    let (sandbox, a) = crate::this_build_tracker("names");
    let active = a.create("active elsewhere");
    let idle = a.create("no recent activity");
    let other = a.create("unrelated");
    for (key, name) in [(&active, "alice"), (&idle, "bob")] {
        a.cmd(["claim", key, "--actor", name])
            .thread(name)
            .failpoints("clock@always=offset(-3d)")
            .expect_json();
    }
    a.cmd([
        "comments",
        "add",
        &other,
        "different owner",
        "--actor",
        "carol",
    ])
    .thread("bob")
    .expect_json();
    let b = crate::this_build(&sandbox, "elsewhere").synced();
    b.cmd(["comments", "add", &other, "working", "--actor", "alice"])
        .thread("another")
        .expect_json();
    let args = ["reclaim", "--idle", "1d", "-r", "inactive", "--apply"];
    let preview = a.expect_json(&args[..5]);
    assert_eq!(json_ids(&preview["issues"]), [idle.as_str()]);
    let claims = a.expect_json(["claims"]);
    let rows = &claims["claims"];
    assert_eq!(
        json_find(rows, "id", &idle)["last_activity"],
        preview["issues"][0]["last_activity"]
    );
    assert!(
        json_find(rows, "id", &active)["idle_minutes"]
            .as_i64()
            .unwrap()
            < 1440
    );
    let selected = a.expect_json(args);
    assert_eq!(json_ids(&selected["issues"]), [idle.as_str()]);
    assert_eq!(a.show(&active)["claim"]["owner"].as_str(), Some("alice"));
}

#[test]
fn idle_uses_the_holders_latest_activity_anywhere_and_retry_keeps_the_accepted_selection() {
    let (sandbox, a) = crate::this_build_tracker("idle");
    let old = a.create("abandoned");
    let active = a.create("held");
    let later = a.create("later");
    for (key, thread) in [(&old, "gone"), (&active, "worker")] {
        a.cmd(["claim", key])
            .thread(thread)
            .failpoints("clock@always=offset(-3d)")
            .expect_json();
    }
    a.cmd(["comments", "add", &later, "active elsewhere"])
        .thread("worker")
        .expect_json();
    let args = ["reclaim", "--idle", "48h", "-r", "abandoned", "--apply"];
    let selected = a.expect_json(&args[..5]);
    assert_eq!(json_ids(&selected["issues"]), [old.as_str()]);
    assert!(selected["issues"][0]["idle_minutes"].as_i64().unwrap() >= 3 * 1440);
    crash_after_push(&a, &args);
    let b = crate::this_build(&sandbox, "other").synced();
    assert!(b.show(&old).get("claim").is_none());
    let next = hold(&b, &old, "successor");
    b.cmd(["claim", &later])
        .thread("also-gone")
        .failpoints("clock@always=offset(-4d)")
        .expect_json();
    let tip = sandbox.journal_tip();
    let preview = a.expect_json(&args[..5]);
    assert_eq!(json_ids(&preview["issues"]), [later.as_str()]);
    assert!(pending_attempts(&a).is_empty());
    assert!(a.show(&old).get("unconfirmed").is_none());
    assert_eq!(pending_receipts(&a).len(), 1);
    let retried = a.expect_json(args);
    assert_eq!(json_ids(&retried["issues"]), [old.as_str()]);
    assert_eq!(a.show(&old)["claim"], next);
    assert_eq!(count(&ops(&a, &old), "release"), 1);
    assert_eq!(sandbox.journal_tip(), tip);
    assert!(pending_receipts(&a).is_empty());
}

#[test]
fn preview_neither_fences_a_pending_push_nor_publishes_local_edits() {
    let (sandbox, a) = crate::this_build_tracker("preview");
    let key = a.create("target");
    hold(&a, &key, "other");
    a.bead(["comments", "add", &key, "local edit", "--offline"]);
    let args = ["reclaim", &key, "-r", "gone"];
    a.cmd(args)
        .failpoints("ownership.before-publish=exit(98)")
        .run()
        .assert_exit(98);
    let pending = pending_attempts(&a);
    assert_eq!(pending.len(), 1);
    let tip = sandbox.journal_tip();
    let preview = a.expect_json(args.into_iter().chain(["--dry-run"]));
    assert_eq!(json_ids(&preview["issues"]), [key.as_str()]);
    assert_eq!(sandbox.journal_tip(), tip);
    assert_eq!(pending_attempts(&a), pending);
    assert_eq!(pending_receipts(&a).len(), 1);
}

#[test]
fn reclaim_wins_over_the_previous_holders_concurrent_offline_endings() {
    let (sandbox, a) = crate::this_build_tracker("away");
    let close = a.create_with("to close", &["--assignee", "before"]);
    let release = a.create_with("to release", &["--assignee", "before"]);
    a.bead(["claim", &close, &release]);
    let b = crate::this_build(&sandbox, "here").synced();
    for (op, key) in [("close", &close), ("release", &release)] {
        a.cmd([op, key, "--offline"])
            .failpoints("clock@always=offset(-1d)")
            .expect_json();
    }
    b.bead(["reclaim", &close, &release, "-r", "abandoned"]);
    a.sync();
    b.sync();
    for (op, key) in [("close", &close), ("release", &release)] {
        let shown = b.show(key);
        assert_eq!(shown, a.show(key));
        assert_eq!(shown["status"].as_str(), Some("open"));
        assert_eq!(shown["assignee"].as_str(), Some("before"));
        assert_eq!(shown["stale"][0]["op"].as_str(), Some(op));
        assert!(shown.get("claim").is_none());
    }
}

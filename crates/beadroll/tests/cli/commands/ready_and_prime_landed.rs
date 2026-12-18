use beadroll_test_support::{Json, Machine, json_find, json_ids};

use super::claims_git::merge_no_ff;
use super::fixtures::empty_commit;

fn seed_landed_ready(a: &Machine) -> (String, String, String, String, String) {
    let landed_p1 = a.create_with("Already merged task", &["-p", "1"]);
    let real_p2 = a.create_with("Unstarted task", &["-p", "2"]);

    // Follow-up created on the feature branch (never claimed) must not be flagged landed.
    a.git(&["checkout", "-q", "-b", "feat/done", "main"]);
    a.cmd(["claim", &landed_p1]).thread("worker").expect_json();
    empty_commit(a.checkout(), "landed work");
    let commit = a.git(&["rev-parse", "HEAD"]);
    let followup = a.create_with("Follow-up filed on branch", &["-p", "3"]);
    a.cmd(["comments", "add", &landed_p1, "ready to merge"])
        .thread("worker")
        .expect_json();
    a.cmd(["release", &landed_p1])
        .thread("worker")
        .expect_json();
    let merge_sha = merge_no_ff(a, "feat/done");
    (landed_p1, real_p2, followup, commit, merge_sha)
}

#[test]
fn ready_flags_landed_issues_and_supports_fields_and_schema() {
    let (_sandbox, a) = crate::this_build_tracker("a");
    let (landed_p1, real_p2, followup, commit, merge_sha) = seed_landed_ready(&a);

    let ready_human = a.run(["ready"]);
    ready_human.assert_ok();
    assert!(
        ready_human
            .stdout
            .contains(&format!("[landed: {}]", &merge_sha[..7])),
        "{}",
        ready_human.stdout
    );
    assert!(
        ready_human.stdout.contains(
            "1 issue above already merged into main; verify and close: bead close ID -r \"what \
             was done\""
        ),
        "{}",
        ready_human.stdout
    );
    for line in ready_human.stdout.lines() {
        if line.contains(&real_p2) || line.contains(&followup) {
            assert!(!line.contains("[landed"), "false positive on {line}");
        }
    }

    let ready_json = a.expect_json(["ready"]);
    let landed_row = json_find(&ready_json, "id", &landed_p1);
    assert_eq!(landed_row["landed"]["branch"].as_str(), Some("feat/done"));
    assert_eq!(
        landed_row["landed"]["commit"].as_str(),
        Some(commit.as_str())
    );
    assert_eq!(
        landed_row["landed"]["merge_commit"].as_str(),
        Some(merge_sha.as_str())
    );
    assert_eq!(
        landed_row["landed"]["default_branch"].as_str(),
        Some("main")
    );
    assert!(
        json_find(&ready_json, "id", &real_p2)
            .get("landed")
            .is_none()
    );
    assert!(
        json_find(&ready_json, "id", &followup)
            .get("landed")
            .is_none()
    );

    let projected = a.expect_json(["ready", "--fields", "id,landed"]);
    assert_eq!(
        json_find(&projected, "id", &landed_p1)["landed"]["merge_commit"].as_str(),
        Some(merge_sha.as_str())
    );
    let schema_ready = a.expect_json(["schema", "ready"]);
    let ready_fields: Vec<&str> = schema_ready["commands"][0]["project_target"]["fields"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Json::as_str)
        .collect();
    assert!(ready_fields.contains(&"landed"), "{ready_fields:?}");
}

#[test]
fn claim_next_skips_landed_issues_reopen_clears_landed_and_unclaimed_ready_skips_git() {
    let (sandbox, a) = crate::this_build_tracker("a");
    let (landed_p1, real_p2, followup, _, _) = seed_landed_ready(&a);

    // claim --next must skip P1 landed_p1 and pick P2 real_p2 instead.
    let first = a.expect_json(["claim", "--next"]);
    assert_eq!(json_ids(&first), [real_p2.as_str()]);

    // Claim followup so only landed_p1 remains ready.
    a.bead(["claim", &followup]);
    let skipped_human = a.run(["claim", "--next"]);
    skipped_human.assert_ok();
    assert_eq!(
        skipped_human.stdout,
        "Nothing is ready: 1 already merged into main (bead ready)\n"
    );
    assert_eq!(a.expect_json(["claim", "--next"]), Json::Array(Vec::new()));
    assert!(a.show(&landed_p1).get("claim").is_none());

    // Closing and reopening landed_p1 clears its landed work tip so ready & claim --next pick it.
    a.bead(["close", &landed_p1, "-r", "landed first pass"]);
    a.bead(["reopen", &landed_p1, "-r", "follow-up needed"]);
    let after_reopen = a.expect_json(["ready"]);
    assert!(
        json_find(&after_reopen, "id", &landed_p1)
            .get("landed")
            .is_none(),
        "{after_reopen:?}"
    );
    let claimed_reopened = a.expect_json(["claim", "--next"]);
    assert_eq!(json_ids(&claimed_reopened), [landed_p1.as_str()]);

    // Fresh never-claimed ready issues must not run git rev-list at all.
    let _fresh = a.create("Never claimed task");
    let trace = sandbox.root().join("ready-no-git-trace");
    let fast = a.cmd(["ready"]).env("GIT_TRACE", &trace).run();
    fast.assert_ok();
    let trace = std::fs::read_to_string(trace).unwrap_or_default();
    assert!(
        !trace.contains(" git rev-list "),
        "ready ran rev-list when no ready issue had a holder work tip: {trace}"
    );
}

#[test]
fn prime_reports_peer_merged_detached_top_ready_landed_and_needs_no_texts_cache() {
    let (sandbox, a) = crate::this_build_tracker("a");
    let b = crate::this_build(&sandbox, "b").synced();

    let peer_issue = a.create("Peer merged work");
    let detached_issue = a.create("Own detached merged work");
    b.sync();

    b.git(&["checkout", "-q", "-b", "feat/peer-done", "main"]);
    b.cmd(["claim", &peer_issue]).thread("peer-t").expect_json();
    empty_commit(b.checkout(), "peer work");
    b.cmd(["comments", "add", &peer_issue, "pushed"])
        .thread("peer-t")
        .expect_json();
    b.git(&["push", "-q", "origin", "feat/peer-done"]);
    b.git(&["checkout", "-q", "main"]);
    a.sync();
    a.git(&["fetch", "-q", "origin", "feat/peer-done"]);
    let peer_merge = merge_no_ff(&a, "origin/feat/peer-done");

    a.git(&["checkout", "-q", "--detach", "main"]);
    empty_commit(a.checkout(), "detached work");
    let detached_commit = a.git(&["rev-parse", "HEAD"]);
    a.cmd(["claim", &detached_issue])
        .thread("old-t")
        .expect_json();
    a.cmd(["release", &detached_issue])
        .thread("old-t")
        .expect_json();
    a.git(&["checkout", "-q", "main"]);
    a.git(&[
        "merge",
        "-q",
        "--no-ff",
        "-m",
        "merge detached",
        &detached_commit,
    ]);
    let detached_merge = a.git(&["rev-parse", "HEAD"]);

    let _ = a.expect_json(["prime", "--compact"]);
    let texts_cache = a.store().join("projection-texts");
    if texts_cache.exists() {
        std::fs::remove_file(&texts_cache).unwrap();
    }

    let primed_json = a
        .cmd(["prime", "--compact"])
        .thread("new-t")
        .failpoints("projection.read-index=exit(97)")
        .expect_json();

    let peer_row = json_find(&primed_json["active_peers"], "id", &peer_issue);
    assert_eq!(peer_row["merged"].as_bool(), Some(true), "{peer_row:?}");
    assert_eq!(
        peer_row["merge_commit"].as_str(),
        Some(peer_merge.as_str()),
        "{peer_row:?}"
    );
    assert_eq!(
        peer_row["branch"].as_str(),
        Some("feat/peer-done"),
        "{peer_row:?}"
    );

    let merged_ids = json_ids(&primed_json["merged_not_closed"]);
    assert_eq!(merged_ids, [detached_issue.as_str()]);
    let merged_row = json_find(&primed_json["merged_not_closed"], "id", &detached_issue);
    assert_eq!(merged_row["branch"], Json::Null);
    assert_eq!(
        merged_row["commit"].as_str(),
        Some(detached_commit.as_str())
    );
    assert_eq!(
        merged_row["merge_commit"].as_str(),
        Some(detached_merge.as_str())
    );
    let top_row = json_find(&primed_json["top_ready"], "id", &detached_issue);
    assert_eq!(top_row["landed"].as_bool(), Some(true), "{top_row:?}");

    let primed_human = a
        .cmd(["prime", "--compact"])
        .thread("new-t")
        .failpoints("projection.read-index=exit(97)")
        .run();
    primed_human.assert_ok();
    assert!(
        primed_human.stdout.contains(&format!("{peer_issue} ("))
            && primed_human
                .stdout
                .contains(", feat/peer-done, merged, idle "),
        "{}",
        primed_human.stdout
    );
    assert!(
        primed_human.stdout.contains(&format!(
            "Merged into the default branch, not closed: {detached_issue}."
        )),
        "{}",
        primed_human.stdout
    );
    assert!(
        primed_human.stdout.contains(&format!(
            "{detached_issue} [P2] Own detached merged work [landed]"
        )),
        "{}",
        primed_human.stdout
    );
}

#[test]
fn non_holder_on_stale_same_branch_does_not_mark_unmerged_work_landed() {
    let (sandbox, a) = crate::this_build_tracker("a");
    let b = crate::this_build(&sandbox, "b").synced();
    let task = a.create("Active task with follow-up commit");
    b.sync();

    a.git(&["checkout", "-q", "-b", "feat/wip", "main"]);
    empty_commit(a.checkout(), "merged step");
    a.git(&["push", "-q", "origin", "feat/wip"]);
    merge_no_ff(&a, "feat/wip");
    a.git(&["push", "-q", "origin", "main"]);
    b.git(&["fetch", "-q", "origin"]);
    b.git(&["checkout", "-q", "-b", "feat/wip", "origin/feat/wip"]);

    // A adds unmerged work on feat/wip, claims and releases there.
    a.git(&["checkout", "-q", "feat/wip"]);
    empty_commit(a.checkout(), "unmerged follow-up");
    a.cmd(["claim", &task]).thread("worker").expect_json();
    a.cmd(["release", &task]).thread("worker").expect_json();
    a.git(&["checkout", "-q", "main"]);

    // B on stale feat/wip (at the earlier merged commit) retitles the issue.
    b.sync();
    b.cmd(["update", &task, "--title", "Retitled by reviewer"])
        .thread("reviewer")
        .expect_json();
    a.sync();

    let ready = a.expect_json(["ready"]);
    assert!(
        json_find(&ready, "id", &task).get("landed").is_none(),
        "stale non-holder event must not rewind tip to merged commit: {ready:?}"
    );
    let claimed = a.expect_json(["claim", "--next"]);
    assert_eq!(json_ids(&claimed), [task.as_str()]);
}

#[test]
fn claim_next_with_many_landed_issues_skips_per_commit_merge_walks() {
    let (sandbox, a) = crate::this_build_tracker("a");
    for idx in 0..12 {
        let key = a.create_with(&format!("Merged task {idx}"), &["-p", "1"]);
        let branch = format!("feat/done-{idx}");
        a.git(&["checkout", "-q", "-b", &branch, "main"]);
        a.cmd(["claim", &key]).thread("worker").expect_json();
        empty_commit(a.checkout(), &format!("work {idx}"));
        a.cmd(["release", &key]).thread("worker").expect_json();
        merge_no_ff(&a, &branch);
    }
    let open = a.create_with("Remaining work", &["-p", "2"]);

    let trace = sandbox.root().join("claim-next-trace");
    let claimed = a
        .cmd(["claim", "--next"])
        .env("GIT_TRACE", &trace)
        .expect_json();
    assert_eq!(json_ids(&claimed), [open.as_str()]);

    let trace = std::fs::read_to_string(trace).unwrap();
    assert!(
        !trace.contains("--merges"),
        "claim --next must not walk merge commits per landed issue:\n{trace}"
    );
}

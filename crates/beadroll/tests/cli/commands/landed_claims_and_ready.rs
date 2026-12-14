use beadroll_test_support::{Json, Machine, git, json_find, json_ids, path_text};

use super::fixtures::empty_commit;

fn merge_no_ff(machine: &Machine, branch: &str) -> String {
    machine.git(&["checkout", "-q", "main"]);
    machine.git(&["merge", "-q", "--no-ff", "-m", "merge", branch]);
    machine.git(&["rev-parse", "HEAD"])
}

fn work_on_branch(machine: &Machine, thread: &str, key: &str, branch: &str) -> String {
    machine.git(&["checkout", "-q", "-b", branch, "main"]);
    machine.cmd(["claim", key]).thread(thread).expect_json();
    empty_commit(machine.checkout(), branch);
    machine
        .cmd(["comments", "add", key, "progress"])
        .thread(thread)
        .expect_json();
    let commit = machine.git(&["rev-parse", "HEAD"]);
    machine.git(&["checkout", "-q", "main"]);
    commit
}

struct SeededClaims {
    landed: String,
    reused: String,
    wip: String,
    fresh: String,
    remote_only: String,
    on_main: String,
    merge_landed: String,
    merge_reused: String,
}

fn seed_claim_matrix(a: &Machine, b: &Machine) -> SeededClaims {
    let landed = a.create("Merged and branch deleted");
    let reused = a.create("Merged then local commits added");
    let wip = a.create("Active feature branch");
    let fresh = a.create("Fresh branch at base");
    let remote_only = a.create("Unpushed branch on peer");
    let on_main = a.create("Claimed on default branch");
    b.sync();

    work_on_branch(a, "t-landed", &landed, "feat/landed");
    let merge_landed = merge_no_ff(a, "feat/landed");
    a.git(&["branch", "-D", "feat/landed"]);

    work_on_branch(a, "t-reused", &reused, "feat/reused");
    let merge_reused = merge_no_ff(a, "feat/reused");
    a.git(&["checkout", "-q", "feat/reused"]);
    empty_commit(a.checkout(), "extra one");
    empty_commit(a.checkout(), "extra two");
    a.git(&["checkout", "-q", "main"]);

    work_on_branch(a, "t-wip", &wip, "feat/wip");
    a.git(&["checkout", "-q", "feat/wip"]);
    empty_commit(a.checkout(), "second wip commit");
    a.git(&["checkout", "-q", "main"]);

    a.git(&["checkout", "-q", "-b", "feat/fresh", "main"]);
    a.cmd(["claim", &fresh]).thread("t-fresh").expect_json();
    a.git(&["checkout", "-q", "main"]);

    b.git(&["checkout", "-q", "-b", "feat/peer-local", "main"]);
    empty_commit(b.checkout(), "unpushed peer commit");
    b.cmd(["claim", &remote_only])
        .thread("t-peer")
        .expect_json();
    b.git(&["checkout", "-q", "main"]);
    a.sync();
    a.cmd(["claim", &on_main]).thread("t-main").expect_json();

    SeededClaims {
        landed,
        reused,
        wip,
        fresh,
        remote_only,
        on_main,
        merge_landed,
        merge_reused,
    }
}

fn assert_claim_matrix_json(doc: &Json, s: &SeededClaims) {
    assert_eq!(doc["git"]["default_branch"].as_str(), Some("main"));
    assert!(doc["git"]["ref"].as_str().is_some(), "{doc:?}");
    assert!(doc["git"]["commit"].as_str().is_some(), "{doc:?}");

    let rows = &doc["claims"];
    let row_landed = json_find(rows, "id", &s.landed);
    assert_eq!(row_landed["git"]["status"].as_str(), Some("landed"));
    assert_eq!(
        row_landed["git"]["merge_commit"].as_str(),
        Some(s.merge_landed.as_str())
    );
    assert!(row_landed["git"].get("ahead").is_none(), "{row_landed:?}");

    let row_reused = json_find(rows, "id", &s.reused);
    assert_eq!(row_reused["git"]["status"].as_str(), Some("landed"));
    assert_eq!(
        row_reused["git"]["merge_commit"].as_str(),
        Some(s.merge_reused.as_str())
    );
    assert_eq!(row_reused["git"]["ahead"].as_i64(), Some(2));

    let row_wip = json_find(rows, "id", &s.wip);
    assert_eq!(row_wip["git"]["status"].as_str(), Some("ahead"));
    assert_eq!(row_wip["git"]["commits"].as_i64(), Some(2));
    assert_eq!(row_wip["git"]["ref"].as_str(), Some("feat/wip"));

    let row_fresh = json_find(rows, "id", &s.fresh);
    assert_eq!(row_fresh["git"]["status"].as_str(), Some("on_base"));
    assert_eq!(row_fresh["git"]["ref"].as_str(), Some("feat/fresh"));

    assert_eq!(
        json_find(rows, "id", &s.remote_only)["git"]["status"].as_str(),
        Some("not_local")
    );
    assert!(json_find(rows, "id", &s.on_main).get("git").is_none());
}

#[test]
fn claims_reports_landed_ahead_on_base_not_local_and_local_post_merge_commits() {
    let (sandbox, a) = crate::rust_only_tracker("a");
    let b = crate::rust_only(&sandbox, "b").synced();
    let s = seed_claim_matrix(&a, &b);

    // Remove remote and confirm `bead claims` stays completely offline.
    std::fs::rename(sandbox.origin(), sandbox.root().join("gone.git")).unwrap();
    let trace = sandbox.root().join("claims-git-trace");
    let human = a
        .cmd(["claims"])
        .env("GIT_TRACE", &trace)
        .env(
            "BEAD_FAILPOINTS",
            "fetch.result=exit(91);publish.before=exit(92);push.before=exit(93)",
        )
        .run();
    human.assert_ok();
    for expected in [
        format!("on feat/landed  landed ({})", &s.merge_landed[..7]),
        format!(
            "on feat/reused  landed ({}), +2 local",
            &s.merge_reused[..7]
        ),
        "on feat/wip  ahead 2".to_owned(),
        "on feat/fresh  0 ahead".to_owned(),
        "on feat/peer-local  branch not local".to_owned(),
        ", local refs only)".to_owned(),
    ] {
        assert!(
            human.stdout.contains(&expected),
            "missing {expected} in:\n{}",
            human.stdout
        );
    }
    let trace = std::fs::read_to_string(trace).unwrap();
    for remote in [
        " git fetch",
        " git push",
        " git ls-remote",
        " git remote",
        "-pack",
    ] {
        assert!(!trace.contains(remote), "claims ran{remote}: {trace}");
    }

    let doc = a.expect_json(["claims"]);
    assert_claim_matrix_json(&doc, &s);
}

#[test]
fn claims_follows_holder_branch_survives_non_holder_comments_and_handles_detached_head() {
    let (_sandbox, a) = crate::tracker("a");
    let moved = a.create("Claimed on main then moved to feature branch");
    let detached = a.create("Worked on detached HEAD");

    a.cmd(["claim", &moved]).thread("holder").expect_json();
    a.git(&["checkout", "-q", "-b", "feat/moved", "main"]);
    empty_commit(a.checkout(), "moved work");
    a.cmd(["comments", "add", &moved, "started on feat/moved"])
        .thread("holder")
        .expect_json();
    a.git(&["checkout", "-q", "main"]);
    // Non-holder hygiene comment from main must not clobber holder branch.
    a.cmd(["comments", "add", &moved, "triage note"])
        .thread("reviewer")
        .expect_json();

    // Detached HEAD work merged into main.
    a.git(&["checkout", "-q", "--detach", "main"]);
    empty_commit(a.checkout(), "detached commit");
    let detached_commit = a.git(&["rev-parse", "HEAD"]);
    a.cmd(["claim", &detached]).thread("det").expect_json();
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

    let doc = a.expect_json(["claims"]);
    let row_moved = json_find(&doc["claims"], "id", &moved);
    assert_eq!(row_moved["branch"].as_str(), Some("feat/moved"));
    assert_eq!(row_moved["git"]["status"].as_str(), Some("ahead"));
    assert_eq!(row_moved["git"]["commits"].as_i64(), Some(1));

    let row_detached = json_find(&doc["claims"], "id", &detached);
    assert_eq!(row_detached["branch"], Json::Null);
    assert_eq!(row_detached["git"]["status"].as_str(), Some("landed"));
    assert_eq!(
        row_detached["git"]["commit"].as_str(),
        Some(detached_commit.as_str())
    );
    assert_eq!(
        row_detached["git"]["merge_commit"].as_str(),
        Some(detached_merge.as_str())
    );

    let human = a.run(["claims"]);
    human.assert_ok();
    assert!(
        human.stdout.contains("on feat/moved  ahead 1"),
        "{}",
        human.stdout
    );
    assert!(
        human
            .stdout
            .contains(&format!("landed ({})", &detached_merge[..7])),
        "{}",
        human.stdout
    );
}

#[test]
fn claims_in_shallow_clone_reports_unknown_and_outside_checkout_omits_git() {
    let (sandbox, a) = crate::tracker("a");
    let key = a.create("Merged work");
    work_on_branch(&a, "old", &key, "feat/merged");
    merge_no_ff(&a, "feat/merged");
    a.git(&["push", "-q", "origin", "main"]);

    // Outside any checkout with BEAD_WORKSPACE: git status is omitted cleanly.
    let workspace = a.store().file_name().unwrap().to_owned();
    let outside = a
        .cmd(["claims"])
        .cwd(sandbox.root())
        .env("BEAD_WORKSPACE", &workspace)
        .expect_json();
    assert!(outside.get("git").is_none(), "{outside:?}");
    assert!(outside["claims"][0].get("git").is_none(), "{outside:?}");

    // Shallow clone: git status must report unknown, never guess landed.
    let shallow_dir = sandbox.root().join("shallow");
    let origin = format!("file://{}", path_text(sandbox.origin()));
    git(
        [
            "clone",
            "-q",
            "--depth=1",
            "--branch=main",
            &origin,
            path_text(&shallow_dir),
        ],
        None,
    );
    let shallow_doc = a
        .cmd(["claims"])
        .cwd(&shallow_dir)
        .env("BEAD_WORKSPACE", &workspace)
        .expect_json();
    assert_eq!(
        shallow_doc["claims"][0]["git"]["status"].as_str(),
        Some("unknown"),
        "{shallow_doc:?}"
    );
    let shallow_human = a
        .cmd(["claims"])
        .cwd(&shallow_dir)
        .env("BEAD_WORKSPACE", &workspace)
        .run();
    shallow_human.assert_ok();
    assert!(
        shallow_human.stdout.contains("git status unknown"),
        "{}",
        shallow_human.stdout
    );
}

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
    let (_sandbox, a) = crate::rust_only_tracker("a");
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
    let (sandbox, a) = crate::rust_only_tracker("a");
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
fn prime_reports_peer_merged_detached_head_merge_commit_and_needs_no_texts_cache() {
    let (sandbox, a) = crate::rust_only_tracker("a");
    let b = crate::rust_only(&sandbox, "b").synced();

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

    // Warm the projection, then remove projection-texts and forbid projection-index reads.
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
}

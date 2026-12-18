use beadroll_test_support::{Json, Machine, git, json_find, path_text};

use super::fixtures::empty_commit;

pub(super) fn merge_no_ff(machine: &Machine, branch: &str) -> String {
    machine.git(&["checkout", "-q", "main"]);
    machine.git(&["merge", "-q", "--no-ff", "-m", "merge", branch]);
    machine.git(&["rev-parse", "HEAD"])
}

pub(super) fn work_on_branch(machine: &Machine, thread: &str, key: &str, branch: &str) -> String {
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
    assert_eq!(row_reused["git"]["ahead_ref"].as_str(), Some("feat/reused"));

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
    let (sandbox, a) = crate::this_build_tracker("a");
    let b = crate::this_build(&sandbox, "b").synced();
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
    a.cmd(["comments", "add", &moved, "triage note"])
        .thread("reviewer")
        .expect_json();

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

    let workspace = a.store().file_name().unwrap().to_owned();
    let outside = a
        .cmd(["claims"])
        .cwd(sandbox.root())
        .env("BEAD_WORKSPACE", &workspace)
        .expect_json();
    assert!(outside.get("git").is_none(), "{outside:?}");
    assert!(outside["claims"][0].get("git").is_none(), "{outside:?}");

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

#[test]
fn claims_reports_diverged_bases_and_origin_post_merge_ref_name() {
    let (_sandbox, a) = crate::this_build_tracker("a");
    let key = a.create("Origin-only post-merge branch");
    let merged_tip = work_on_branch(&a, "t-post", &key, "feat/peer");
    let merge = merge_no_ff(&a, "feat/peer");
    a.git(&["checkout", "-q", "feat/peer"]);
    empty_commit(a.checkout(), "post-merge origin commit");
    let post = a.git(&["rev-parse", "HEAD"]);
    a.git(&["checkout", "-q", "main"]);
    a.git(&["update-ref", "refs/remotes/origin/feat/peer", &post]);
    a.git(&["branch", "-D", "feat/peer"]);
    // Diverge origin/main (older) from local main (at merge).
    let older = a.git(&["rev-parse", "HEAD^1"]);
    a.git(&["update-ref", "refs/remotes/origin/main", &older]);

    let human = a.run(["claims"]);
    human.assert_ok();
    assert!(
        human
            .stdout
            .contains(&format!("landed ({}), +1 on origin/feat/peer", &merge[..7])),
        "{}",
        human.stdout
    );
    assert!(
        !human.stdout.contains("+1 local"),
        "must not label origin-only commits as local:\n{}",
        human.stdout
    );
    assert!(
        human.stdout.contains(&format!(
            "(git: origin/main {}, main {}, local refs only)",
            &older[..7],
            &merge[..7]
        )),
        "{}",
        human.stdout
    );

    let doc = a.expect_json(["claims"]);
    let row = json_find(&doc["claims"], "id", &key);
    assert_eq!(row["git"]["commit"].as_str(), Some(merged_tip.as_str()));
    assert_eq!(row["git"]["ahead"].as_i64(), Some(1));
    assert_eq!(row["git"]["ahead_ref"].as_str(), Some("origin/feat/peer"));
    let bases = doc["git"]["bases"].as_array().unwrap();
    assert_eq!(bases.len(), 2);
    assert_eq!(bases[0]["ref"].as_str(), Some("origin/main"));
    assert_eq!(bases[1]["ref"].as_str(), Some("main"));
}

#[test]
fn detached_work_after_branched_claim_clears_branch_in_claims_tree_and_context() {
    let (_sandbox, a) = crate::this_build_tracker("a");
    let pred = a.create("Predecessor task");
    let child = a.create_with("Dependent task", &["--deps", &format!("blocks:{pred}")]);

    a.git(&["checkout", "-q", "-b", "feat/wip", "main"]);
    a.cmd(["claim", &pred]).thread("worker").expect_json();
    a.git(&["checkout", "-q", "--detach", "HEAD"]);
    empty_commit(a.checkout(), "detached step");
    a.cmd(["comments", "add", &pred, "switched to detached"])
        .thread("worker")
        .expect_json();
    a.git(&["checkout", "-q", "main"]);

    let claims_doc = a.expect_json(["claims"]);
    assert_eq!(
        json_find(&claims_doc["claims"], "id", &pred)["branch"],
        Json::Null
    );

    let tree_doc = a.expect_json(["tree"]);
    assert!(
        json_find(&tree_doc["nodes"], "id", &pred)
            .get("branch")
            .is_none(),
        "{tree_doc:?}"
    );
    let tree_human = a.run(["tree"]);
    tree_human.assert_ok();
    assert!(
        !tree_human.stdout.contains("(feat/wip)"),
        "tree revived old branch:\n{}",
        tree_human.stdout
    );

    let ctx_doc = a.expect_json(["context", &child]);
    assert!(
        json_find(&ctx_doc["predecessors"], "id", &pred)
            .get("branch")
            .is_none(),
        "{ctx_doc:?}"
    );
}

#[test]
fn claims_and_prime_isolate_confirmed_owner_from_provisional_peer_and_unplaced_takeover() {
    let (sandbox, a) = crate::this_build_tracker("a");
    let b = crate::this_build(&sandbox, "b").synced();
    let task_provisional = a.create("Concurrent provisional vs confirmed");
    let task_takeover = a.create("Takeover without location");
    b.sync();

    // Create a merged side branch `feat/old` on both machines.
    a.git(&["checkout", "-q", "-b", "feat/old", "main"]);
    empty_commit(a.checkout(), "old merged work");
    a.git(&["push", "-q", "origin", "feat/old"]);
    merge_no_ff(&a, "feat/old");
    a.git(&["push", "-q", "origin", "main"]);
    b.git(&["fetch", "-q", "origin"]);
    b.git(&["checkout", "-q", "-b", "feat/old", "origin/feat/old"]);

    // A claims online on unmerged `feat/wip`; B claims offline concurrently on merged `feat/old`.
    a.git(&["checkout", "-q", "-b", "feat/wip", "main"]);
    empty_commit(a.checkout(), "active wip");
    a.cmd(["claim", &task_provisional])
        .thread("owner-a")
        .expect_json();
    b.cmd(["claim", &task_provisional, "--offline"])
        .thread("peer-p")
        .expect_json();
    b.sync();
    a.sync();
    a.git(&["checkout", "-q", "main"]);

    let claims_doc = a.expect_json(["claims"]);
    let row = json_find(&claims_doc["claims"], "id", &task_provisional);
    assert_eq!(row["state"].as_str(), Some("confirmed"));
    assert_eq!(row["branch"].as_str(), Some("feat/wip"));
    assert_eq!(row["git"]["status"].as_str(), Some("ahead"));

    let prime_a = a
        .cmd(["prime", "--compact"])
        .thread("observer")
        .expect_json();
    let elsewhere = json_find(&prime_a["held_by_other_threads"], "id", &task_provisional);
    assert_eq!(elsewhere["branch"].as_str(), Some("feat/wip"));
    assert_eq!(elsewhere["merged"].as_bool(), Some(false));
    assert!(
        prime_a["merged_not_closed"].as_array().unwrap().is_empty(),
        "provisional merged commit must not trigger merged warning: {prime_a:?}"
    );

    let prime_b = b
        .cmd(["prime", "--compact"])
        .thread("observer")
        .expect_json();
    let peer = json_find(&prime_b["active_peers"], "id", &task_provisional);
    assert_eq!(peer["branch"].as_str(), Some("feat/wip"));
    assert_eq!(peer["merged"].as_bool(), Some(false));

    // A claims task_takeover on merged `feat/old`, then B takes over outside any checkout (no where).
    a.git(&["checkout", "-q", "feat/old"]);
    a.cmd(["claim", &task_takeover])
        .thread("owner-a")
        .expect_json();
    a.git(&["checkout", "-q", "main"]);
    let workspace = a.store().file_name().unwrap().to_owned();
    a.cmd(["takeover", &task_takeover, "-r", "new owner"])
        .thread("owner-b")
        .cwd(sandbox.root())
        .env("BEAD_WORKSPACE", &workspace)
        .expect_json();

    let after_takeover = a.expect_json(["claims"]);
    let taken_row = json_find(&after_takeover["claims"], "id", &task_takeover);
    assert_eq!(taken_row["branch"], Json::Null);
    assert!(taken_row.get("git").is_none(), "{taken_row:?}");
}

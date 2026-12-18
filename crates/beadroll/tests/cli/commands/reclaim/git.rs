use std::fs;

use beadroll_test_support::{Json, json, json_find, json_ids, json_line};

use super::hold;
use crate::commands::claims_git::{merge_no_ff, work_on_branch};
use crate::commands::fixtures::empty_commit;

#[test]
fn landed_filter_skips_branches_with_unmerged_commits_ahead() {
    let (_sandbox, a) = crate::this_build_tracker("continued");
    let clean = a.create("cleanly merged");
    let reused = a.create("merged then continued");
    work_on_branch(&a, "alice", &clean, "feat/clean");
    merge_no_ff(&a, "feat/clean");
    a.git(&["branch", "-D", "feat/clean"]);

    work_on_branch(&a, "alice", &reused, "feat/reused");
    merge_no_ff(&a, "feat/reused");
    a.git(&["checkout", "-q", "feat/reused"]);
    empty_commit(a.checkout(), "follow-up commit");
    a.git(&["checkout", "-q", "main"]);

    let preview = a.expect_json(["reclaim", "--landed", "-r", "merged"]);
    assert_eq!(json_ids(&preview["issues"]), [clean.as_str()]);

    let applied = a.expect_json(["reclaim", "--landed", "--apply", "-r", "merged"]);
    assert_eq!(json_ids(&applied["issues"]), [clean.as_str()]);
    assert!(a.show(&clean).get("claim").is_none());
    assert!(a.show(&reused).get("claim").is_some());

    let idle = a.expect_json(["reclaim", "--idle", "0m", "-r", "review"]);
    let row = json_find(&idle["issues"], "id", &reused);
    assert_eq!(row["git"]["status"].as_str(), Some("landed"));
    assert_eq!(row["git"]["ahead"].as_i64(), Some(1));
}

#[test]
fn unfiltered_reclaim_omits_default_branch_and_unplaced_git_status() {
    let (_sandbox, a) = crate::this_build_tracker("visibility");
    let on_main = a.create("on main");
    let unplaced = a.create("without place");
    let landed = a.create("on feature branch");
    hold(&a, &on_main, "main-worker");
    work_on_branch(&a, "feat-worker", &landed, "feat/merged");
    merge_no_ff(&a, "feat/merged");
    a.git(&["branch", "-D", "feat/merged"]);

    let store = a.store();
    let workspace = store.file_name().unwrap().to_str().unwrap();
    let config = a.checkout().join(".beadroll.json");
    fs::write(
        &config,
        json_line(&json!({"workspace": workspace, "where": false})),
    )
    .unwrap();
    hold(&a, &unplaced, "unplaced-worker");
    fs::remove_file(&config).unwrap();

    let preview = a.expect_json(["reclaim", "--idle", "0m", "-r", "audit"]);
    assert_eq!(preview["count"].as_i64(), Some(3));
    assert!(
        json_find(&preview["issues"], "id", &on_main)
            .get("git")
            .is_none()
    );
    assert!(
        json_find(&preview["issues"], "id", &unplaced)
            .get("git")
            .is_none()
    );
    assert_eq!(
        json_find(&preview["issues"], "id", &landed)["git"]["status"].as_str(),
        Some("landed")
    );
    let human = a.run(["reclaim", "--idle", "0m", "-r", "audit"]);
    human.assert_ok();
    assert!(
        !human.stdout.contains("git status unknown"),
        "{}",
        human.stdout
    );
    assert_eq!(
        a.expect_json(["reclaim", &unplaced, "--dry-run", "-r", "audit"])["issues"][0].get("git"),
        None::<&Json>
    );
}

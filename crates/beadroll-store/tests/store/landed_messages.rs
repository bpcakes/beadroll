use std::io::Write as _;
use std::process::Stdio;

use beadroll_store::{DefaultBranch, HistoryBound, HistoryCompleteness};
use beadroll_test_support::{git, git_command};

use crate::landed::{EARLY_DATE, History, remove_loose_object};
use crate::settings_in;

#[test]
fn first_parent_messages_stop_at_the_history_window() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::default();
    let root = history.commit("main", &[], EARLY_DATE);
    let tip = history.chain("main", root, 2_001, EARLY_DATE + 1);
    let (settings, names) = history.import(dir.path());
    let default = DefaultBranch::find_checked(&settings).unwrap().unwrap();
    let window = default.first_parent_history().unwrap().unwrap();
    assert_eq!(window.commits.len(), 2_000);
    assert_eq!(
        window.bound,
        HistoryBound::ReachedWindowCap {
            next_seconds: Some(EARLY_DATE + 1)
        }
    );
    assert_eq!(window.completeness, HistoryCompleteness::Complete);
    assert_eq!(window.commits[0].commit.as_str(), names[&tip]);
    assert_eq!(window.commits[1_999].commit.as_str(), names[&(tip - 1_999)]);
}

#[test]
fn first_parent_messages_keep_available_tips_when_another_default_ref_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::default();
    let root = history.commit("main", &[], EARLY_DATE);
    let local_tip = history.commit("main", &[root], EARLY_DATE + 10);
    let missing_remote = history.commit("remote-only", &[local_tip], EARLY_DATE + 20);
    let (settings, names) = history.import(dir.path());
    let repo = dir.path().join("repo");
    git(
        [
            "update-ref",
            "refs/remotes/origin/main",
            &names[&missing_remote],
        ],
        Some(&repo),
    );
    git(["branch", "-D", "remote-only"], Some(&repo));
    remove_loose_object(&repo, &names[&missing_remote]);
    let default = DefaultBranch::find_checked(&settings).unwrap().unwrap();
    let window = default.first_parent_history().unwrap().unwrap();
    assert_eq!(window.completeness, HistoryCompleteness::Incomplete);
    assert_eq!(window.bound, HistoryBound::WithinWindow);
    assert_eq!(window.commits.len(), 2);
    assert_eq!(window.commits[0].commit.as_str(), names[&local_tip]);
}

#[test]
fn wrong_object_type_parent_propagates_git_error_even_if_rev_list_exits_zero() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    git(["init", "-q", "-b", "main", repo.to_str().unwrap()], None);
    let blob_path = repo.join("data.txt");
    std::fs::write(&blob_path, "not a commit\n").unwrap();
    let blob = git(["hash-object", "-w", "data.txt"], Some(&repo))
        .trim()
        .to_owned();
    let tree = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    let raw_commit = format!(
        "tree {tree}\nparent {blob}\nauthor t <t@example.invalid> 1700000000 +0000\n\
         committer t <t@example.invalid> 1700000000 +0000\n\nbad parent\n"
    );
    let mut child = git_command()
        .args([
            "hash-object",
            "-t",
            "commit",
            "-w",
            "--literally",
            "--stdin",
        ])
        .current_dir(&repo)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(raw_commit.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let commit = String::from_utf8(out.stdout).unwrap().trim().to_owned();
    git(["update-ref", "refs/heads/main", &commit], Some(&repo));
    let settings = settings_in(dir.path(), repo);
    let default = DefaultBranch::find_checked(&settings).unwrap().unwrap();
    let err = default.first_parent_history().unwrap_err();
    assert_eq!(err.code().as_str(), "GIT_ERROR", "{err}");
}

#[test]
fn non_commit_default_branch_tip_propagates_git_error() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::default();
    history.commit("main", &[], EARLY_DATE);
    let (settings, _) = history.import(dir.path());
    let repo = dir.path().join("repo");
    let blob_path = repo.join("blob.txt");
    std::fs::write(&blob_path, "blob tip\n").unwrap();
    let blob = git(["hash-object", "-w", "blob.txt"], Some(&repo))
        .trim()
        .to_owned();
    git(
        ["update-ref", "refs/remotes/origin/main", &blob],
        Some(&repo),
    );
    let default = DefaultBranch::find_checked(&settings).unwrap().unwrap();
    let err = default.first_parent_history().unwrap_err();
    assert_eq!(err.code().as_str(), "GIT_ERROR", "{err}");
}

#[test]
fn multi_tip_walk_keeps_child_ahead_of_parent_when_timestamps_match() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::default();
    let parent = history.commit("main", &[], EARLY_DATE + 100);
    let child = history.commit("main", &[parent], EARLY_DATE + 100);
    let (settings, names) = history.import(dir.path());
    let repo = dir.path().join("repo");
    git(
        ["update-ref", "refs/remotes/origin/main", &names[&parent]],
        Some(&repo),
    );
    let default = DefaultBranch::find_checked(&settings).unwrap().unwrap();
    let window = default.first_parent_history().unwrap().unwrap();
    let oids: Vec<&str> = window.commits.iter().map(|c| c.commit.as_str()).collect();
    assert_eq!(oids, [names[&child].as_str(), names[&parent].as_str()]);
}

#[test]
fn broken_default_branch_ref_propagates_git_error_instead_of_falling_back() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::default();
    let root = history.commit("main", &[], EARLY_DATE);
    let (settings, names) = history.import(dir.path());
    let repo = dir.path().join("repo");
    git(
        ["update-ref", "refs/remotes/origin/main", &names[&root]],
        Some(&repo),
    );
    std::fs::write(repo.join(".git/refs/heads/main"), "not-a-valid-oid\n").unwrap();
    let err = DefaultBranch::find_checked(&settings).unwrap_err();
    assert_eq!(err.code().as_str(), "GIT_ERROR", "{err}");
}

#[test]
fn annotated_tag_default_branch_tip_with_missing_target_propagates_git_error() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::default();
    let root = history.commit("main", &[], EARLY_DATE);
    let tagged = history.commit("tagged", &[root], EARLY_DATE + 10);
    let (settings, names) = history.import(dir.path());
    let repo = dir.path().join("repo");
    let tag_obj = git(
        [
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "tag",
            "-a",
            "-m",
            "annotated",
            "v1",
            &names[&tagged],
        ],
        Some(&repo),
    );
    let _ = tag_obj;
    let tag_oid = git(["rev-parse", "refs/tags/v1"], Some(&repo))
        .trim()
        .to_owned();
    git(["tag", "-d", "v1"], Some(&repo));
    git(["branch", "-D", "tagged"], Some(&repo));
    git(
        ["update-ref", "refs/remotes/origin/main", &tag_oid],
        Some(&repo),
    );
    remove_loose_object(&repo, &names[&tagged]);
    let default = DefaultBranch::find_checked(&settings).unwrap().unwrap();
    let err = default.first_parent_history().unwrap_err();
    assert_eq!(err.code().as_str(), "GIT_ERROR", "{err}");
}

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use beadroll_store::{
    ClaimGitStatus, ClaimQuery, DefaultBranch, PostMergeAhead, RefLocation, Settings,
};
use beadroll_test_support::git;

use crate::landed::{
    History, SideBranch, cloned, files_under, merged, merged_side_branch, remove_loose_object,
    settings_with_trace,
};

struct ClaimMatrix {
    settings: Arc<Settings>,
    names: BTreeMap<usize, String>,
    merged_tip: usize,
    merge_one: usize,
    ahead_2: usize,
    remote_only_1: usize,
    detached_wip: usize,
}

fn build_claim_matrix(dir: &Path) -> ClaimMatrix {
    let mut history = History::default();
    let root = history.commit("main", &[], 1_700_000_000);
    let merged_tip = history.commit("feat/merged", &[root], 1_700_000_010);
    let merge_one = history.commit("main", &[root, merged_tip], 1_700_000_020);
    let local_extra_1 = history.commit("feat/reused", &[merged_tip], 1_700_000_030);
    let _local_extra_2 = history.commit("feat/reused", &[local_extra_1], 1_700_000_040);
    let ahead_1 = history.commit("feat/wip", &[merge_one], 1_700_000_050);
    let ahead_2 = history.commit("feat/wip", &[ahead_1], 1_700_000_060);
    let remote_only_1 = history.commit("feat/peer", &[merge_one], 1_700_000_070);
    let remote_only_2 = history.commit("feat/peer", &[remote_only_1], 1_700_000_080);
    let _fresh = history.commit("main", &[merge_one], 1_700_000_090);
    let detached_wip = history.commit("tmp/detached", &[merge_one], 1_700_000_100);
    let (settings, names) = history.import(dir);
    let repo = dir.join("repo");
    git(["branch", "-D", "feat/merged"], Some(&repo));
    git(
        [
            "update-ref",
            "refs/remotes/origin/feat/peer",
            names[&remote_only_2].as_str(),
        ],
        Some(&repo),
    );
    git(["branch", "-D", "feat/peer"], Some(&repo));
    git(["branch", "feat/fresh", "main"], Some(&repo));
    git(["branch", "-D", "tmp/detached"], Some(&repo));
    git(
        ["update-ref", "refs/remotes/origin/main", "main"],
        Some(&repo),
    );
    ClaimMatrix {
        settings,
        names,
        merged_tip,
        merge_one,
        ahead_2,
        remote_only_1,
        detached_wip,
    }
}

#[test]
fn a_shallow_clone_calls_nothing_merged_and_reports_unknown_claim_statuses() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::default();
    let root = history.commit("main", &[], 1_700_000_000);
    let side = history.commit("side", &[root], 1_700_000_010);
    let main = history.chain("main", root, 4, 1_700_000_020);
    history.commit("main", &[main, side], 1_700_000_030);
    let (whole, names) = history.import(dir.path());
    assert_eq!(merged(&whole, &names, &[root, side]), [false, true]);
    let shallow = cloned(dir.path(), &["--depth=3"]);
    assert_eq!(merged(&shallow, &names, &[root, side]), [false, false]);
    assert_eq!(merged(&shallow, &names, &[root]), [false]);
    let default = DefaultBranch::find(&shallow).unwrap().unwrap();
    let statuses = default
        .claim_statuses(&[
            ClaimQuery {
                branch: Some("main"),
                commit: Some(names[&main].as_str()),
            },
            ClaimQuery {
                branch: Some("side"),
                commit: Some(names[&side].as_str()),
            },
            ClaimQuery {
                branch: None,
                commit: Some(names[&side].as_str()),
            },
        ])
        .unwrap();
    assert_eq!(
        statuses,
        [
            ClaimGitStatus::DefaultBranch,
            ClaimGitStatus::Unknown,
            ClaimGitStatus::Unknown,
        ]
    );
}

#[test]
fn claim_statuses_reports_landed_ahead_on_base_detached_and_not_local() {
    let dir = tempfile::tempdir().unwrap();
    let m = build_claim_matrix(dir.path());
    let default = DefaultBranch::find(&m.settings).unwrap().unwrap();
    assert_eq!(
        default.head_info().unwrap().map(|info| info.ref_name),
        Some("origin/main".to_owned())
    );
    let missing = "1111111111111111111111111111111111111111";
    let query = |branch, commit| ClaimQuery { branch, commit };
    let queries = [
        query(Some("main"), Some(m.names[&m.merge_one].as_str())),
        query(Some("feat/merged"), Some(m.names[&m.merged_tip].as_str())),
        query(Some("feat/reused"), Some(m.names[&m.merged_tip].as_str())),
        query(Some("feat/wip"), Some(m.names[&m.ahead_2].as_str())),
        query(Some("feat/peer"), Some(m.names[&m.remote_only_1].as_str())),
        query(Some("feat/fresh"), Some(m.names[&m.merge_one].as_str())),
        query(Some("feat/elsewhere"), Some(missing)),
        query(None, Some(m.names[&m.merged_tip].as_str())),
        query(None, Some(m.names[&m.detached_wip].as_str())),
        query(None, Some(missing)),
        query(None, None),
    ];
    let merge = Some(m.names[&m.merge_one].clone());
    let report = default.claim_status_report(&queries).unwrap();
    assert_eq!(report.bases.len(), 1);
    assert_eq!(report.bases[0].ref_name, "origin/main");
    assert_eq!(
        report.statuses,
        [
            ClaimGitStatus::DefaultBranch,
            ClaimGitStatus::Landed {
                merge_commit: merge.clone(),
                ahead: None,
                observed_ref: None,
                observed_commit: None,
            },
            ClaimGitStatus::Landed {
                merge_commit: merge.clone(),
                ahead: Some(PostMergeAhead {
                    commits: 2,
                    ref_name: "feat/reused".to_owned(),
                    location: RefLocation::Local,
                }),
                observed_ref: None,
                observed_commit: None,
            },
            ClaimGitStatus::Ahead {
                commits: 2,
                ref_name: Some("feat/wip".to_owned()),
            },
            ClaimGitStatus::Ahead {
                commits: 2,
                ref_name: Some("origin/feat/peer".to_owned()),
            },
            ClaimGitStatus::OnBase {
                ref_name: Some("feat/fresh".to_owned()),
            },
            ClaimGitStatus::NotLocal,
            ClaimGitStatus::Landed {
                merge_commit: merge,
                ahead: None,
                observed_ref: None,
                observed_commit: None,
            },
            ClaimGitStatus::Ahead {
                commits: 1,
                ref_name: None,
            },
            ClaimGitStatus::NotLocal,
            ClaimGitStatus::Unknown,
        ]
    );
}

#[test]
fn broken_unrelated_ref_never_fetches_or_hides_healthy_local_branches() {
    let dir = tempfile::tempdir().unwrap();
    let SideBranch { names, all, .. } = merged_side_branch(dir.path());
    let _settings = cloned(dir.path(), &["--filter=blob:none"]);
    let clone_dir = dir.path().join("clone");
    let repo = dir.path().join("repo");
    let made = [
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.invalid",
        "commit-tree",
        "-m",
        "never fetched",
        "-p",
        names[&all[6]].as_str(),
        "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
    ];
    let lacked = git(made, Some(&repo)).trim().to_owned();
    // Create a local healthy branch and an unrelated broken ref pointing to a missing object.
    git(
        ["branch", "feat/healthy", names[&all[6]].as_str()],
        Some(&clone_dir),
    );
    git(["checkout", "-q", "feat/healthy"], Some(&clone_dir));
    git(
        beadroll_test_support::GIT_IDENTITY.into_iter().chain([
            "commit",
            "--allow-empty",
            "-q",
            "-m",
            "healthy wip",
        ]),
        Some(&clone_dir),
    );
    let healthy_tip = git(["rev-parse", "HEAD"], Some(&clone_dir))
        .trim()
        .to_owned();
    git(["checkout", "-q", "main"], Some(&clone_dir));
    std::fs::write(
        clone_dir.join(".git/refs/heads/unrelated-broken"),
        format!("{lacked}\n"),
    )
    .unwrap();

    let objects = clone_dir.join(".git/objects");
    let before = files_under(&objects);
    let trace_path = dir.path().join("broken-ref-trace");
    let traced = settings_with_trace(dir.path(), clone_dir, &trace_path);
    let default = DefaultBranch::find(&traced).unwrap().unwrap();
    let statuses = default
        .claim_statuses(&[
            ClaimQuery {
                branch: Some("feat/healthy"),
                commit: Some(healthy_tip.as_str()),
            },
            ClaimQuery {
                branch: Some("unrelated-broken"),
                commit: Some(lacked.as_str()),
            },
            ClaimQuery {
                branch: Some("feat/other"),
                commit: Some(lacked.as_str()),
            },
            ClaimQuery {
                branch: None,
                commit: Some(lacked.as_str()),
            },
            ClaimQuery {
                branch: Some("side"),
                commit: Some(names[&all[2]].as_str()),
            },
        ])
        .unwrap();
    assert_eq!(
        statuses,
        [
            ClaimGitStatus::Ahead {
                commits: 1,
                ref_name: Some("feat/healthy".to_owned()),
            },
            ClaimGitStatus::Unknown,
            ClaimGitStatus::NotLocal,
            ClaimGitStatus::NotLocal,
            ClaimGitStatus::Landed {
                merge_commit: Some(names[&all[5]].clone()),
                ahead: None,
                observed_ref: None,
                observed_commit: None,
            },
        ]
    );
    assert_eq!(files_under(&objects), before);
    let trace = std::fs::read_to_string(&trace_path).unwrap();
    for transport in ["fetch", "upload-pack", "remote-"] {
        assert!(
            !trace.contains(transport),
            "attempted transport ({transport}):\n{trace}"
        );
    }
}

#[test]
fn stale_reused_or_missing_peer_commit_never_inherits_same_name_ref_merge() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::default();
    let root = history.commit("main", &[], 1_700_000_000);
    let old_tip = history.commit("old", &[root], 1_700_000_010);
    let merge = history.commit("main", &[root, old_tip], 1_700_000_020);
    let wip_after_merge = history.commit("wip", &[merge], 1_700_000_030);
    let diverged = history.commit("diverged", &[root], 1_700_000_040);
    let (settings, names) = history.import(dir.path());
    let repo = dir.path().join("repo");
    git(["branch", "-D", "wip"], Some(&repo));
    git(["branch", "-D", "diverged"], Some(&repo));
    let missing = "2222222222222222222222222222222222222222";

    let default = DefaultBranch::find(&settings).unwrap().unwrap();
    let statuses = default
        .claim_statuses(&[
            // Local `old` points to earlier merged `old_tip`, while recorded commit is unmerged child `wip_after_merge`.
            ClaimQuery {
                branch: Some("old"),
                commit: Some(names[&wip_after_merge].as_str()),
            },
            // Diverged recorded commit on reused branch name `old`.
            ClaimQuery {
                branch: Some("old"),
                commit: Some(names[&diverged].as_str()),
            },
            // Unpushed/missing peer commit on same branch name `old`.
            ClaimQuery {
                branch: Some("old"),
                commit: Some(missing),
            },
            // Genuine post-claim merge: recorded `root` is ancestor of merged `old`.
            ClaimQuery {
                branch: Some("old"),
                commit: Some(names[&root].as_str()),
            },
        ])
        .unwrap();
    assert_eq!(
        statuses,
        [
            ClaimGitStatus::Ahead {
                commits: 1,
                ref_name: None,
            },
            ClaimGitStatus::Ahead {
                commits: 1,
                ref_name: None,
            },
            ClaimGitStatus::Unknown,
            ClaimGitStatus::Landed {
                merge_commit: Some(names[&merge].clone()),
                ahead: None,
                observed_ref: Some("old".to_owned()),
                observed_commit: Some(names[&old_tip].clone()),
            },
        ]
    );
}

#[test]
fn diverged_bases_origin_post_merge_and_missing_parent_ahead_are_reported_accurately() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::default();
    let root = history.commit("main", &[], 1_700_000_000);
    let merged_tip = history.commit("feat/origin-extra", &[root], 1_700_000_010);
    let merge = history.commit("main", &[root, merged_tip], 1_700_000_020);
    let main_extra = history.commit("main", &[merge], 1_700_000_030);
    let origin_post = history.commit("feat/origin-extra", &[merged_tip], 1_700_000_040);
    let g1 = history.commit("feat/gap", &[main_extra], 1_700_000_050);
    let g2 = history.commit("feat/gap", &[g1], 1_700_000_060);
    let g3 = history.commit("feat/gap", &[g2], 1_700_000_070);
    let (settings, names) = history.import(dir.path());
    let repo = dir.path().join("repo");
    // Diverged origin/main (at merge) vs local main (at main_extra).
    git(
        [
            "update-ref",
            "refs/remotes/origin/main",
            names[&merge].as_str(),
        ],
        Some(&repo),
    );
    git(
        [
            "update-ref",
            "refs/remotes/origin/feat/origin-extra",
            names[&origin_post].as_str(),
        ],
        Some(&repo),
    );
    git(["branch", "-D", "feat/origin-extra"], Some(&repo));
    // Delete intermediate parent g2 so ahead count on feat/gap hits a gap.
    remove_loose_object(&repo, &names[&g2]);

    let default = DefaultBranch::find(&settings).unwrap().unwrap();
    let report = default
        .claim_status_report(&[
            ClaimQuery {
                branch: Some("feat/origin-extra"),
                commit: Some(names[&merged_tip].as_str()),
            },
            ClaimQuery {
                branch: Some("feat/gap"),
                commit: Some(names[&g3].as_str()),
            },
        ])
        .unwrap();
    let base_refs: Vec<&str> = report.bases.iter().map(|b| b.ref_name.as_str()).collect();
    assert_eq!(base_refs, ["origin/main", "main"]);
    assert_eq!(
        report.statuses,
        [
            ClaimGitStatus::Landed {
                merge_commit: Some(names[&merge].clone()),
                ahead: Some(PostMergeAhead {
                    commits: 1,
                    ref_name: "origin/feat/origin-extra".to_owned(),
                    location: RefLocation::RemoteTracking,
                }),
                observed_ref: None,
                observed_commit: None,
            },
            ClaimGitStatus::Unknown,
        ]
    );
}

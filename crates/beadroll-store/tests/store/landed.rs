use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use beadroll_store::{
    DefaultBranch, DefaultRefInfo, HistoryBound, HistoryCompleteness, LandedCommit, Settings,
};
use beadroll_test_support::{git, git_command};

use crate::{scrubbed_env, settings_in};

pub(crate) const EARLY_DATE: i64 = 978_307_200;
pub(crate) const LATE_DATE: i64 = 3_786_912_000;

#[derive(Default)]
pub(crate) struct History {
    stream: String,
    commits: usize,
}

impl History {
    pub(crate) fn commit(&mut self, branch: &str, parents: &[usize], date: i64) -> usize {
        self.commits += 1;
        let mark = self.commits;
        self.stream.push_str(&format!(
            "commit refs/heads/{branch}\nmark :{mark}\ncommitter t <t@example.invalid> {date} \
             +0000\ndata 0\n"
        ));
        for (at, parent) in parents.iter().enumerate() {
            let word = if at == 0 { "from" } else { "merge" };
            self.stream.push_str(&format!("{word} :{parent}\n"));
        }
        self.stream.push('\n');
        mark
    }

    pub(crate) fn chain(&mut self, branch: &str, from: usize, count: usize, date: i64) -> usize {
        (0..count).fold(from, |parent, step| {
            self.commit(branch, &[parent], date + step as i64)
        })
    }

    pub(crate) fn import(&self, dir: &Path) -> (Arc<Settings>, BTreeMap<usize, String>) {
        let repo = dir.join("repo");
        git(["init", "-q", repo.to_str().unwrap()], None);
        let marks = dir.join("marks");
        let mut export_marks = OsString::from("--export-marks=");
        export_marks.push(&marks);
        let mut import = git_command()
            .args(["fast-import", "--quiet"])
            .arg(export_marks)
            .current_dir(&repo)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = import.stdin.take().unwrap();
        input.write_all(self.stream.as_bytes()).unwrap();
        drop(input);
        assert!(import.wait().unwrap().success(), "git fast-import failed");
        let names = std::fs::read_to_string(marks).unwrap();
        let names = names
            .lines()
            .map(|line| {
                let (mark, name) = line.split_once(' ').unwrap();
                (mark[1..].parse().unwrap(), name.to_owned())
            })
            .collect();
        (settings_in(dir, repo), names)
    }
}

pub(crate) fn merged(
    settings: &Settings,
    names: &BTreeMap<usize, String>,
    numbers: &[usize],
) -> Vec<bool> {
    let default = DefaultBranch::find(settings).unwrap().unwrap();
    let asked: Vec<&str> = numbers.iter().map(|n| names[n].as_str()).collect();
    default.merged(&asked).unwrap()
}

pub(crate) struct SideBranch {
    pub(crate) settings: Arc<Settings>,
    pub(crate) names: BTreeMap<usize, String>,
    pub(crate) all: [usize; 8],
}

pub(crate) fn merged_side_branch(dir: &Path) -> SideBranch {
    let mut history = History::default();
    let root = history.commit("main", &[], 1_700_000_000);
    let m1 = history.commit("main", &[root], 1_700_000_010);
    let s1 = history.commit("side", &[m1], 1_700_000_020);
    let s2 = history.commit("side", &[s1], 1_700_000_030);
    let m2 = history.commit("main", &[m1], 1_700_000_040);
    let merge = history.commit("main", &[m2, s2], 1_700_000_050);
    let m3 = history.commit("main", &[merge], 1_700_000_060);
    let unmerged = history.commit("unmerged", &[m3], 1_700_000_070);
    let (settings, names) = history.import(dir);
    SideBranch {
        settings,
        names,
        all: [root, m1, s1, s2, m2, merge, m3, unmerged],
    }
}

pub(crate) fn cloned(dir: &Path, how: &[&str]) -> Arc<Settings> {
    let (repo, clone) = (dir.join("repo"), dir.join("clone"));
    for setting in ["uploadpack.allowFilter", "uploadpack.allowAnySHA1InWant"] {
        git(["config", setting, "true"], Some(&repo));
    }
    let from = format!("file://{}", repo.to_str().unwrap());
    let mut made = vec!["clone", "-q", "--branch=main"];
    made.extend(how);
    made.extend([from.as_str(), clone.to_str().unwrap()]);
    git(made, None);
    settings_in(dir, clone)
}

pub(crate) fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(files_under(&path));
        } else {
            files.push(path);
        }
    }
    files.sort();
    files
}

pub(crate) fn remove_loose_object(repo: &Path, sha: &str) {
    let path = repo.join(".git/objects").join(&sha[..2]).join(&sha[2..]);
    std::fs::remove_file(&path).unwrap_or_else(|e| panic!("remove {}: {e}", path.display()));
}

pub(crate) fn settings_with_trace(home: &Path, cwd: PathBuf, trace: &Path) -> Arc<Settings> {
    let mut vars = scrubbed_env();
    let config = home.join("gitconfig");
    std::fs::write(&config, "").unwrap();
    vars.insert("GIT_CONFIG_NOSYSTEM".into(), "1".into());
    vars.insert("GIT_CONFIG_GLOBAL".into(), config.into());
    vars.insert("GIT_TRACE".into(), trace.as_os_str().to_owned());
    Arc::new(
        Settings::from_process(
            vars,
            Some(cwd),
            home.as_os_str().to_owned(),
            std::env::temp_dir(),
            &|_| None,
        )
        .unwrap(),
    )
}

#[test]
fn first_parent_messages_stop_at_the_history_window() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::default();
    let root = history.commit("main", &[], EARLY_DATE);
    let tip = history.chain("main", root, 2_001, EARLY_DATE + 1);
    let (settings, names) = history.import(dir.path());
    let default = DefaultBranch::find(&settings).unwrap().unwrap();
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
    let default = DefaultBranch::find(&settings).unwrap().unwrap();
    let window = default.first_parent_history().unwrap().unwrap();
    assert_eq!(window.completeness, HistoryCompleteness::Incomplete);
    assert_eq!(window.bound, HistoryBound::WithinWindow);
    assert_eq!(window.commits.len(), 2);
    assert_eq!(window.commits[0].commit.as_str(), names[&local_tip]);
}

#[test]
fn only_what_a_merge_brought_in_is_merged() {
    let dir = tempfile::tempdir().unwrap();
    let SideBranch {
        settings,
        names,
        all,
    } = merged_side_branch(dir.path());
    let default = DefaultBranch::find(&settings).unwrap().unwrap();
    assert_eq!(default.name(), "main");
    let expected = [false, false, true, true, false, false, false, false];
    assert_eq!(merged(&settings, &names, &all), expected);
    for (number, expected) in all.iter().zip(expected) {
        assert_eq!(
            merged(&settings, &names, &[*number]),
            [expected],
            "{number}"
        );
    }
}

#[test]
fn a_name_that_is_not_a_known_commits_is_not_merged() {
    let dir = tempfile::tempdir().unwrap();
    let SideBranch {
        settings,
        names,
        all,
    } = merged_side_branch(dir.path());
    let repo = dir.path().join("repo");
    for (tag, number) in [("on-main", all[1]), ("on-side", all[2])] {
        let tagged = ["tag", "-a", "-m", "tagged", tag, names[&number].as_str()];
        git(
            beadroll_test_support::GIT_IDENTITY
                .into_iter()
                .chain(tagged),
            Some(&repo),
        );
    }
    let name_of = |tag: &str| git(["rev-parse", tag], Some(&repo)).trim().to_owned();
    let (on_main, on_side) = (name_of("on-main"), name_of("on-side"));
    let side = names[&all[2]].as_str();
    let asked = [
        &side[..12],
        "side",
        "main^2",
        "1111111111111111111111111111111111111111",
        on_main.as_str(),
        on_side.as_str(),
        side,
    ];
    let default = DefaultBranch::find(&settings).unwrap().unwrap();
    let answered = default.merged(&asked).unwrap();
    assert_eq!(answered, [false, false, false, false, false, false, true]);
    assert_eq!(default.merged(&[on_side.as_str()]).unwrap(), [false]);
    assert_eq!(default.merged(&[]).unwrap(), Vec::<bool>::new());
}

#[test]
fn commit_dates_do_not_decide_what_is_merged() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::default();
    let root = history.commit("main", &[], EARLY_DATE);
    let was_tip = history.commit("main", &[root], LATE_DATE);
    let on_side = history.commit("side", &[was_tip], LATE_DATE + 1);
    let later = history.chain("main", was_tip, 8, EARLY_DATE + 100);
    let merge = history.commit("main", &[later, on_side], EARLY_DATE + 200);
    history.chain("main", merge, 8, EARLY_DATE + 300);
    let (settings, names) = history.import(dir.path());
    assert_eq!(
        merged(&settings, &names, &[was_tip, on_side]),
        [false, true]
    );
    assert_eq!(merged(&settings, &names, &[was_tip]), [false]);
    assert_eq!(merged(&settings, &names, &[on_side]), [true]);
}

#[test]
fn a_long_history_is_batch_invariant_and_guesses_none() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::default();
    let root = history.commit("main", &[], 1_700_000_000);
    let early = history.chain("main", root, 40, 1_700_000_001);
    let old_side = history.commit("old", &[early], 1_700_000_100);
    let old_merge = history.commit("main", &[early, old_side], 1_700_000_101);
    let old_main = history.chain("main", old_merge, 10, 1_700_000_102);
    let middle = history.chain("main", old_main, 2_200, 1_700_001_000);
    let mid_side = history.commit("mid", &[middle], 1_700_009_000);
    let mid_merge = history.commit("main", &[middle, mid_side], 1_700_009_001);
    let mid_after = history.chain("main", mid_merge, 1_150, 1_700_009_002);
    let new_side = history.commit("new", &[mid_after], 1_700_020_000);
    let new_merge = history.commit("main", &[mid_after, new_side], 1_700_020_001);
    let new_main = history.chain("main", new_merge, 10, 1_700_020_002);
    history.chain("main", new_main, 40, 1_700_020_100);
    let (settings, names) = history.import(dir.path());

    // Commits beyond the fixed first-parent window stay false regardless of batch size.
    assert_eq!(
        merged(&settings, &names, &[old_side, old_main, new_side, new_main]),
        [false, false, true, false]
    );
    assert_eq!(merged(&settings, &names, &[old_side]), [false]);
    // Commits inside the fixed window (1,150+ commits back) stay true even when queried alone.
    assert_eq!(merged(&settings, &names, &[mid_side]), [true]);
    assert_eq!(
        merged(&settings, &names, &[mid_side, new_side]),
        [true, true]
    );
}

#[test]
fn recent_merges_on_a_long_history_are_all_named() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::default();
    let root = history.commit("main", &[], 1_700_000_000);
    let mut main = history.chain("main", root, 7_100, 1_700_000_001);
    let mut sides = Vec::new();
    for at in 0..7 {
        let date = 1_700_100_000 + at * 10;
        let side = history.commit(&format!("side-{at}"), &[main], date);
        main = history.commit("main", &[main, side], date + 1);
        sides.push(side);
    }
    let (settings, names) = history.import(dir.path());
    assert_eq!(merged(&settings, &names, &sides), [true; 7]);
    let mut reversed = sides.clone();
    reversed.reverse();
    assert_eq!(merged(&settings, &names, &reversed), [true; 7]);
    let with_own = [sides[0], root, main, sides[6]];
    assert_eq!(
        merged(&settings, &names, &with_own),
        [true, false, false, true]
    );
}

#[test]
fn a_merged_commit_dated_ahead_is_merged_whatever_the_walk_lists() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::default();
    let root = history.commit("main", &[], EARLY_DATE);
    let side = history.commit("side", &[root], LATE_DATE);
    let merge = history.commit("main", &[root, side], EARLY_DATE + 10);
    history.chain("main", merge, 20, EARLY_DATE + 20);
    let (settings, names) = history.import(dir.path());
    let repo = dir.path().join("repo");
    git(
        [
            "update-ref",
            "refs/remotes/origin/main",
            names[&root].as_str(),
        ],
        Some(&repo),
    );
    assert_eq!(merged(&settings, &names, &[side, root]), [true, false]);
    assert_eq!(merged(&settings, &names, &[side]), [true]);
}

#[test]
fn no_default_branch_is_found_where_there_is_none() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::default();
    history.commit("trunk", &[], 1_700_000_000);
    let (settings, _) = history.import(dir.path());
    assert!(DefaultBranch::find(&settings).unwrap().is_none());
    let outside = dir.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    let settings = settings_in(dir.path(), outside);
    assert!(DefaultBranch::find(&settings).unwrap().is_none());
}

#[test]
fn a_partial_clone_is_not_made_to_fetch_a_commit_it_lacks() {
    let dir = tempfile::tempdir().unwrap();
    let SideBranch { names, all, .. } = merged_side_branch(dir.path());
    let settings = cloned(dir.path(), &["--filter=blob:none"]);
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
    let objects = dir.path().join("clone/.git/objects");
    let before = files_under(&objects);
    let asked = [lacked.as_str(), names[&all[2]].as_str()];
    let default = DefaultBranch::find(&settings).unwrap().unwrap();
    assert_eq!(default.merged(&asked).unwrap(), [false, true]);
    assert_eq!(default.merged(&asked[..1]).unwrap(), [false]);
    assert_eq!(files_under(&objects), before);
}

#[test]
fn missing_first_parent_keeps_mainline_commit_unknown_not_landed() {
    let dir = tempfile::tempdir().unwrap();
    let SideBranch {
        settings,
        names,
        all,
    } = merged_side_branch(dir.path());
    // all = [root, m1, s1, s2, m2, merge, m3, unmerged]
    // Delete m2 (first parent of merge); m1 remains reachable from merge via second parent s2 -> s1 -> m1.
    let repo = dir.path().join("repo");
    remove_loose_object(&repo, &names[&all[4]]);
    let default = DefaultBranch::find(&settings).unwrap().unwrap();
    assert_eq!(default.merged(&[names[&all[1]].as_str()]).unwrap(), [false]);
    assert_eq!(default.landed(&[names[&all[1]].as_str()]).unwrap(), [None]);
}

#[test]
fn landed_returns_first_parent_merge_commit_across_skewed_dates_and_nested_merges() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::default();
    let root = history.commit("main", &[], EARLY_DATE);
    let inner_base = history.commit("inner", &[root], LATE_DATE + 10);
    let inner_tip = history.commit("inner", &[inner_base], LATE_DATE + 20);
    let outer_tip = history.commit("outer", &[root, inner_tip], LATE_DATE + 30);
    let main_step = history.commit("main", &[root], EARLY_DATE + 10);
    let first_merge = history.commit("main", &[main_step, outer_tip], LATE_DATE + 50);
    let second_branch = history.commit("other", &[inner_tip], EARLY_DATE + 20);
    let second_merge = history.commit("main", &[first_merge, second_branch], EARLY_DATE + 30);
    let tip = history.commit("main", &[second_merge], EARLY_DATE + 40);
    let (settings, names) = history.import(dir.path());

    let default = DefaultBranch::find(&settings).unwrap().unwrap();
    assert_eq!(
        default.head_info().unwrap(),
        Some(DefaultRefInfo {
            default_branch: "main".to_owned(),
            ref_name: "main".to_owned(),
            commit: names[&tip].clone(),
        })
    );
    let landed = default
        .landed(&[
            names[&inner_base].as_str(),
            names[&outer_tip].as_str(),
            names[&second_branch].as_str(),
            names[&main_step].as_str(),
        ])
        .unwrap();
    assert_eq!(
        landed,
        [
            Some(LandedCommit {
                merge_commit: Some(names[&first_merge].clone()),
            }),
            Some(LandedCommit {
                merge_commit: Some(names[&first_merge].clone()),
            }),
            Some(LandedCommit {
                merge_commit: Some(names[&second_merge].clone()),
            }),
            None,
        ]
    );
}

#[test]
fn merged_membership_skips_per_commit_merge_attribution_walks() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::default();
    let mut main = history.commit("main", &[], 1_700_000_000);
    let mut sides = Vec::new();
    for at in 0..25 {
        let date = 1_700_001_000 + at * 10;
        let side = history.commit(&format!("side-{at}"), &[main], date);
        main = history.commit("main", &[main, side], date + 1);
        sides.push(side);
    }
    let (_settings, names) = history.import(dir.path());
    let trace_path = dir.path().join("merged-trace");
    let traced = settings_with_trace(dir.path(), dir.path().join("repo"), &trace_path);
    let default = DefaultBranch::find(&traced).unwrap().unwrap();
    let asked: Vec<&str> = sides.iter().map(|n| names[n].as_str()).collect();
    assert_eq!(default.merged(&asked).unwrap(), [true; 25]);
    let trace = std::fs::read_to_string(&trace_path).unwrap();
    let rev_list_calls = trace
        .lines()
        .filter(|line| line.contains(" git rev-list "))
        .count();
    assert!(
        !trace.contains("--merges"),
        "merged() must not run per-commit merge walks: {trace}"
    );
    assert!(
        rev_list_calls <= 6,
        "expected O(1) rev-list calls for 25 landed commits, got {rev_list_calls}:\n{trace}"
    );
}

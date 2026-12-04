//! Which commits a merge brought into the default branch, asked of scratch repositories whose
//! histories one `git fast-import` makes.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use beadroll_store::{DefaultBranch, Settings};
use beadroll_test_support::{git, git_command};

/// A history to import: commits numbered from 1 in the order they are added, each on a branch,
/// with its parents (the first is the one its branch was at) and its date in seconds.
#[derive(Default)]
struct History {
    stream: String,
    commits: usize,
}

impl History {
    /// Adds a commit on `branch` with `parents`, dated `date`; its number.
    fn commit(&mut self, branch: &str, parents: &[usize], date: i64) -> usize {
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

    /// `count` commits on `branch`, each on the one before, the first on `from`, dated a second
    /// apart from `date`; the last one's number.
    fn chain(&mut self, branch: &str, from: usize, count: usize, date: i64) -> usize {
        (0..count).fold(from, |parent, step| {
            self.commit(branch, &[parent], date + step as i64)
        })
    }

    /// The history imported into a new repository in `dir`: the settings bead would have there,
    /// and each commit's name by its number.
    fn import(&self, dir: &Path) -> (Arc<Settings>, BTreeMap<usize, String>) {
        let repo = dir.join("repo");
        git(["init", "-q", repo.to_str().unwrap()], None);
        let marks = dir.join("marks");
        let mut import = git_command()
            .args(["fast-import", "--quiet", "--export-marks"])
            .arg(&marks)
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

/// Settings as a `bead` started in `cwd` would have them, reading no configuration of the
/// developer's and none of the repository the tests run in.
fn settings_in(home: &Path, cwd: PathBuf) -> Arc<Settings> {
    let mut vars: BTreeMap<OsString, OsString> = std::env::vars_os()
        .filter(|(name, _)| {
            let name = name.to_string_lossy();
            !["BEAD_", "CLAUDE", "CODEX", "CURSOR", "GIT_"]
                .iter()
                .any(|prefix| name.starts_with(prefix))
        })
        .collect();
    let config = home.join("gitconfig");
    std::fs::write(&config, "").unwrap();
    vars.insert("GIT_CONFIG_NOSYSTEM".into(), "1".into());
    vars.insert("GIT_CONFIG_GLOBAL".into(), config.into());
    let settings = Settings::from_process(
        vars,
        Some(cwd),
        home.as_os_str().to_owned(),
        std::env::temp_dir(),
        &|_| None,
    );
    Arc::new(settings.unwrap())
}

/// Which of the commits `numbers` name are merged, as [`DefaultBranch::merged`] answers.
fn merged(settings: &Settings, names: &BTreeMap<usize, String>, numbers: &[usize]) -> Vec<bool> {
    let default = DefaultBranch::find(settings).unwrap().unwrap();
    let asked: Vec<&str> = numbers.iter().map(|n| names[n].as_str()).collect();
    default.merged(&asked).unwrap()
}

/// A default branch with a side branch merged into it, and a branch that is not: the settings,
/// the names, and the numbers of `[root, m1, s1, s2, m2, merge, m3, unmerged]`.
fn merged_side_branch(dir: &Path) -> (Arc<Settings>, BTreeMap<usize, String>, [usize; 8]) {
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
    (settings, names, [root, m1, s1, s2, m2, merge, m3, unmerged])
}

/// Only the commits of the side branch are merged: the default branch's own commits, the merge
/// commit itself and a commit no default ref contains are not, asked together or one at a time.
#[test]
fn only_what_a_merge_brought_in_is_merged() {
    let dir = tempfile::tempdir().unwrap();
    let (settings, names, all) = merged_side_branch(dir.path());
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

/// A name git cannot be asked about, or that is no commit's own, is never merged: an
/// abbreviation, a revision expression, a name no object has, and a tag's name although the
/// commit it tags is on the default branch or was merged into it.
#[test]
fn a_name_that_is_not_a_known_commits_is_not_merged() {
    let dir = tempfile::tempdir().unwrap();
    let (settings, names, all) = merged_side_branch(dir.path());
    let repo = dir.path().join("repo");
    let identity = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
    for (tag, number) in [("on-main", all[1]), ("on-side", all[2])] {
        let tagged = ["tag", "-a", "-m", "tagged", tag, names[&number].as_str()];
        git(identity.into_iter().chain(tagged), Some(&repo));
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

/// History decides, not commit dates: a commit the default branch was at stays its own, and one a
/// merge brought in stays merged, when each is dated decades after everything made since.
#[test]
fn commit_dates_do_not_decide_what_is_merged() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::default();
    let (ahead, behind) = (3_786_912_000, 978_307_200);
    let root = history.commit("main", &[], behind);
    let was_tip = history.commit("main", &[root], ahead);
    let on_side = history.commit("side", &[was_tip], ahead + 1);
    let later = history.chain("main", was_tip, 8, behind + 100);
    let merge = history.commit("main", &[later, on_side], behind + 200);
    history.chain("main", merge, 8, behind + 300);
    let (settings, names) = history.import(dir.path());
    assert_eq!(
        merged(&settings, &names, &[was_tip, on_side]),
        [false, true]
    );
    assert_eq!(merged(&settings, &names, &[was_tip]), [false]);
    assert_eq!(merged(&settings, &names, &[on_side]), [true]);
}

/// A default branch longer than one walk covers still says what a recent merge brought in, once
/// the walk has gone below where its branch started, and leaves unsaid what lies deeper than a
/// walk goes: a merge of long ago is not found, and never guessed.
#[test]
fn a_long_history_names_recent_merges_and_guesses_none() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::default();
    let root = history.commit("main", &[], 1_700_000_000);
    let early = history.chain("main", root, 40, 1_700_000_001);
    let old_side = history.commit("old", &[early], 1_700_000_100);
    let old_merge = history.commit("main", &[early, old_side], 1_700_000_101);
    let old_main = history.chain("main", old_merge, 10, 1_700_000_102);
    let middle = history.chain("main", old_main, 2_200, 1_700_001_000);
    let new_side = history.commit("new", &[middle], 1_700_010_000);
    let new_merge = history.commit("main", &[middle, new_side], 1_700_010_001);
    let new_main = history.chain("main", new_merge, 10, 1_700_010_002);
    history.chain("main", new_main, 40, 1_700_010_100);
    let (settings, names) = history.import(dir.path());
    // four commits: one walk of 4,000 covers the whole history, and every answer is exact
    let all = [old_side, old_main, new_side, new_main];
    assert_eq!(merged(&settings, &names, &all), [true, false, true, false]);
    // two: the walk of 2,000 ends before the history does, below where the new branch started
    assert_eq!(
        merged(&settings, &names, &[new_side, new_main]),
        [true, false]
    );
    assert_eq!(merged(&settings, &names, &[new_side]), [true]);
    assert_eq!(
        merged(&settings, &names, &[old_side, old_main]),
        [false, false]
    );
    assert_eq!(merged(&settings, &names, &[old_side]), [false]);
}

/// Where the history is too long for one walk, every recent merge among the commits asked about
/// is still named, whatever their names' order, in gits that do not grow with them.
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
    // the default branch's own commits beside them, one deeper than the walks go, stay its own
    let with_own = [sides[0], root, main, sides[6]];
    assert_eq!(
        merged(&settings, &names, &with_own),
        [true, false, false, true]
    );
}

/// A commit dated ahead of the history a merge brought it into, far below the local default
/// branch's tip while the remote-tracking one still stands where the branch started, is listed by
/// the first walk although the local branch contains it, and is merged all the same.
#[test]
fn a_merged_commit_dated_ahead_is_merged_whatever_the_walk_lists() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::default();
    let (ahead, behind) = (3_786_912_000, 978_307_200);
    let root = history.commit("main", &[], behind);
    let side = history.commit("side", &[root], ahead);
    let merge = history.commit("main", &[root, side], behind + 10);
    history.chain("main", merge, 20, behind + 20);
    let (settings, names) = history.import(dir.path());
    let repo = dir.path().join("repo");
    let base = [
        "update-ref",
        "refs/remotes/origin/main",
        names[&root].as_str(),
    ];
    git(base, Some(&repo));
    assert_eq!(merged(&settings, &names, &[side, root]), [true, false]);
    assert_eq!(merged(&settings, &names, &[side]), [true]);
}

/// Without a default branch there is nothing to ask: a repository whose only branch has another
/// name, and a directory that is no repository.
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

/// A clone of the repository in `dir`, made over `file://` with `how`: its settings.
fn cloned(dir: &Path, how: &[&str]) -> Arc<Settings> {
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

/// Every file under `dir`, sorted.
fn files_under(dir: &Path) -> Vec<PathBuf> {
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

/// A partial clone would fetch an object it lacks from its remote when asked about it. A commit
/// an event recorded and the clone never received is not merged, and asking brings no object in.
#[test]
fn a_partial_clone_is_not_made_to_fetch_a_commit_it_lacks() {
    let dir = tempfile::tempdir().unwrap();
    let (_, names, all) = merged_side_branch(dir.path());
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

/// A shallow clone keeps a commit its first-parent history no longer reaches when a merged branch
/// started from it, and there it would look like one a merge brought in: nothing is called merged
/// in a shallow clone, where the same commits asked of the whole history are told apart.
#[test]
fn a_shallow_clone_calls_nothing_merged() {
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
}

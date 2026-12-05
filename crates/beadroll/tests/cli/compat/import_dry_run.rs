use std::path::Path;

use beadroll_test_support::{Json, Machine, code, git};

const EXPORT: &str = concat!(
    "{\"id\":\"ex-1\",\"title\":\"one\",\"status\":\"open\"}\n",
    "{\"id\":\"ex-2\",\"title\":\"two\",\"status\":\"in_progress\",\"dependencies\":",
    "[{\"issue_id\":\"ex-2\",\"depends_on_id\":\"ex-9\",\"type\":\"blocks\"}]}\n",
    "{\"id\":\"ex-3\",\"title\":\"three\",\"status\":\"closed\",",
    "\"closed_at\":\"2026-01-02T00:00:00Z\"}\n",
);

fn beads_file(machine: &Machine, text: &str) -> String {
    let dir = machine.checkout().join(".beads");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("issues.jsonl"), text).unwrap();
    ".beads/issues.jsonl".to_owned()
}

fn commit<'a>(args: &[&'a str]) -> Vec<&'a str> {
    let identity = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
    let mut command = identity.to_vec();
    command.push("commit");
    command.extend(args);
    command
}

fn published(origin: &Path) -> bool {
    !git(
        ["ls-remote", origin.to_str().unwrap(), "refs/beads/journal"],
        None,
    )
    .is_empty()
}

fn answer(machine: &Machine, args: &[&str]) -> Json {
    let run = machine.cmd(args.iter().chain(&["--json"])).run();
    assert_eq!(run.returncode(), 0, "{}", run.stderr);
    beadroll_test_support::parse_json(&run.stdout).unwrap()
}

#[test]
fn init_says_what_it_would_import_and_writes_nothing() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let file = beads_file(&a, EXPORT);
    let said = answer(&a, &["init", "--import", &file, "--dry-run"]);
    assert_eq!(said["importable"], Json::Bool(true));
    assert_eq!(said["new"].as_i64(), Some(3));
    assert_eq!(said["known"].as_i64(), Some(0));
    assert_eq!(said["statuses"]["in_progress"].as_i64(), Some(1));
    assert_eq!(said["unowned"][0].as_str(), Some("ex-2"));
    assert_eq!(said["waiting"][0].as_str(), Some("ex-9"));
    assert!(!sandbox.root().join("home-a").exists());
    assert!(!published(sandbox.origin()));
    let human = a.run(["init", "--import", &file, "--dry-run"]);
    assert!(
        human
            .stdout
            .contains("Would import 3 issues from .beads/issues.jsonl"),
        "{}",
        human.stdout
    );
    assert!(
        human.stdout.contains("The remote was not asked"),
        "{}",
        human.stdout
    );
    let done = a.bead(["init", "--import", &file]).unwrap();
    assert_eq!(done["imported"].as_i64(), Some(3));
    assert!(published(sandbox.origin()));
}

#[test]
fn every_problem_is_listed_and_the_dry_run_still_answers() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let text = format!(
        "{EXPORT}{{\"_type\":\"memory\",\"key\":\"a\",\"value\":\"x\"}}\n\
         {{\"_type\":\"memory\",\"key\":\"b\",\"value\":\"y\"}}\n{{\"id\":\"ex-1\",\"title\":\"again\"}}\n"
    );
    let file = beads_file(&a, &text);
    let said = answer(&a, &["init", "--import", &file, "--dry-run"]);
    assert_eq!(said["importable"], Json::Bool(false));
    let problems: Vec<&str> = (said["problems"].as_array().unwrap().iter())
        .map(|p| p.as_str().unwrap())
        .collect();
    assert_eq!(
        problems,
        [
            ".beads/issues.jsonl:4: a Beads memory record (\"_type\": \"memory\"): an export \
             holding memories is refused whole; export the issues alone",
            ".beads/issues.jsonl:5: a Beads memory record (\"_type\": \"memory\"): an export \
             holding memories is refused whole; export the issues alone",
            ".beads/issues.jsonl:6: record id 'ex-1' repeats record 1",
        ]
    );
    let human = a.run(["init", "--import", &file, "--dry-run"]);
    assert_eq!(human.returncode(), 0, "{}", human.stderr);
    assert!(
        human
            .stdout
            .contains("Would refuse .beads/issues.jsonl: 3 problems"),
        "{}",
        human.stdout
    );
    let refused = a.run(["init", "--import", &file, "--json"]);
    assert_eq!(code(&refused), "VALIDATION", "{}", refused.stderr);
}

#[test]
fn a_worktree_is_judged_in_its_own_repository_whatever_the_callers_git_dir() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let checkout = a.checkout();
    let file = beads_file(&a, EXPORT);
    let at = Some(checkout);
    git(["add", ".beads"], at);
    git(commit(&["-q", "-m", "tracker"]), at);
    let committed = checkout.with_file_name("committed-tree");
    let tree = committed.to_str().unwrap();
    git(["worktree", "add", "-q", "-b", "committed", tree], at);
    let more = format!("{EXPORT}{{\"id\":\"ex-4\",\"title\":\"four\"}}\n");
    std::fs::write(committed.join(".beads/issues.jsonl"), &more).unwrap();
    git(
        commit(&["-q", "-am", "tracker work there"]),
        Some(&committed),
    );
    let dot_git = checkout.join(".git");
    let said = a
        .cmd(["init", "--import", &file, "--dry-run", "--json"])
        .env("GIT_DIR", &dot_git)
        .env("GIT_INDEX_FILE", dot_git.join("index"))
        .run();
    assert_eq!(said.returncode(), 0, "{}", said.stderr);
    let said: Json = beadroll_test_support::parse_json(&said.stdout).unwrap();
    let trees = said["elsewhere"]["worktrees"]
        .as_array()
        .map(<[Json]>::to_vec);
    assert_eq!(
        trees.unwrap_or_default(),
        Vec::<Json>::new(),
        "a clean worktree was named: {said:?}"
    );
}

#[test]
fn branches_and_worktrees_with_tracker_changes_the_checkout_lacks_are_named() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let checkout = a.checkout();
    let file = beads_file(&a, EXPORT);
    let at = Some(checkout);
    git(["add", ".beads"], at);
    git(commit(&["-q", "-m", "tracker"]), at);
    git(["branch", "behind", "HEAD~1"], at);
    git(["checkout", "-q", "-b", "ahead"], at);
    let more = format!("{EXPORT}{{\"id\":\"ex-4\",\"title\":\"four\"}}\n");
    beads_file(&a, &more);
    git(commit(&["-q", "-am", "tracker work"]), at);
    git(commit(&["-q", "--allow-empty", "-m", "code work"]), at);
    git(["checkout", "-q", "-"], at);
    let changed = checkout.with_file_name("changed-tree");
    let clean = checkout.with_file_name("clean-tree");
    for (tree, branch) in [(&changed, "changed"), (&clean, "clean")] {
        git(
            [
                "worktree",
                "add",
                "-q",
                "-b",
                branch,
                tree.to_str().unwrap(),
            ],
            at,
        );
    }
    std::fs::write(changed.join(".beads/issues.jsonl"), &more).unwrap();
    let said = answer(&a, &["init", "--import", &file, "--dry-run"]);
    let refs = said["elsewhere"]["refs"].as_array().unwrap();
    assert_eq!(refs.len(), 1, "{refs:?}");
    assert_eq!(refs[0]["ref"].as_str(), Some("refs/heads/ahead"));
    assert_eq!(refs[0]["commits"].as_i64(), Some(1));
    let trees = said["elsewhere"]["worktrees"].as_array().unwrap();
    assert_eq!(trees.len(), 1, "{trees:?}");
    assert!(
        trees[0].as_str().unwrap().ends_with("changed-tree"),
        "{trees:?}"
    );
    let human = a.run(["init", "--import", &file, "--dry-run"]);
    assert!(
        human
            .stdout
            .contains("refs/heads/ahead: 1 commit touching it that HEAD has not"),
        "{}",
        human.stdout
    );
    let sub = checkout.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let from_sub = a
        .cmd([
            "init",
            "--import",
            "../.beads/issues.jsonl",
            "--dry-run",
            "--json",
        ])
        .cwd(&sub)
        .run();
    assert_eq!(from_sub.returncode(), 0, "{}", from_sub.stderr);
    let said = beadroll_test_support::parse_json(&from_sub.stdout).unwrap();
    assert_eq!(
        said["elsewhere"]["refs"].as_array().map(<[Json]>::len),
        Some(1),
        "{said:?}"
    );
    assert_eq!(
        said["elsewhere"]["worktrees"].as_array().map(<[Json]>::len),
        Some(1)
    );
}

#[test]
fn another_worktrees_index_is_left_as_it_is() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let checkout = a.checkout();
    let file = beads_file(&a, EXPORT);
    let at = Some(checkout);
    git(["add", ".beads"], at);
    git(commit(&["-q", "-m", "tracker"]), at);
    let tree = checkout.with_file_name("other-tree");
    git(
        [
            "worktree",
            "add",
            "-q",
            "-b",
            "other",
            tree.to_str().unwrap(),
        ],
        at,
    );
    let copy = tree.join(".beads/issues.jsonl");
    std::fs::write(&copy, std::fs::read(&copy).unwrap()).unwrap();
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
    let written = std::fs::File::options().write(true).open(&copy).unwrap();
    written.set_modified(later).unwrap();
    let index = checkout.join(".git/worktrees/other-tree/index");
    let before = std::fs::read(&index).unwrap();
    let said = answer(&a, &["init", "--import", &file, "--dry-run"]);
    assert_eq!(
        said["elsewhere"]["worktrees"].as_array().map(<[Json]>::len),
        Some(0)
    );
    assert_eq!(std::fs::read(&index).unwrap(), before);
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct FileEntry {
    path: std::path::PathBuf,
    len: u64,
    modified: std::time::SystemTime,
}

fn files(store: &Path) -> Vec<FileEntry> {
    let mut found = Vec::new();
    let mut folders = vec![store.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).unwrap() {
            let path = entry.unwrap().path();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                folders.push(path.clone());
            }
            found.push(FileEntry {
                path,
                len: meta.len(),
                modified: meta.modified().unwrap(),
            });
        }
    }
    found.sort();
    found
}

#[test]
fn a_dry_run_writes_nothing_in_a_store_either() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let file = beads_file(&a, EXPORT);
    a.bead(["init", "--import", &file, "--offline"]);
    let store = a.store();
    for name in ["projection", "projection-texts"] {
        let _ = std::fs::remove_file(store.join(name));
    }
    let before = files(&store);
    let more = format!("{EXPORT}{{\"id\":\"ex-4\",\"title\":\"four\"}}\n");
    let file = beads_file(&a, &more);
    answer(&a, &["import", &file, "--dry-run"]);
    answer(&a, &["init", "--import", &file, "--dry-run"]);
    assert_eq!(files(&store), before);
}

#[test]
fn import_plans_against_the_tracker_here() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let file = beads_file(&a, EXPORT);
    a.bead(["init", "--import", &file]);
    let events = a.bead(["log"]).unwrap().as_array().unwrap().len();
    let more = format!("{EXPORT}{{\"id\":\"ex-4\",\"title\":\"four\"}}\n");
    let file = beads_file(&a, &more);
    let said = answer(&a, &["import", &file, "--dry-run"]);
    assert_eq!(said["importable"], Json::Bool(true));
    assert_eq!(
        (said["new"].as_i64(), said["known"].as_i64()),
        (Some(1), Some(3))
    );
    assert_eq!(a.bead(["log"]).unwrap().as_array().unwrap().len(), events);
}

#[test]
fn init_dry_run_needs_an_import() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let refused = a.run(["init", "--dry-run", "--json"]);
    assert_eq!(refused.returncode(), 2, "{}", refused.stderr);
    assert_eq!(code(&refused), "USAGE");
    assert!(!sandbox.root().join("home-a").exists());
}

#[test]
fn a_dry_run_refuses_what_it_would_not_apply() {
    let sandbox = crate::sandbox();
    let machine = Machine::new(&sandbox, "a");
    let export = sandbox.root().join("export.jsonl");
    std::fs::write(&export, EXPORT).unwrap();
    let export = export.to_str().unwrap();
    for extra in [&["--tracked"][..], &["--remote", "origin"]] {
        let args = ["init", "--dry-run", "--import", export]
            .into_iter()
            .chain(extra.iter().copied());
        let refused = machine.run(args.chain(["--json"]));
        assert_eq!(code(&refused), "USAGE", "{extra:?}: {}", refused.stderr);
    }
    assert!(
        !machine.checkout().join(".beadroll.json").exists(),
        "a tracked file was written"
    );
    let prefixed = [
        "init",
        "--dry-run",
        "--import",
        export,
        "--prefix",
        "ex",
        "--json",
    ];
    let planned = machine.run(prefixed);
    assert_eq!(planned.returncode(), 0, "{}", planned.stderr);
    assert!(!machine.home().exists(), "a dry run started a tracker");
}

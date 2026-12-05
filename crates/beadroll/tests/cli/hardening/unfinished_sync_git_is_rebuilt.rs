use std::path::{Path, PathBuf};

use beadroll_test_support::{Machine, Sandbox};

struct Setup {
    a: Machine,
    b: Machine,
    issue: String,
}

fn set_up(sandbox: &Sandbox) -> Setup {
    let config = sandbox.root().join("global.gitconfig");
    std::fs::write(&config, "").expect("the scratch config");
    let (mut a, mut b) = (Machine::new(sandbox, "a"), Machine::new(sandbox, "b"));
    for m in [&mut a, &mut b] {
        m.extra
            .insert("GIT_CONFIG_GLOBAL".into(), config.as_os_str().to_owned());
        m.extra.insert("GIT_CONFIG_NOSYSTEM".into(), "1".into());
    }
    a.bead(["init", "--prefix", "wd"]);
    let created = a
        .bead(["create", "one"])
        .expect("bead create prints the issue");
    let issue = created["id"].as_str().expect("an id").to_owned();
    a.bead(["sync"]);
    Setup { a, b, issue }
}

fn assert_b_works(a: &Machine, b: &Machine, issue: &str, after: &str) {
    let sync = b.run(["sync", "--json"]);
    assert_eq!(sync.returncode(), 0, "sync after {after}: {}", sync.stderr);
    let claim = b.run(["claim", issue, "--json"]);
    assert_eq!(
        claim.returncode(),
        0,
        "claim after {after}: {}",
        claim.stderr
    );
    a.bead(["sync"]);
    assert_eq!(
        a.show(issue)["status"].as_str(),
        Some("in_progress"),
        "the claim was not published"
    );
}

fn files_under(dir: &Path) -> Vec<String> {
    let mut names = Vec::new();
    let mut folders: Vec<PathBuf> = vec![dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).expect("a folder of the walk") {
            let entry = entry.expect("a directory entry");
            let path = entry.path();
            if entry.file_type().expect("its type").is_dir() {
                folders.push(path);
            } else if path.is_file() {
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    names
}

#[test]
fn git_work_tree_at_first_contact() {
    let sandbox = crate::sandbox();
    let Setup { a, b, issue } = set_up(&sandbox);
    let first = b
        .cmd(["sync", "--json"])
        .env("GIT_WORK_TREE", b.checkout())
        .run();
    assert_eq!(
        first.returncode(),
        0,
        "first sync with GIT_WORK_TREE set: {}",
        first.stderr
    );
    assert_b_works(&a, &b, &issue, "a first contact with GIT_WORK_TREE set");
}

#[test]
fn sync_git_left_empty_by_an_interrupted_init_is_completed() {
    let sandbox = crate::sandbox();
    let Setup { a, b, issue } = set_up(&sandbox);
    b.bead(["sync"]);
    let sync_git = b.store().join("sync.git");
    std::fs::remove_dir_all(&sync_git).expect("b's sync.git");
    std::fs::create_dir(&sync_git).expect("an empty sync.git");
    assert_b_works(&a, &b, &issue, "finding sync.git empty");
}

#[test]
fn caller_object_directory_never_reaches_sync_git() {
    let sandbox = crate::sandbox();
    let Setup { a, b, issue } = set_up(&sandbox);
    let objects = sandbox.root().join("caller-objects");
    std::fs::create_dir(&objects).expect("the caller's object directory");
    let first = b
        .cmd(["sync", "--json"])
        .env("GIT_OBJECT_DIRECTORY", &objects)
        .run();
    assert_eq!(first.returncode(), 0, "{}", first.stderr);
    assert_eq!(
        files_under(&objects),
        Vec::<String>::new(),
        "bead wrote sync.git's objects into the caller's object directory"
    );
    assert_b_works(
        &a,
        &b,
        &issue,
        "a first contact with GIT_OBJECT_DIRECTORY set",
    );
    let later = b
        .cmd(["sync", "--json"])
        .env("GIT_OBJECT_DIRECTORY", &objects)
        .run();
    assert_eq!(later.returncode(), 0, "{}", later.stderr);
    assert_eq!(
        files_under(&objects),
        Vec::<String>::new(),
        "a later sync wrote sync.git's objects into the caller's object directory"
    );
}

#[test]
fn sync_git_without_objects_is_completed() {
    let sandbox = crate::sandbox();
    let Setup { a, b, issue } = set_up(&sandbox);
    b.bead(["sync"]);
    let objects = b.store().join("sync.git").join("objects");
    std::fs::remove_dir_all(objects).expect("sync.git's objects");
    assert_b_works(&a, &b, &issue, "finding sync.git without objects/");
}

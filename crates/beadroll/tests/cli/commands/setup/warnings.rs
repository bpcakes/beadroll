use beadroll_core::json::{Format, write};
use beadroll_test_support::{Json, Machine, git};

use super::{commit, commit_tracked_file, json, tracked_file};

fn change_tracked_file(machine: &Machine) {
    let mut changed = tracked_file(machine);
    if let Json::Object(fields) = &mut changed {
        fields.insert("where".into(), Json::Bool(false));
    }
    let body = write(&changed, Format::INDENTED).expect("JSON text");
    std::fs::write(machine.checkout().join(".beadroll.json"), body).expect("the tracked file");
}

#[test]
fn info_and_prime_warn_about_a_tracked_file_the_others_do_not_see() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    commit(&a, &["config", "status.showUntrackedFiles", "no"]);
    json(&a, &["init", "--tracked", "--prefix", "ex"]);
    let warning = || -> Option<String> {
        json(&a, &["info"])["tracked_config_warning"]
            .as_str()
            .map(str::to_owned)
    };
    let said = warning().expect("a warning");
    assert!(
        said.starts_with(".beadroll.json is not committed"),
        "{said}"
    );
    let primed = a.run(["prime"]);
    let first = "Warning: .beadroll.json is not committed";
    assert!(primed.stdout.contains(first), "{}", primed.stdout);
    commit(&a, &["add", ".beadroll.json"]);
    let said = warning().expect("a warning");
    assert!(
        said.starts_with(".beadroll.json is added but not committed"),
        "{said}"
    );
    commit(&a, &["commit", "-q", "-m", "tracker"]);
    let said = warning().expect("a warning");
    assert!(said.contains("not on origin's default branch"), "{said}");
    commit(&a, &["push", "-q", "origin", "HEAD:main"]);
    assert_eq!(warning(), None);
    assert!(!a.run(["prime"]).stdout.contains("Warning:"));
    change_tracked_file(&a);
    let said = warning().expect("a warning");
    assert!(
        said.starts_with(".beadroll.json differs from its committed copy"),
        "{said}"
    );
}

#[test]
fn a_checkout_without_origin_head_says_it_cannot_tell() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    commit(&a, &["remote", "set-head", "origin", "-d"]);
    json(&a, &["init", "--tracked", "--prefix", "ex"]);
    commit_tracked_file(&a);
    let info = json(&a, &["info"]);
    let said = info["tracked_config_warning"].as_str().expect("a warning");
    assert!(
        said.contains("`git remote set-head origin --auto`"),
        "{said}"
    );
    commit(&a, &["remote", "set-head", "origin", "--auto"]);
    assert_eq!(json(&a, &["info"])["tracked_config_warning"].as_str(), None);
}

#[test]
fn a_change_git_status_does_not_show_is_still_warned_about() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    json(&a, &["init", "--tracked", "--prefix", "ex"]);
    commit_tracked_file(&a);
    assert_eq!(json(&a, &["info"])["tracked_config_warning"].as_str(), None);
    commit(&a, &["update-index", "--skip-worktree", ".beadroll.json"]);
    change_tracked_file(&a);
    let info = json(&a, &["info"]);
    let said = info["tracked_config_warning"].as_str().expect("a warning");
    assert!(
        said.starts_with(".beadroll.json differs from its committed copy"),
        "{said}"
    );
}

#[test]
fn line_endings_git_converts_are_no_change() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    json(&a, &["init", "--tracked", "--prefix", "ex"]);
    commit_tracked_file(&a);
    commit(&a, &["config", "core.autocrlf", "true"]);
    let path = a.checkout().join(".beadroll.json");
    std::fs::remove_file(&path).expect("the tracked file");
    commit(&a, &["checkout", "--", ".beadroll.json"]);
    let body = std::fs::read_to_string(&path).expect("the tracked file");
    assert!(body.contains("\r\n"), "{body:?}");
    assert_eq!(git(["status", "--porcelain"], Some(a.checkout())), "");
    assert_eq!(json(&a, &["info"])["tracked_config_warning"].as_str(), None);
}

#[test]
fn a_committed_file_missing_here_is_still_checked_against_the_default_branch() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    json(&a, &["init", "--tracked", "--prefix", "ex"]);
    commit(&a, &["add", ".beadroll.json"]);
    commit(&a, &["commit", "-q", "-m", "tracker"]);
    std::fs::remove_file(a.checkout().join(".beadroll.json")).expect("the tracked file");
    let info = json(&a, &["info"]);
    let said = info["tracked_config_warning"].as_str().expect("a warning");
    assert!(said.contains("not on origin's default branch"), "{said}");
    commit(&a, &["push", "-q", "origin", "HEAD:main"]);
    assert_eq!(json(&a, &["info"])["tracked_config_warning"].as_str(), None);
}

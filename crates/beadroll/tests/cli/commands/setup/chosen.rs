use std::path::{Path, PathBuf};

use beadroll_test_support::{Json, Machine, code, git, parse_json, path_text};

use super::remotes::save_remote;
use super::{commit, json, tracked_file};

fn meta(path: &str) -> Json {
    let body = std::fs::read_to_string(Path::new(path).join("meta.json")).expect("a meta.json");
    parse_json(&body).expect("valid JSON")
}

fn holds_tracker(remote: &Path) -> bool {
    let refs = ["--git-dir", path_text(remote), "for-each-ref", "refs/beads"];
    !git(refs, None).is_empty()
}

#[test]
fn a_remote_chosen_by_its_name_follows_its_url() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let init = json(&a, &["init", "--prefix", "ex"]);
    let store = init["path"].as_str().expect("a path").to_owned();
    let (first, second) = (sandbox.bare("first.git"), sandbox.bare("second.git"));
    commit(&a, &["remote", "add", "tracker", path_text(&first)]);
    json(&a, &["sync", "--remote", "tracker"]);
    assert_eq!(meta(&store)["remote"].as_str(), Some("tracker"));
    commit(&a, &["remote", "set-url", "tracker", path_text(&second)]);
    json(&a, &["create", "after the move"]);
    assert!(holds_tracker(&second), "a write did not follow the name");
}

#[test]
fn origins_own_url_given_is_reached_as_origin() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let init = json(&a, &["init", "--prefix", "ex"]);
    let store = init["path"].as_str().expect("a path").to_owned();
    let own = format!("file://{}", path_text(sandbox.origin()));
    commit(&a, &["remote", "set-url", "--push", "origin", &own]);
    let pushed = sandbox.bare("push.git");
    let rewrite = format!("url.{}.pushInsteadOf", path_text(&pushed));
    commit(&a, &["config", &rewrite, &own]);
    json(&a, &["create", "--offline", "waiting"]);
    json(&a, &["sync", "--remote", &own]);
    json(&a, &["create", "after"]);
    assert!(
        !holds_tracker(&pushed),
        "a publish went where the rule sends the URL"
    );
    assert_eq!(meta(&store)["remote"], Json::Null, "origin was remembered");
}

#[test]
fn origin_spelled_otherwise_is_origin_unless_a_rule_rewrites_it() {
    let sandbox = crate::sandbox();
    let https = "https://example.invalid/org/repo.git";
    let remembered = |machine: &Machine| {
        let ssh = "git@example.invalid:org/repo.git";
        commit(machine, &["remote", "set-url", "origin", ssh]);
        let args = ["init", "--prefix", "ex", "--offline", "--remote", https];
        let init = json(machine, &args);
        meta(init["path"].as_str().expect("a path"))["remote"].clone()
    };
    let a = Machine::new(&sandbox, "a");
    assert_eq!(remembered(&a), Json::Null, "origin was remembered");
    let b = Machine::new(&sandbox, "b");
    let rule = "url.ssh://elsewhere.invalid/.insteadOf";
    commit(&b, &["config", rule, "https://example.invalid/"]);
    assert_eq!(remembered(&b), Json::Str(https.into()));
}

#[test]
fn origins_path_spelled_as_a_url_is_a_url_of_its_own() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let spelled = format!("file://{}", path_text(sandbox.origin()));
    let elsewhere = sandbox.bare("elsewhere.git");
    let rule = format!("url.file://{}.insteadOf", path_text(&elsewhere));
    commit(&a, &["config", &rule, &spelled]);
    let init = ["init", "--tracked", "--prefix", "ex", "--remote", &spelled];
    json(&a, &init);
    assert_eq!(tracked_file(&a)["remote"].as_str(), Some(spelled.as_str()));
    assert!(
        holds_tracker(&elsewhere),
        "init did not go where git takes the URL"
    );
    assert!(
        !holds_tracker(sandbox.origin()),
        "init took the URL for origin"
    );
}

#[test]
fn a_tracked_path_one_dot_git_apart_is_a_change() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let (plain, dotted) = (sandbox.bare("tracker"), sandbox.bare("tracker.git"));
    let init = [
        "init",
        "--tracked",
        "--prefix",
        "ex",
        "--remote",
        path_text(&dotted),
    ];
    json(&a, &init);
    let tracked = a.checkout().join(".beadroll.json");
    let body = std::fs::read_to_string(&tracked).expect("a .beadroll.json");
    std::fs::write(
        &tracked,
        body.replace(path_text(&dotted), path_text(&plain)),
    )
    .expect("the file");
    assert_eq!(code(&a.run(["sync", "--json"])), "CONFIG");
    assert!(
        !holds_tracker(&plain),
        "the store moved to the other repository"
    );
}

#[test]
fn a_name_rewritten_to_a_relative_path_is_compared_from_the_top() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let tracker = sandbox.bare("tracker.git");
    commit(&a, &["config", "url.../.insteadOf", "company:"]);
    commit(&a, &["remote", "add", "tracker", "company:tracker.git"]);
    let init = ["init", "--tracked", "--prefix", "ex", "--remote", "tracker"];
    let store = PathBuf::from(json(&a, &init)["path"].as_str().expect("a path"));
    save_remote(&store, path_text(&tracker));
    let below = a.checkout().join("src");
    std::fs::create_dir(&below).expect("a subdirectory");
    let synced = a.cmd(["sync", "--json"]).cwd(&below).run();
    assert_eq!(synced.returncode(), 0, "{}", synced.stderr);
}

#[test]
fn origin_is_reached_as_configured_where_a_rule_rewrites_it() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let tracker = sandbox.bare("tracker.git");
    let rule = format!("url.{}/.insteadOf", path_text(sandbox.root()));
    commit(&a, &["config", &rule, "company/"]);
    commit(&a, &["remote", "set-url", "origin", "company/tracker.git"]);
    json(&a, &["init", "--prefix", "ex", "--remote", "origin"]);
    let tip = || {
        let ask = [
            "--git-dir",
            path_text(&tracker),
            "rev-parse",
            "refs/beads/journal",
        ];
        git(ask, None)
    };
    let before = tip();
    json(&a, &["create", "after"]);
    assert_ne!(
        tip(),
        before,
        "a write went elsewhere than git takes origin"
    );
}

#[test]
fn origins_relative_path_made_absolute_is_a_url_of_its_own() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let coord = sandbox.bare("coord.git");
    commit(&a, &["remote", "set-url", "origin", "../coord.git"]);
    json(&a, &["init", "--prefix", "ex"]);
    let elsewhere = sandbox.bare("elsewhere.git");
    let rule = format!("url.{}.insteadOf", path_text(&elsewhere));
    commit(&a, &["config", &rule, path_text(&coord)]);
    json(&a, &["sync", "--remote", path_text(&coord)]);
    assert!(
        holds_tracker(&elsewhere),
        "the sync took the URL for origin"
    );
}

#[test]
fn a_saved_url_for_a_name_with_a_password_is_still_that_remote() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let init = json(&a, &["init", "--prefix", "ex", "--offline"]);
    let store = PathBuf::from(init["path"].as_str().expect("a path"));
    let url = "https://example.invalid/org/tracker.git";
    let configured = "https://user:secret@example.invalid/org/tracker.git";
    commit(&a, &["remote", "add", "tracker", configured]);
    let tracked = a.checkout().join(".beadroll.json");
    std::fs::write(tracked, "{\"remote\": \"tracker\"}\n").expect("a tracked file");
    save_remote(&store, url);
    let info = json(&a, &["info"]);
    assert_eq!(info["remote"].as_str(), Some(url), "{info:?}");
}

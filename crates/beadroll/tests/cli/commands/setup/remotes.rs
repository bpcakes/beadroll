use std::path::{Path, PathBuf};

use beadroll_core::json::{Format, write};
use beadroll_test_support::{Json, Machine, Sandbox, code, executable, git, parse_json, path_text};

use super::{
    alias_both_ways, clone_mirror, commit_tracked_file, json, origin_with_push_rewrite, refs,
    set_origin, subdirectory, titles, tracked_file,
};

pub(super) const INIT_TRACKER: [&str; 6] =
    ["init", "--tracked", "--prefix", "ex", "--remote", "tracker"];

pub(super) fn add_rewritten_tracker(machine: &Machine, rule: &str) {
    machine.git(&["config", rule, "company:"]);
    machine.git(&["remote", "add", "tracker", "company:tracker.git"]);
}

pub(super) fn remember_tracker(machine: &Machine, tracker: &Path) -> PathBuf {
    let store = PathBuf::from(
        json(machine, &INIT_TRACKER)["path"]
            .as_str()
            .expect("a path"),
    );
    save_remote(&store, path_text(tracker));
    store
}

pub(super) fn offline_store(machine: &Machine) -> PathBuf {
    let init = json(machine, &["init", "--prefix", "ex", "--offline"]);
    PathBuf::from(init["path"].as_str().expect("a path"))
}

pub(super) fn track_by_name(machine: &Machine) {
    let tracked = machine.checkout().join(".beadroll.json");
    std::fs::write(tracked, "{\"remote\": \"tracker\"}\n").expect("a tracked file");
}

pub(super) fn save_remote(store: &Path, remote: &str) {
    let path = store.join("meta.json");
    let body = std::fs::read_to_string(&path).expect("a meta.json");
    let mut meta = parse_json(&body).expect("valid JSON");
    if let Json::Object(fields) = &mut meta {
        fields.insert("remote".into(), Json::Str(remote.to_owned()));
    }
    let body = write(&meta, Format::INDENTED).expect("JSON text");
    std::fs::write(&path, body).expect("the meta.json");
}

#[test]
fn init_tracked_given_origins_url_stores_its_name() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let origin = path_text(sandbox.origin());
    json(
        &a,
        &["init", "--tracked", "--prefix", "ex", "--remote", origin],
    );
    assert_eq!(tracked_file(&a)["remote"].as_str(), Some("origin"));
    json(&a, &["create", "before the move"]);
    let moved = clone_mirror(&sandbox, "moved.git");
    set_origin(&a, &moved);
    json(&a, &["create", "after the move"]);
    let synced = json(&a, &["sync"]);
    let resolved = moved.canonicalize().expect("the moved remote");
    assert_eq!(synced["remote"].as_str(), Some(path_text(&resolved)));
    let b = Machine::new(&sandbox, "b");
    set_origin(&b, &moved);
    a.git(&["push", "-q", "origin", "HEAD:main"]);
    json(&b, &["sync"]);
    assert_eq!(titles(&b), ["after the move", "before the move"]);
}

fn branches_only(sandbox: &Sandbox, path: &Path) {
    git(
        ["init", "-q", "--bare", "-b", "main", path_text(path)],
        None,
    );
    let origin = path_text(sandbox.origin());
    let pushed = [
        "--git-dir",
        origin,
        "push",
        "-q",
        path_text(path),
        "refs/heads/*:refs/heads/*",
    ];
    git(pushed, None);
}

fn holds_the_tracker(path: &Path) -> bool {
    let dir = path_text(path);
    let shown = git(
        ["--git-dir", dir, "for-each-ref", "refs/beads/journal"],
        None,
    );
    !shown.is_empty()
}

#[test]
fn a_tracked_origin_publishes_the_tracker_where_a_move_left_it_behind() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    json(
        &a,
        &["init", "--tracked", "--prefix", "ex", "--remote", "origin"],
    );
    let id = tracked_file(&a)["workspace"].clone();
    json(&a, &["create", "before the move"]);
    commit_tracked_file(&a, "tracker");
    let moved = sandbox.root().join("moved.git");
    branches_only(&sandbox, &moved);
    assert!(
        !holds_the_tracker(&moved),
        "the copy took the tracker's ref"
    );
    set_origin(&a, &moved);
    json(&a, &["sync"]);
    assert!(
        holds_the_tracker(&moved),
        "the tracker was not published at the new URL"
    );
    assert_eq!(tracked_file(&a)["workspace"], id);
    let b = Machine::new(&sandbox, "b");
    set_origin(&b, &moved);
    json(&b, &["sync"]);
    assert_eq!(titles(&b), ["before the move"]);
}

#[test]
fn bead_remote_names_a_remote_of_the_checkout() {
    let sandbox = crate::sandbox();
    let mut a = Machine::new(&sandbox, "a");
    let mirror = sandbox.root().join("mirror.git");
    git(
        ["init", "-q", "--bare", "-b", "main", path_text(&mirror)],
        None,
    );
    a.git(&["remote", "add", "mirror", path_text(&mirror)]);
    a.extra.insert("BEAD_REMOTE".into(), "mirror".into());
    json(&a, &["init", "--prefix", "ex"]);
    json(&a, &["create", "through the mirror"]);
    let synced = json(&a, &["sync"]);
    let resolved = mirror.canonicalize().expect("the mirror");
    assert_eq!(synced["remote"].as_str(), Some(path_text(&resolved)));
    assert!(
        holds_the_tracker(&mirror),
        "the tracker is not on the named remote"
    );
    assert!(
        !holds_the_tracker(sandbox.origin()),
        "the tracker went to origin"
    );
}

#[test]
fn init_tracked_rewrites_a_remote_stored_as_a_url_to_origin() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let other = sandbox.root().join("other.git");
    git(
        ["init", "-q", "--bare", "-b", "main", path_text(&other)],
        None,
    );
    let url = path_text(&other);
    json(
        &a,
        &["init", "--tracked", "--prefix", "ex", "--remote", url],
    );
    assert_eq!(tracked_file(&a)["remote"].as_str(), Some(url));
    let id = tracked_file(&a)["workspace"].clone();
    json(&a, &["init", "--tracked", "--remote", "origin"]);
    assert_eq!(tracked_file(&a)["remote"].as_str(), Some("origin"));
    assert_eq!(tracked_file(&a)["workspace"], id);
}

#[test]
fn a_tracked_origin_resolves_to_where_git_pushes() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let pushed = sandbox.bare("push.git");
    let push_url = ["remote", "set-url", "--push", "origin", path_text(&pushed)];
    git(push_url, Some(a.checkout()));
    let init = [
        "init",
        "--tracked",
        "--prefix",
        "ex",
        "--remote",
        path_text(&pushed),
    ];
    json(&a, &init);
    assert_eq!(tracked_file(&a)["remote"].as_str(), Some("origin"));
    json(&a, &["create", "coordinated"]);
    let synced = json(&a, &["sync"]);
    let resolved = pushed.canonicalize().expect("the push remote");
    assert_eq!(synced["remote"].as_str(), Some(path_text(&resolved)));
    assert_eq!(
        refs(sandbox.origin()),
        "",
        "bead published to origin's fetch URL"
    );
}

#[test]
fn init_joining_keeps_a_named_remote_as_it_was_chosen() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    json(
        &a,
        &["init", "--tracked", "--prefix", "ex", "--remote", "origin"],
    );
    assert_eq!(tracked_file(&a)["remote"].as_str(), Some("origin"));
    commit_tracked_file(&a, "tracker");
    let key = json(&a, &["create", "shared"])["id"]
        .as_str()
        .expect("an id")
        .to_owned();
    let b = Machine::new(&sandbox, "b");
    let joined = json(&b, &["init", "--remote", "origin"]);
    assert_eq!(joined["joined"], Json::Bool(true), "{joined:?}");
    let synced = b.run(["sync", "--json"]);
    assert_eq!(synced.returncode(), 0, "{}", synced.stderr);
    let claimed = b.run(["claim", &key, "--json"]);
    assert_eq!(claimed.returncode(), 0, "{}", claimed.stderr);
    let stored = crate::commands::fixtures::metas(&b);
    assert_eq!(stored.len(), 1, "{stored:?}");
    let meta =
        parse_json(&std::fs::read_to_string(&stored[0]).expect("a meta.json")).expect("JSON");
    assert_eq!(meta.get("remote"), None, "{meta:?}");
}

#[test]
fn a_tracked_remote_saved_as_git_rewrote_it_is_still_the_same_remote() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let tracker = sandbox.bare("tracker.git");
    let rewrite = format!("url.{}/.insteadOf", path_text(sandbox.root()));
    add_rewritten_tracker(&a, &rewrite);
    let store = remember_tracker(&a, &tracker);
    let synced = a.run(["sync", "--json"]);
    assert_eq!(synced.returncode(), 0, "{}", synced.stderr);
    let elsewhere = sandbox.bare("elsewhere.git");
    let push_url = [
        "remote",
        "set-url",
        "--push",
        "tracker",
        path_text(&elsewhere),
    ];
    a.git(&push_url);
    save_remote(&store, path_text(&tracker));
    assert_eq!(code(&a.run(["sync", "--json"])), "CONFIG");
}

#[test]
fn a_checkout_whose_name_ends_in_a_space_reaches_its_remote() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let spaced = sandbox.clone("spaced ", None);
    let init = a
        .cmd(["init", "--prefix", "ex", "--json"])
        .cwd(&spaced)
        .run();
    assert_eq!(init.returncode(), 0, "{}", init.stderr);
    let synced = a.cmd(["sync", "--json"]).cwd(&spaced).run();
    assert_eq!(synced.returncode(), 0, "{}", synced.stderr);
    assert_ne!(refs(sandbox.origin()), "", "nothing reached the remote");
}

#[test]
fn a_remote_url_that_names_another_remote_is_still_a_path() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let inside = a.checkout().join("origin");
    git(
        ["init", "-q", "--bare", "-b", "main", path_text(&inside)],
        None,
    );
    a.git(&["remote", "add", "tracker", "origin"]);
    let init = [
        "init",
        "--tracked",
        "--prefix",
        "ex",
        "--remote",
        "tracker",
        "--json",
    ];
    let run = a.run(init);
    assert_eq!(run.returncode(), 0, "{}", run.stderr);
    assert_ne!(
        refs(&inside),
        "",
        "nothing reached the path the remote names"
    );
    assert_eq!(
        refs(sandbox.origin()),
        "",
        "bead went to the remote origin instead"
    );
}

#[test]
fn a_typed_relative_path_is_read_from_where_it_was_typed() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    json(&a, &["init", "--prefix", "ex"]);
    let beside = sandbox.bare("tracker.git");
    let below = subdirectory(&a);
    let sync = ["sync", "--remote", "../tracker.git", "--json"];
    let synced = a.cmd(sync).cwd(&below).run();
    assert_ne!(synced.returncode(), 0, "{}", synced.stdout);
    assert_eq!(
        refs(&beside),
        "",
        "bead reached the path from the top of the checkout"
    );
}

#[test]
fn a_remote_name_an_older_bead_saved_is_that_remote() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let tracker = sandbox.bare("tracker.git");
    a.git(&["remote", "add", "tracker", path_text(&tracker)]);
    let store = offline_store(&a);
    save_remote(&store, "tracker");
    let synced = a.run(["sync", "--json"]);
    assert_eq!(synced.returncode(), 0, "{}", synced.stderr);
    assert_ne!(
        refs(&tracker),
        "",
        "the saved name was not taken for its remote"
    );
}

#[test]
fn a_tracked_remote_pushed_to_otherwise_is_a_change() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let tracker = sandbox.bare("tracker.git");
    let own = format!("file://{}", path_text(&tracker));
    a.git(&["remote", "add", "tracker", path_text(&tracker)]);
    a.git(&["remote", "set-url", "--push", "tracker", &own]);
    json(&a, &INIT_TRACKER);
    let mut config = tracked_file(&a);
    if let Json::Object(fields) = &mut config {
        fields.insert("remote".into(), Json::Str(own));
    }
    let body = write(&config, Format::INDENTED).expect("JSON text");
    std::fs::write(a.checkout().join(".beadroll.json"), body).expect("the tracked file");
    assert_eq!(code(&a.run(["sync", "--json"])), "CONFIG");
}

#[test]
fn init_given_a_remotes_name_that_is_also_origins_path_reaches_the_remote() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let inside = a.checkout().join("tracker");
    git(
        ["init", "-q", "--bare", "-b", "main", path_text(&inside)],
        None,
    );
    set_origin(&a, &inside);
    let named = sandbox.bare("named.git");
    a.git(&["remote", "add", "tracker", path_text(&named)]);
    json(&a, &["init", "--prefix", "ex", "--remote", "tracker"]);
    assert_ne!(refs(&named), "", "nothing reached the remote named");
    assert_eq!(refs(&inside), "", "init took the name for origin's path");
}

#[test]
fn a_url_that_names_another_remote_stays_a_url() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    json(&a, &["init", "--prefix", "ex"]);
    let (first, second) = (sandbox.bare("A.git"), sandbox.bare("B.git"));
    alias_both_ways(&a, &first, &second);
    let synced = a.run(["sync", "--remote", "tracker", "--json"]);
    assert_eq!(synced.returncode(), 0, "{}", synced.stderr);
    json(&a, &["create", "after"]);
    assert_ne!(
        refs(&first),
        "",
        "nothing reached the URL the alias is rewritten to"
    );
    assert_eq!(
        refs(&second),
        "",
        "a later command took the remote's URL for a remote's name"
    );
}

#[test]
fn a_tracked_name_spelled_like_the_saved_alias_is_a_change() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let (first, second) = (sandbox.bare("A.git"), sandbox.bare("B.git"));
    alias_both_ways(&a, &first, &second);
    json(&a, &INIT_TRACKER);
    let mut config = tracked_file(&a);
    if let Json::Object(fields) = &mut config {
        fields.insert("remote".into(), Json::Str("alias".into()));
    }
    let body = beadroll_core::json::write(&config, beadroll_core::json::Format::INDENTED);
    std::fs::write(
        a.checkout().join(".beadroll.json"),
        body.expect("JSON text"),
    )
    .unwrap();
    assert_eq!(code(&a.run(["sync", "--json"])), "CONFIG");
    assert_eq!(
        refs(&second),
        "",
        "the store moved to the remote of the alias's name"
    );
}

#[test]
fn a_tracked_name_that_pushes_elsewhere_is_a_change() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    json(&a, &["init", "--prefix", "ex"]);
    let (first, second) = (sandbox.bare("A.git"), sandbox.bare("B.git"));
    json(&a, &["sync", "--remote", path_text(&first)]);
    let fetched = format!("url.{}.insteadOf", path_text(&first));
    let pushed = format!("url.{}.pushInsteadOf", path_text(&second));
    a.git(&["config", &fetched, "alias"]);
    a.git(&["config", &pushed, "alias"]);
    a.git(&["remote", "add", "tracker", "alias"]);
    track_by_name(&a);
    assert_eq!(code(&a.run(["sync", "--json"])), "CONFIG");
    assert_eq!(refs(&second), "", "a write went where the name pushes");
}

#[test]
fn init_publishes_only_where_it_chose_to() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let (own, pushed) = origin_with_push_rewrite(&sandbox, &a);
    let hook = sandbox.origin().join("hooks").join("pre-receive");
    executable(&hook, "#!/bin/sh\necho refused >&2\nexit 1\n");
    let run = a.run(["init", "--prefix", "ex", "--remote", &own, "--json"]);
    assert_eq!(run.returncode(), 0, "{}", run.stderr);
    let result = parse_json(&run.stdout).expect("a result");
    let behind = result["unpublished"].as_i64();
    assert!(behind.is_some_and(|n| n > 0), "{result:?}");
    assert_eq!(
        refs(&pushed),
        "",
        "a publish after init's went where the rule sends the URL"
    );
}

#[test]
fn a_tracked_name_reaching_another_place_than_the_saved_url_is_a_change() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let store = offline_store(&a);
    let (named, saved) = (sandbox.bare("B.git"), sandbox.bare("C.git"));
    let to_named = format!("url.{}.insteadOf", path_text(&named));
    let to_saved = format!("url.{}.insteadOf", path_text(&saved));
    a.git(&["config", &to_named, "alias:repo"]);
    a.git(&["config", &to_saved, path_text(&named)]);
    a.git(&["remote", "add", "tracker", "alias:repo"]);
    save_remote(&store, path_text(&named));
    track_by_name(&a);
    assert_eq!(code(&a.run(["sync", "--json"])), "CONFIG");
}

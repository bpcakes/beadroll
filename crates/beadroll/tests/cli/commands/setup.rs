use std::path::{Path, PathBuf};

use beadroll_core::json::{Format, write};
use beadroll_test_support::{Json, Machine, Run, Sandbox, code, git, parse_json, path_text};

use super::fixtures::{clone_mirror, event_count, mirror, set_origin};
use crate::fixtures::{commit_tracked_file, coordination_refs as refs, read_json, titles};

mod adoption;
mod chosen;
mod prefixes;
mod publication;
mod remotes;
mod rewrites;
mod warnings;

fn json(machine: &Machine, args: &[&str]) -> Json {
    machine.bead(args).expect("bead printed a document")
}

fn workspace(machine: &Machine) -> String {
    let info = json(machine, &["info"]);
    info["workspace"].as_str().expect("a workspace").to_owned()
}

fn init_store(machine: &Machine, args: &[&str]) -> PathBuf {
    let init = json(machine, args);
    PathBuf::from(init["path"].as_str().expect("a store path"))
}

fn new_store(sandbox: &Sandbox) -> (Machine, PathBuf) {
    let a = Machine::new(sandbox, "a");
    let store = init_store(&a, &["init", "--prefix", "ex"]);
    (a, store)
}

fn tracked_file(machine: &Machine) -> Json {
    read_json(&machine.checkout().join(".beadroll.json"))
}

fn set_field(path: &Path, field: &str, value: Json) {
    let Json::Object(mut fields) = read_json(path) else {
        panic!("{} must hold a JSON object", path.display());
    };
    fields.insert(field.into(), value);
    let body = write(&Json::Object(fields), Format::INDENTED).expect("JSON text");
    std::fs::write(path, body).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
}

fn edit_tracked(machine: &Machine, field: &str, value: Json) {
    set_field(&machine.checkout().join(".beadroll.json"), field, value);
}

fn subdirectory(machine: &Machine) -> PathBuf {
    let path = machine.checkout().join("src");
    std::fs::create_dir(&path).expect("a subdirectory");
    path
}

fn untracked_pair(sandbox: &Sandbox) -> (Machine, Machine) {
    let (a, b) = (Machine::new(sandbox, "a"), Machine::new(sandbox, "b"));
    json(&a, &["init", "--prefix", "ex"]);
    json(&a, &["create", "shared"]);
    (a, b)
}

fn tracked_writer(sandbox: &Sandbox, title: &str) -> (Machine, Json) {
    let a = Machine::new(sandbox, "a");
    json(&a, &["init", "--tracked", "--prefix", "ex"]);
    let id = tracked_file(&a)["workspace"].clone();
    json(&a, &["create", title]);
    (a, id)
}

fn before_move(sandbox: &Sandbox) -> Machine {
    let (a, _) = new_store(sandbox);
    json(&a, &["create", "before the move"]);
    a
}

fn mirrored_tracker(sandbox: &Sandbox) -> (Machine, PathBuf) {
    let a = before_move(sandbox);
    let moved = clone_mirror(sandbox, "moved.git");
    (a, moved)
}

fn empty_origin(sandbox: &Sandbox) -> PathBuf {
    let elsewhere = sandbox.root().join("elsewhere");
    std::fs::create_dir(&elsewhere).expect("a directory");
    sandbox.bare("elsewhere/origin.git")
}

fn copy_branches(sandbox: &Sandbox, path: &Path) {
    git(
        [
            "--git-dir",
            path_text(sandbox.origin()),
            "push",
            "-q",
            path_text(path),
            "refs/heads/*:refs/heads/*",
        ],
        None,
    );
}

#[track_caller]
fn assert_move_advice(synced: &Run, old: &str, remote: &str) {
    assert_eq!(code(synced), "NOT_INITIALIZED", "{}", synced.stderr);
    let command = format!("BEAD_WORKSPACE={old} bead sync --remote {remote}");
    assert!(synced.stderr.contains(&command), "{}", synced.stderr);
}

fn sync_as_advised(machine: &Machine, old: &str, remote: &str) {
    let advised = ["sync", "--remote", remote, "--json"];
    let published = machine.cmd(advised).env("BEAD_WORKSPACE", old).run();
    assert_eq!(published.returncode(), 0, "{}", published.stderr);
}

fn two_remotes(sandbox: &Sandbox) -> (PathBuf, PathBuf) {
    (sandbox.bare("A.git"), sandbox.bare("B.git"))
}

fn origin_with_push_rewrite(sandbox: &Sandbox, a: &Machine) -> (String, PathBuf) {
    let own = format!("file://{}", path_text(sandbox.origin()));
    a.git(&["remote", "set-url", "--push", "origin", &own]);
    let pushed = sandbox.bare("push.git");
    let rewrite = format!("url.{}.pushInsteadOf", path_text(&pushed));
    a.git(&["config", &rewrite, &own]);
    (own, pushed)
}

fn sync_rewritten_link(sandbox: &Sandbox, machine: &Machine, local: &Path, target: &Path) {
    let link = sandbox.root().join("link.git");
    std::os::unix::fs::symlink(local, &link).expect("a link");
    let rule = format!("url.{}.insteadOf", path_text(target));
    machine.git(&["config", &rule, path_text(&link)]);
    machine.git(&["remote", "add", "tracker", path_text(&link)]);
    json(machine, &["sync", "--remote", "tracker"]);
}

fn alias_both_ways(machine: &Machine, first: &Path, second: &Path) {
    let rewrite = format!("url.{}.insteadOf", path_text(first));
    machine.git(&["config", &rewrite, "alias"]);
    machine.git(&["remote", "add", "alias", path_text(second)]);
    machine.git(&["remote", "add", "tracker", "alias"]);
}

#[test]
fn init_on_another_machine_joins_the_published_tracker() {
    let sandbox = crate::sandbox();
    let (a, b) = untracked_pair(&sandbox);
    let before = event_count(&a);
    let joined = json(&b, &["init", "--prefix", "other"]);
    assert_eq!(joined["joined"], Json::Bool(true), "{joined:?}");
    assert_eq!(joined["prefix"].as_str(), Some("ex"));
    assert_eq!(titles(&b), ["shared"]);
    json(&a, &["sync"]);
    assert_eq!(event_count(&a), before, "a second init event was written");
    assert_eq!(workspace(&b), workspace(&a));
}

#[test]
fn init_on_a_clone_without_the_tracked_file_adopts_the_published_tracker() {
    let sandbox = crate::sandbox();
    let (a, id) = tracked_writer(&sandbox, "from a");
    let b = Machine::new(&sandbox, "b");
    assert!(!b.checkout().join(".beadroll.json").exists());
    let joined = json(&b, &["init"]);
    assert_eq!(joined["joined"], Json::Bool(true), "{joined:?}");
    assert_eq!(joined["workspace"], id);
    json(&b, &["create", "from b"]);
    json(&a, &["sync"]);
    assert_eq!(titles(&a), ["from a", "from b"]);
}

#[test]
fn init_after_a_move_adopts_the_tracker_published_under_the_old_id() {
    let sandbox = crate::sandbox();
    let (a, moved) = mirrored_tracker(&sandbox);
    let b = Machine::new(&sandbox, "b");
    set_origin(&b, &moved);
    let joined = json(&b, &["init"]);
    assert_eq!(joined["joined"], Json::Bool(true), "{joined:?}");
    assert_eq!(joined["workspace"].as_str(), Some(workspace(&a).as_str()));
    assert_eq!(titles(&b), ["before the move"]);
    assert!(b.home().join("moved.json").exists());
}

#[test]
fn init_tracked_never_pins_a_url_derived_tracker() {
    let sandbox = crate::sandbox();
    let (a, b) = untracked_pair(&sandbox);
    for machine in [&b, &b, &a] {
        let refused = machine.run(["init", "--tracked", "--json"]);
        assert_eq!(code(&refused), "CONFIG", "{}", refused.stderr);
        assert!(refused.stderr.contains("URL-derived"), "{}", refused.stderr);
        assert!(!machine.checkout().join(".beadroll.json").exists());
    }
    assert_eq!(titles(&b), ["shared"]);
    assert_eq!(workspace(&b), workspace(&a));
    assert_eq!(event_count(&b), event_count(&a));
}

#[test]
fn init_tracked_keeps_the_tracked_id_the_remote_publishes() {
    let sandbox = crate::sandbox();
    let (_a, id) = tracked_writer(&sandbox, "shared");
    let b = Machine::new(&sandbox, "b");
    let joined = json(&b, &["init", "--tracked"]);
    assert_eq!(joined["joined"], Json::Bool(true), "{joined:?}");
    assert_eq!(tracked_file(&b)["workspace"], id);
    assert_eq!(titles(&b), ["shared"]);
}

#[test]
fn init_refuses_a_published_tracker_it_cannot_adopt() {
    let sandbox = crate::sandbox();
    let (a, b) = (Machine::new(&sandbox, "a"), Machine::new(&sandbox, "b"));
    json(&a, &["init", "--prefix", "ex"]);
    let other = "{\"workspace\": \"01a12a00-0000-7000-8000-000000000000\"}\n";
    std::fs::write(b.checkout().join(".beadroll.json"), other).expect("a tracked file");
    let refused = b.run(["init", "--json"]);
    assert_eq!(code(&refused), "WORKSPACE_MISMATCH", "{}", refused.stderr);
    assert!(
        refused.stderr.contains("BEAD_WORKSPACE="),
        "{}",
        refused.stderr
    );
    assert_eq!(code(&b.run(["list", "--json"])), "NOT_INITIALIZED");
}

#[test]
fn a_move_without_the_tracker_says_how_to_bring_it_along() {
    let sandbox = crate::sandbox();
    let a = before_move(&sandbox);
    let old = workspace(&a);
    let moved = empty_origin(&sandbox);
    copy_branches(&sandbox, &moved);
    set_origin(&a, &moved);
    let synced = a.run(["sync", "--json"]);
    assert_move_advice(&synced, &old, "origin");
    sync_as_advised(&a, &old, "origin");
    json(&a, &["sync"]);
    assert_eq!(titles(&a), ["before the move"]);
    assert_eq!(workspace(&a), old);
}

#[test]
fn not_initialized_points_to_sync_first() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let listed = a.run(["list", "--json"]);
    assert_eq!(code(&listed), "NOT_INITIALIZED");
    let error = parse_json(&listed.stderr).expect("a JSON error");
    let message = error["error"]["message"].as_str().expect("a message");
    let expected = "no tracker for this repository here yet: run `bead sync` to fetch it";
    assert!(message.starts_with(expected), "{message}");
    let primed = a.run(["prime"]);
    let said = "No tracker here yet (NOT_INITIALIZED): run `bead sync` to fetch";
    assert!(primed.stdout.contains(said), "{}", primed.stdout);
}

#[test]
fn init_tracked_in_a_subdirectory_joins_the_tracker_its_path_leads_to() {
    let sandbox = crate::sandbox();
    let (a, _) = tracked_writer(&sandbox, "shared");
    commit_tracked_file(&a, "tracker");
    let b = Machine::new(&sandbox, "b");
    let below = subdirectory(&b);
    let init = [
        "init",
        "--tracked",
        "--remote",
        "../../origin.git",
        "--json",
    ];
    let run = b.cmd(init).cwd(&below).run();
    assert_eq!(run.returncode(), 0, "{}", run.stderr);
    let result = parse_json(&run.stdout).expect("a result");
    assert_eq!(result["joined"], Json::Bool(true), "{result:?}");
    assert_eq!(titles(&b), ["shared"]);
    assert_eq!(event_count(&b), event_count(&a));
}

#[test]
fn the_advice_to_bring_a_tracker_along_names_the_remote_asked() {
    let sandbox = crate::sandbox();
    let a = before_move(&sandbox);
    let old = workspace(&a);
    let moved = empty_origin(&sandbox);
    set_origin(&a, &moved);
    let tracker = sandbox.bare("tracker.git");
    let synced = a.run(["sync", "--remote", path_text(&tracker), "--json"]);
    assert_move_advice(&synced, &old, path_text(&tracker));
    sync_as_advised(&a, &old, path_text(&tracker));
    assert_ne!(
        refs(&tracker),
        "",
        "the tracker did not reach the remote asked"
    );
}

#[test]
fn init_tracked_names_the_tracker_an_earlier_init_adopted() {
    let sandbox = crate::sandbox();
    let (a, _) = tracked_writer(&sandbox, "shared");
    let b = Machine::new(&sandbox, "b");
    let joined = json(&b, &["init"]);
    assert_eq!(joined["joined"], Json::Bool(true), "{joined:?}");
    json(&b, &["init", "--tracked"]);
    assert_eq!(tracked_file(&b)["workspace"], tracked_file(&a)["workspace"]);
    assert_eq!(workspace(&b), workspace(&a));
    assert_eq!(titles(&b), ["shared"]);
    assert_eq!(event_count(&b), event_count(&a));
}

#[test]
fn init_tracked_in_a_subdirectory_reads_a_missing_path_from_there() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let beside = sandbox.bare("tracker.git");
    let below = subdirectory(&a);
    let init = [
        "init",
        "--tracked",
        "--prefix",
        "ex",
        "--remote",
        "../tracker.git",
    ];
    let run = a.cmd(init.iter().chain(&["--json"])).cwd(&below).run();
    assert_eq!(run.returncode(), 0, "{}", run.stderr);
    assert_eq!(tracked_file(&a)["remote"].as_str(), Some("tracker.git"));
    assert_eq!(refs(&beside), "", "init published beside the checkout");
}

#[test]
fn an_adopted_tracker_does_not_remember_origin_by_its_push_url() {
    let sandbox = crate::sandbox();
    let (a, moved) = mirrored_tracker(&sandbox);
    let b = Machine::new(&sandbox, "b");
    set_origin(&b, &moved);
    let own = format!("file://{}", path_text(&moved));
    b.git(&["remote", "set-url", "--push", "origin", &own]);
    json(&b, &["sync"]);
    assert_eq!(workspace(&b), workspace(&a));
    let meta = b.home().join(workspace(&b)).join("meta.json");
    let meta = read_json(&meta);
    assert_eq!(meta.get("remote"), None, "{meta:?}");
}

#[test]
fn init_tracked_writes_the_workspace_bead_workspace_named() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let started = a
        .cmd(["init", "--tracked", "--prefix", "ex", "--json"])
        .env("BEAD_WORKSPACE", "chosen-ws")
        .run();
    assert_eq!(started.returncode(), 0, "{}", started.stderr);
    assert_eq!(tracked_file(&a)["workspace"].as_str(), Some("chosen-ws"));
    let made = a.run(["create", "found again", "--json"]);
    assert_eq!(made.returncode(), 0, "{}", made.stderr);
    assert_eq!(workspace(&a), "chosen-ws");
}

#[test]
fn a_local_origin_moved_away_keeps_its_tracker() {
    for relative in [true, false] {
        let sandbox = crate::sandbox();
        let a = Machine::new(&sandbox, "a");
        let there = sandbox.root().join("local.git");
        mirror(&sandbox, &there);
        if relative {
            let depth = a
                .checkout()
                .strip_prefix(sandbox.root())
                .unwrap()
                .components()
                .count();
            let from_top = format!("{}local.git", "../".repeat(depth));
            git(
                ["remote", "set-url", "origin", &from_top],
                Some(a.checkout()),
            );
        } else {
            set_origin(&a, &there);
        }
        a.bead(["init", "--prefix", "ex"]);
        a.bead(["create", "before"]);
        let id = workspace(&a);
        let away = sandbox.root().join("away.git");
        std::fs::rename(&there, &away).unwrap();
        assert_eq!(workspace(&a), id, "relative: {relative}");
        let made = a.run(["create", "while away", "--json"]);
        assert_eq!(
            made.returncode(),
            0,
            "relative: {relative}: {}",
            made.stderr
        );
        assert_eq!(titles(&a), ["before", "while away"]);
        std::fs::rename(&away, &there).unwrap();
        let synced = json(&a, &["sync"]);
        assert_eq!(
            synced["pushed"].as_i64(),
            Some(1),
            "relative: {relative}: {synced:?}"
        );
    }
}

#[test]
fn info_and_recap_name_a_moved_tracker_alike() {
    let sandbox = crate::sandbox();
    let (a, _) = new_store(&sandbox);
    let before = json(&a, &["info"])["name"].clone();
    let moved = clone_mirror(&sandbox, "renamed.git");
    set_origin(&a, &moved);
    json(&a, &["sync"]);
    let info = json(&a, &["info"]);
    let recap = json(&a, &["recap"]);
    let recapped = (recap["workspaces"].as_array().unwrap().iter())
        .find(|tracker| tracker["workspace"] == info["workspace"])
        .unwrap_or_else(|| panic!("no tracker {:?} in {recap:?}", info["workspace"]));
    assert_eq!(
        info["name"].as_str(),
        Some("renamed"),
        "was {before:?}: {info:?}"
    );
    assert_eq!(recapped["name"], info["name"], "{recap:?}");
}

#[test]
fn a_file_url_clone_finds_the_tracker_its_path_has() {
    let sandbox = crate::sandbox();
    let (a, _) = new_store(&sandbox);
    json(&a, &["create", "made from the path's clone"]);
    let link = sandbox.root().join("linked");
    std::os::unix::fs::symlink(sandbox.origin().parent().unwrap(), &link).unwrap();
    let named = link.join(sandbox.origin().file_name().unwrap());
    let clone = sandbox.root().join("by-url");
    let url = format!("file://{}", path_text(&named));
    git(["clone", "-q", &url, path_text(&clone)], None);
    let info = a.cmd(["info", "--json"]).cwd(&clone).run();
    assert_eq!(info.returncode(), 0, "{}", info.stderr);
    assert_eq!(
        parse_json(&info.stdout).unwrap()["workspace"].as_str(),
        Some(workspace(&a).as_str())
    );
    let listed = a.cmd(["list", "--json"]).cwd(&clone).run();
    assert_eq!(listed.returncode(), 0, "{}", listed.stderr);
    assert!(
        listed.stdout.contains("made from the path's clone"),
        "{}",
        listed.stdout
    );
}

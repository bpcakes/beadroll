use std::path::Path;

use beadroll_test_support::{
    Gate, Json, Machine, Sandbox, beside, code, executable, git, parse_json, path_text,
};

mod chosen;
mod prefixes;
mod publication;
mod remotes;
mod rewrites;
mod warnings;

fn json(machine: &Machine, args: &[&str]) -> Json {
    machine.bead(args).expect("bead printed a document")
}

fn titles(machine: &Machine) -> Vec<String> {
    let listed = json(machine, &["list", "--all", "--limit", "0"]);
    let issues = listed["issues"].as_array().expect("a list of issues");
    let mut titles: Vec<String> = issues
        .iter()
        .map(|issue| issue["title"].as_str().expect("a title").to_owned())
        .collect();
    titles.sort();
    titles
}

fn workspace(machine: &Machine) -> String {
    let info = json(machine, &["info"]);
    info["workspace"].as_str().expect("a workspace").to_owned()
}

fn events(machine: &Machine) -> i64 {
    json(machine, &["info"])["events"]
        .as_i64()
        .expect("a count")
}

fn tracked_file(machine: &Machine) -> Json {
    let path = machine.checkout().join(".beadroll.json");
    let body = std::fs::read_to_string(path).expect("a .beadroll.json");
    parse_json(&body).expect("valid JSON")
}

fn mirror(sandbox: &Sandbox, path: &Path) {
    let from = path_text(sandbox.origin());
    git(["clone", "-q", "--mirror", from, path_text(path)], None);
}

fn set_origin(machine: &Machine, url: &Path) {
    git(
        ["remote", "set-url", "origin", path_text(url)],
        Some(machine.checkout()),
    );
}

fn commit(machine: &Machine, args: &[&str]) {
    let identity = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
    git(identity.iter().chain(args), Some(machine.checkout()));
}

fn commit_tracked_file(a: &Machine) {
    commit(a, &["add", ".beadroll.json"]);
    commit(a, &["commit", "-q", "-m", "tracker"]);
    commit(a, &["push", "-q", "origin", "HEAD:main"]);
}

fn alias_both_ways(machine: &Machine, first: &Path, second: &Path) {
    let rewrite = format!("url.{}.insteadOf", path_text(first));
    commit(machine, &["config", &rewrite, "alias"]);
    commit(machine, &["remote", "add", "alias", path_text(second)]);
    commit(machine, &["remote", "add", "tracker", "alias"]);
}

#[test]
fn init_on_another_machine_joins_the_published_tracker() {
    let sandbox = crate::sandbox();
    let (a, b) = (Machine::new(&sandbox, "a"), Machine::new(&sandbox, "b"));
    json(&a, &["init", "--prefix", "ex"]);
    json(&a, &["create", "shared"]);
    let before = events(&a);
    let joined = json(&b, &["init", "--prefix", "other"]);
    assert_eq!(joined["joined"], Json::Bool(true), "{joined:?}");
    assert_eq!(joined["prefix"].as_str(), Some("ex"));
    assert_eq!(titles(&b), ["shared"]);
    json(&a, &["sync"]);
    assert_eq!(events(&a), before, "a second init event was written");
    assert_eq!(workspace(&b), workspace(&a));
}

#[test]
fn init_on_a_clone_without_the_tracked_file_adopts_the_published_tracker() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    json(&a, &["init", "--tracked", "--prefix", "ex"]);
    let id = tracked_file(&a)["workspace"].clone();
    json(&a, &["create", "from a"]);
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
    let a = Machine::new(&sandbox, "a");
    json(&a, &["init", "--prefix", "ex"]);
    json(&a, &["create", "before the move"]);
    let moved = sandbox.root().join("moved.git");
    mirror(&sandbox, &moved);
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
    let (a, b) = (Machine::new(&sandbox, "a"), Machine::new(&sandbox, "b"));
    json(&a, &["init", "--prefix", "ex"]);
    json(&a, &["create", "shared"]);
    for machine in [&b, &b, &a] {
        let refused = machine.run(["init", "--tracked", "--json"]);
        assert_eq!(code(&refused), "CONFIG", "{}", refused.stderr);
        assert!(refused.stderr.contains("URL-derived"), "{}", refused.stderr);
        assert!(!machine.checkout().join(".beadroll.json").exists());
    }
    assert_eq!(titles(&b), ["shared"]);
    assert_eq!(workspace(&b), workspace(&a));
    assert_eq!(events(&b), events(&a));
}

#[test]
fn init_tracked_keeps_the_tracked_id_the_remote_publishes() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    json(&a, &["init", "--tracked", "--prefix", "ex"]);
    let id = tracked_file(&a)["workspace"].clone();
    json(&a, &["create", "shared"]);
    let b = Machine::new(&sandbox, "b");
    let joined = json(&b, &["init", "--tracked"]);
    assert_eq!(joined["joined"], Json::Bool(true), "{joined:?}");
    assert_eq!(tracked_file(&b)["workspace"], id);
    assert_eq!(titles(&b), ["shared"]);
}

#[test]
fn init_starts_nothing_when_joining_the_published_tracker_fails() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    json(&a, &["init", "--prefix", "ex"]);
    json(&a, &["create", "before the move"]);
    let moved = sandbox.root().join("moved.git");
    mirror(&sandbox, &moved);
    let b = crate::rust_only(&sandbox, "b");
    set_origin(&b, &moved);
    let records = sandbox.root().join("import.jsonl");
    let record = concat!(
        r#"{"id":"ex-imp","title":"imported","status":"open","priority":2,"issue_type":"task","#,
        r#""created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}"#,
    );
    std::fs::write(&records, format!("{record}\n")).expect("an export");
    let failed = b
        .cmd(["init", "--import", path_text(&records), "--json"])
        .env(
            "BEAD_FAILPOINTS",
            "fetch.result@nth(2)=error(REMOTE_UNREACHABLE)",
        )
        .run();
    assert_eq!(code(&failed), "REMOTE_UNREACHABLE", "{}", failed.stderr);
    json(&b, &["sync"]);
    assert_eq!(titles(&b), ["before the move"]);
    assert_eq!(workspace(&b), workspace(&a));
    assert_eq!(
        super::fixtures::metas(&b).len(),
        1,
        "{:?}",
        super::fixtures::metas(&b)
    );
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
    let a = Machine::new(&sandbox, "a");
    json(&a, &["init", "--prefix", "ex"]);
    json(&a, &["create", "before the move"]);
    let old = workspace(&a);
    let elsewhere = sandbox.root().join("elsewhere");
    std::fs::create_dir(&elsewhere).expect("a directory");
    let moved = elsewhere.join("origin.git");
    git(
        ["init", "-q", "--bare", "-b", "main", path_text(&moved)],
        None,
    );
    let origin = path_text(sandbox.origin());
    git(
        [
            "--git-dir",
            origin,
            "push",
            "-q",
            path_text(&moved),
            "refs/heads/*:refs/heads/*",
        ],
        None,
    );
    set_origin(&a, &moved);
    let synced = a.run(["sync", "--json"]);
    assert_eq!(code(&synced), "NOT_INITIALIZED", "{}", synced.stderr);
    let command = format!("BEAD_WORKSPACE={old} bead sync --remote origin");
    assert!(synced.stderr.contains(&command), "{}", synced.stderr);
    let advised = ["sync", "--remote", "origin", "--json"];
    let published = a.cmd(advised).env("BEAD_WORKSPACE", &old).run();
    assert_eq!(published.returncode(), 0, "{}", published.stderr);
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
fn init_starts_nothing_when_the_adopted_tracker_vanishes() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    json(&a, &["init", "--prefix", "ex"]);
    json(&a, &["create", "before the move"]);
    let moved = sandbox.root().join("moved.git");
    mirror(&sandbox, &moved);
    let b = crate::rust_only(&sandbox, "b");
    set_origin(&b, &moved);
    let gate = Gate::new(&sandbox, "adopted-fetch");
    let failpoints = format!("fetch.result@nth(2)={}", gate.action());
    let gone = [
        "--git-dir",
        path_text(&moved),
        "update-ref",
        "-d",
        "refs/beads/journal",
    ];
    let (run, met) = beside(
        || {
            let init = b.cmd(["init", "--json"]);
            init.env("BEAD_FAILPOINTS", &failpoints).run()
        },
        |finished| gate.meet(finished, || git(gone, None)),
    );
    assert!(
        met.is_some(),
        "bead never reached the adopted tracker's fetch"
    );
    assert_eq!(code(&run), "NOT_INITIALIZED", "{}", run.stderr);
    assert_eq!(code(&b.run(["list", "--json"])), "NOT_INITIALIZED");
}

#[test]
fn init_reports_what_it_left_unpublished_in_the_adopted_tracker() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    json(&a, &["init", "--prefix", "ex"]);
    json(&a, &["create", "before the move"]);
    let moved = sandbox.root().join("moved.git");
    mirror(&sandbox, &moved);
    let hook = moved.join("hooks").join("pre-receive");
    executable(&hook, "#!/bin/sh\necho refused >&2\nexit 1\n");
    let b = Machine::new(&sandbox, "b");
    set_origin(&b, &moved);
    let records = sandbox.root().join("import.jsonl");
    let record = concat!(
        r#"{"id":"ex-imp","title":"imported","status":"open","priority":2,"issue_type":"task","#,
        r#""created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}"#,
    );
    std::fs::write(&records, format!("{record}\n")).expect("an export");
    let run = b.run(["init", "--import", path_text(&records), "--json"]);
    assert_eq!(run.returncode(), 0, "{}", run.stderr);
    let result = parse_json(&run.stdout).expect("a result");
    assert_eq!(result["joined"], Json::Bool(true), "{result:?}");
    let behind = result["unpublished"].as_i64();
    assert!(behind.is_some_and(|n| n > 0), "{result:?}");
}

#[test]
fn init_tracked_in_a_subdirectory_joins_the_tracker_its_path_leads_to() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    json(&a, &["init", "--tracked", "--prefix", "ex"]);
    json(&a, &["create", "shared"]);
    commit_tracked_file(&a);
    let b = Machine::new(&sandbox, "b");
    let below = b.checkout().join("src");
    std::fs::create_dir(&below).expect("a subdirectory");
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
    assert_eq!(events(&b), events(&a));
}

#[test]
fn the_advice_to_bring_a_tracker_along_names_the_remote_asked() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    json(&a, &["init", "--prefix", "ex"]);
    json(&a, &["create", "before the move"]);
    let old = workspace(&a);
    let elsewhere = sandbox.root().join("elsewhere");
    std::fs::create_dir(&elsewhere).expect("a directory");
    let moved = elsewhere.join("origin.git");
    git(
        ["init", "-q", "--bare", "-b", "main", path_text(&moved)],
        None,
    );
    set_origin(&a, &moved);
    let tracker = sandbox.bare("tracker.git");
    let synced = a.run(["sync", "--remote", path_text(&tracker), "--json"]);
    assert_eq!(code(&synced), "NOT_INITIALIZED", "{}", synced.stderr);
    let command = format!(
        "BEAD_WORKSPACE={old} bead sync --remote {}",
        path_text(&tracker)
    );
    assert!(synced.stderr.contains(&command), "{}", synced.stderr);
    let advised = ["sync", "--remote", path_text(&tracker), "--json"];
    let published = a.cmd(advised).env("BEAD_WORKSPACE", &old).run();
    assert_eq!(published.returncode(), 0, "{}", published.stderr);
    let refs = [
        "--git-dir",
        path_text(&tracker),
        "for-each-ref",
        "refs/beads",
    ];
    assert_ne!(
        git(refs, None),
        "",
        "the tracker did not reach the remote asked"
    );
}

#[test]
fn init_tracked_names_the_tracker_an_earlier_init_adopted() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    json(&a, &["init", "--tracked", "--prefix", "ex"]);
    json(&a, &["create", "shared"]);
    let b = Machine::new(&sandbox, "b");
    let joined = json(&b, &["init"]);
    assert_eq!(joined["joined"], Json::Bool(true), "{joined:?}");
    json(&b, &["init", "--tracked"]);
    assert_eq!(tracked_file(&b)["workspace"], tracked_file(&a)["workspace"]);
    assert_eq!(workspace(&b), workspace(&a));
    assert_eq!(titles(&b), ["shared"]);
    assert_eq!(events(&b), events(&a));
}

#[test]
fn init_tracked_in_a_subdirectory_reads_a_missing_path_from_there() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let beside = sandbox.bare("tracker.git");
    let below = a.checkout().join("src");
    std::fs::create_dir(&below).expect("a subdirectory");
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
    let refs = [
        "--git-dir",
        path_text(&beside),
        "for-each-ref",
        "refs/beads",
    ];
    assert_eq!(git(refs, None), "", "init published beside the checkout");
}

#[test]
fn an_adopted_tracker_does_not_remember_origin_by_its_push_url() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    json(&a, &["init", "--prefix", "ex"]);
    json(&a, &["create", "before the move"]);
    let moved = sandbox.root().join("moved.git");
    mirror(&sandbox, &moved);
    let b = Machine::new(&sandbox, "b");
    set_origin(&b, &moved);
    let own = format!("file://{}", path_text(&moved));
    commit(&b, &["remote", "set-url", "--push", "origin", &own]);
    json(&b, &["sync"]);
    assert_eq!(workspace(&b), workspace(&a));
    let meta = b.home().join(workspace(&b)).join("meta.json");
    let meta = parse_json(&std::fs::read_to_string(meta).expect("a meta.json")).expect("JSON");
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
    let a = Machine::new(&sandbox, "a");
    json(&a, &["init", "--prefix", "ex"]);
    let before = json(&a, &["info"])["name"].clone();
    let moved = sandbox.root().join("renamed.git");
    mirror(&sandbox, &moved);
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
    let a = Machine::new(&sandbox, "a");
    json(&a, &["init", "--prefix", "ex"]);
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

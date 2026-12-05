use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt as _;

use beadroll_test_support::{Json, Machine, Sandbox, code, parse_json, segments, skipped_as_root};

use super::{create, each, events, recap};

fn beside(machine: &Machine, make: fn(&Sandbox, &str) -> Machine) -> (Sandbox, Machine) {
    let sandbox = crate::sandbox();
    let mut other = make(&sandbox, "b");
    let home = machine.home().as_os_str().to_owned();
    other.extra.insert("BEAD_HOME".into(), home);
    (sandbox, other)
}

#[test]
fn every_tracker_shows_from_anywhere_without_git_or_the_network() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    let (_other, b) = beside(&a, crate::rust_only);
    a.bead(["init", "--prefix", "one"]);
    b.bead(["init", "--prefix", "two"]);
    let one = create(&a, "First repository");
    let two = create(&b, "Second repository");
    let listed = std::fs::read_dir(a.home()).unwrap().count();
    let anywhere = || {
        a.cmd(["recap", "--advance"])
            .cwd(sandbox.root())
            .env("PATH", "")
            .env("BEAD_WORKSPACE", "ignored")
            .env(
                "BEAD_FAILPOINTS",
                "fetch.result=exit(91);publish.before=exit(92)",
            )
    };
    let answer = anywhere().json().unwrap();
    let ids: Vec<&str> = (answer["workspaces"].as_array().unwrap().iter())
        .map(|tracker| tracker["workspace"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 2);
    assert!(ids[0] < ids[1], "trackers in workspace-id order");
    let keys: BTreeSet<&str> = each(&answer, "issue").into_iter().collect();
    assert_eq!(keys, BTreeSet::from([one.as_str(), two.as_str()]));
    assert_eq!(std::fs::read_dir(a.home()).unwrap().count(), listed + 2);
    assert!(events(&anywhere().json().unwrap()).is_empty());
    assert!(events(&recap(&b)).is_empty());
    let told = a.run(["recap", "--all", "--color", "never"]);
    assert_eq!(told.returncode(), 0, "{}", told.stderr);
    let lines: Vec<&str> = told.stdout.lines().collect();
    let trackers = answer["workspaces"].as_array().unwrap();
    assert_eq!(lines.len(), 2 * trackers.len(), "{}", told.stdout);
    for (tracker, part) in trackers.iter().zip(lines.chunks(2)) {
        let name = tracker["name"].as_str().unwrap();
        let id = tracker["workspace"].as_str().unwrap();
        let heading = part[0].starts_with(name) && part[0].contains(id);
        assert!(heading, "{}", told.stdout);
        let key = tracker["events"][0]["issue"].as_str().unwrap();
        let event = part[1].starts_with("  ") && part[1].contains(key);
        assert!(event, "{}", told.stdout);
    }
}

#[test]
fn a_tracker_first_seen_after_a_recap_shows_what_came_since() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let (_other, b) = beside(&a, crate::rust_only);
    a.bead(["init", "--prefix", "one"]);
    create(&a, "Seen");
    recap(&a);
    let before = |args: &[&str]| {
        b.cmd(args)
            .env("BEAD_FAILPOINTS", "clock@always=offset(-2d)")
            .json()
    };
    before(&["init", "--prefix", "two"]);
    before(&["create", "Older than the last recap"]);
    create(&b, "Newer than the last recap");
    let shown = recap(&a);
    assert_eq!(each(&shown, "title"), ["Newer than the last recap"]);
    let trackers = shown["workspaces"].as_array().unwrap();
    let new = trackers.iter().find(|t| t["earlier"] == Json::from(1_i64));
    assert!(
        new.is_some_and(|t| t["since"].as_str().is_some()),
        "{shown:?}"
    );
    assert!(events(&recap(&a)).is_empty());
}

#[test]
fn a_recap_of_everything_marks_where_a_tracker_first_seen_after_it_starts() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    let (_other, b) = beside(&a, crate::rust_only);
    a.bead(["init", "--prefix", "one"]);
    create(&a, "Seen");
    recap(&a);
    let at = || {
        let text = std::fs::read_to_string(a.home().join(".recap.json")).unwrap();
        parse_json(&text).unwrap()["at"].as_i64().unwrap()
    };
    let marked = at();
    let all = a.cmd(["recap", "--all", "--advance"]).json().unwrap();
    assert_eq!(each(&all, "title"), ["Seen"]);
    let again = at();
    assert!(again > marked, "{marked} {again}");
    let before = |args: &[&str]| {
        let clock = format!("clock@always=at({})", (again - 1) * 1_000_000);
        b.cmd(args).env("BEAD_FAILPOINTS", clock).json()
    };
    before(&["init", "--prefix", "two"]);
    before(&["create", "Older than the recap of everything"]);
    create(&b, "Newer than it");
    let shown = recap(&a);
    assert_eq!(each(&shown, "title"), ["Newer than it"]);
    let trackers = shown["workspaces"].as_array().unwrap();
    assert!(
        trackers.iter().any(|t| t["earlier"] == Json::from(1_i64)),
        "{shown:?}"
    );
}

#[test]
fn a_home_without_trackers_says_so_and_succeeds() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let told = a.run(["recap"]);
    assert_eq!(told.returncode(), 0, "{}", told.stderr);
    assert!(told.stdout.contains("No local trackers"), "{}", told.stdout);
    let answer = a.bead(["recap"]).expect("bead recap prints a record");
    assert_eq!(answer["workspaces"], Json::Array(Vec::new()), "{answer:?}");
}

#[test]
fn a_tracker_that_cannot_be_read_is_reported_and_the_others_still_show() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    let (_other, b) = beside(&a, Machine::new);
    a.bead(["init", "--prefix", "one"]);
    b.bead(["init", "--prefix", "two"]);
    create(&a, "In the damaged store");
    create(&b, "In the healthy store");
    let healthy_id = b.bead(["info"]).unwrap()["workspace"].clone();
    let named = |answer: &Json| {
        let trackers = answer["workspaces"].as_array().unwrap();
        let tracker = trackers.iter().find(|t| t["workspace"] == healthy_id);
        tracker.expect("the healthy tracker")["name"].clone()
    };
    let name = named(&recap(&a));
    create(&a, "Unseen behind the damage");
    create(&b, "Unseen and readable");
    let path = |m: &Machine| {
        m.bead(["info"]).unwrap()["path"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let (damaged, healthy) = (path(&a), path(&b));
    let mut written = segments(std::path::Path::new(&damaged));
    written.sort();
    let segment = written.pop().unwrap();
    let original = std::fs::read(&segment).unwrap();
    std::fs::remove_file(&segment).unwrap();
    std::fs::create_dir(&segment).unwrap();
    std::fs::write(std::path::Path::new(&healthy).join("meta.json"), "{").unwrap();
    std::fs::create_dir_all(a.home().join("old copy/events")).unwrap();
    let cursor = std::fs::read(a.home().join(".recap.json")).unwrap();
    let answer = recap(&a);
    assert_eq!(each(&answer, "title"), ["Unseen and readable"]);
    let trackers = answer["workspaces"].as_array().unwrap();
    let errors: Vec<&str> = (trackers.iter())
        .filter_map(|tracker| tracker["error"]["code"].as_str())
        .collect();
    assert_eq!(errors, ["IO", "CONFIG"], "{answer:?}");
    assert_eq!(named(&answer), name);
    assert_ne!(name, healthy_id, "named by its id, not its journal");
    let told = a.run(["recap"]).stdout;
    assert!(told.contains("old copy\n  cannot be read: "), "{told}");
    assert!(told.contains("is not a workspace id"), "{told}");
    let marks = |text: &[u8]| parse_json(std::str::from_utf8(text).unwrap()).unwrap();
    let id = trackers
        .iter()
        .find(|t| t["error"]["code"] == Json::from("IO"));
    let id = id.unwrap()["workspace"].as_str().unwrap().to_owned();
    let now = std::fs::read(a.home().join(".recap.json")).unwrap();
    assert_eq!(
        marks(&now)["workspaces"][&*id],
        marks(&cursor)["workspaces"][&*id]
    );
    std::fs::remove_dir(&segment).unwrap();
    std::fs::write(&segment, original).unwrap();
    assert_eq!(each(&recap(&a), "title"), ["Unseen behind the damage"]);
}

#[test]
fn an_entry_of_the_home_bead_cannot_inspect_is_reported_and_the_others_still_show() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "one"]);
    create(&a, "Shown all the same");
    let entry = a.home().join("loop");
    std::os::unix::fs::symlink("loop", &entry).unwrap();
    let answer = a.bead(["recap"]).unwrap();
    assert_eq!(each(&answer, "title"), ["Shown all the same"]);
    let trackers = answer["workspaces"].as_array().unwrap();
    let found = trackers
        .iter()
        .find(|t| t["workspace"] == Json::from("loop"));
    let error = &found.unwrap_or_else(|| panic!("{answer:?}"))["error"];
    assert_eq!(error["code"].as_str(), Some("IO"), "{answer:?}");
    let message = error["message"].as_str().unwrap();
    assert!(message.contains(entry.to_str().unwrap()), "{message}");
}

#[test]
fn a_store_whose_journal_bead_cannot_inspect_is_reported_and_shows_once_it_can() {
    if skipped_as_root("root ignores directory modes") {
        return;
    }
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let (_other, b) = beside(&a, Machine::new);
    a.bead(["init", "--prefix", "one"]);
    b.bead(["init", "--prefix", "two"]);
    create(&a, "Readable");
    create(&b, "Behind a directory bead cannot search");
    let path = b.bead(["info"]).unwrap()["path"]
        .as_str()
        .unwrap()
        .to_owned();
    let store = std::path::Path::new(&path);
    let searchable = std::fs::metadata(store).unwrap().permissions();
    std::fs::set_permissions(store, std::fs::Permissions::from_mode(0o600)).unwrap();
    let run = a.run(["recap", "--advance", "--json"]);
    std::fs::set_permissions(store, searchable).unwrap();
    assert_eq!(run.returncode(), 0, "{}", run.stderr);
    let answer = parse_json(&run.stdout).unwrap();
    assert_eq!(each(&answer, "title"), ["Readable"]);
    let errors: Vec<&Json> = (answer["workspaces"].as_array().unwrap().iter())
        .map(|tracker| &tracker["error"])
        .filter(|error| error["code"].as_str().is_some())
        .collect();
    assert_eq!(errors.len(), 1, "{answer:?}");
    assert_eq!(errors[0]["code"].as_str(), Some("IO"), "{answer:?}");
    let message = errors[0]["message"].as_str().unwrap();
    let journal = store.join("events");
    assert!(message.contains(journal.to_str().unwrap()), "{message}");
    assert_eq!(
        each(&recap(&a), "title"),
        ["Behind a directory bead cannot search"]
    );
}

#[test]
fn a_tracker_unreadable_when_first_found_is_owed_its_window_until_it_is_shown() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let (_other, b) = beside(&a, Machine::new);
    a.bead(["init", "--prefix", "one"]);
    create(&a, "Seen");
    recap(&a);
    b.bead(["init", "--prefix", "two"]);
    create(&b, "Written after the last recap");
    let store = b.bead(["info"]).unwrap()["path"]
        .as_str()
        .unwrap()
        .to_owned();
    let segment = segments(std::path::Path::new(&store)).pop().unwrap();
    let original = std::fs::read(&segment).unwrap();
    std::fs::remove_file(&segment).unwrap();
    std::fs::create_dir(&segment).unwrap();
    create(&a, "Moves the cursor on");
    assert_eq!(each(&recap(&a), "title"), ["Moves the cursor on"]);
    assert!(a.run(["recap"]).stdout.contains("cannot be read"));
    std::fs::remove_dir(&segment).unwrap();
    std::fs::write(&segment, original).unwrap();
    let repaired = recap(&a);
    assert_eq!(each(&repaired, "title"), ["Written after the last recap"]);
    assert!(events(&recap(&a)).is_empty());
}

#[test]
fn a_store_whose_journal_path_is_unusable_when_first_found_is_owed_its_window() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let (_other, b) = beside(&a, Machine::new);
    a.bead(["init", "--prefix", "one"]);
    create(&a, "Seen");
    recap(&a);
    b.bead(["init", "--prefix", "two"]);
    create(&b, "Written before the cursor moved");
    let store = b.bead(["info"]).unwrap()["path"]
        .as_str()
        .unwrap()
        .to_owned();
    let journals = std::path::Path::new(&store).join("events");
    let held = journals.with_extension("held");
    std::fs::rename(&journals, &held).unwrap();
    std::fs::write(&journals, "").unwrap();
    create(&a, "Moves the cursor on");
    assert_eq!(each(&recap(&a), "title"), ["Moves the cursor on"]);
    let told = a.run(["recap"]).stdout;
    assert!(told.contains("is not a directory"), "{told}");
    std::fs::remove_file(&journals).unwrap();
    std::fs::rename(&held, &journals).unwrap();
    let repaired = recap(&a);
    assert_eq!(
        each(&repaired, "title"),
        ["Written before the cursor moved"]
    );
    assert!(events(&recap(&a)).is_empty());
}

fn owed_until_its_events_can_show(held: usize) {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let (_other, mut b) = beside(&a, crate::rust_only);
    b.extra.insert("BEAD_ROTATE_BYTES".into(), "1".into());
    a.bead(["init", "--prefix", "one"]);
    create(&a, "Seen");
    recap(&a);
    let before = |args: &[&str]| {
        b.cmd(args)
            .env("BEAD_FAILPOINTS", "clock@always=offset(-2d)")
            .json()
    };
    before(&["init", "--prefix", "two", "--offline"]);
    before(&["create", "Older than the last recap", "--offline"]);
    b.bead(["create", "Newer than the last recap", "--offline"]);
    let store = b.bead(["info"]).unwrap()["path"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut written = segments(std::path::Path::new(&store));
    written.sort();
    let segment = written.remove(held);
    let away = segment.with_extension("held");
    std::fs::rename(&segment, &away).unwrap();
    let waiting = recap(&a);
    assert!(events(&waiting).is_empty(), "{waiting:?}");
    let tracker = (waiting["workspaces"].as_array().unwrap().iter())
        .find(|tracker| tracker["pending"].as_i64() > Some(0));
    assert!(tracker.is_some(), "{waiting:?}");
    std::fs::rename(away, segment).unwrap();
    let arrived = recap(&a);
    assert_eq!(each(&arrived, "title"), ["Newer than the last recap"]);
    let new = (arrived["workspaces"].as_array().unwrap().iter())
        .find(|tracker| tracker["earlier"] == Json::from(1_i64));
    assert!(new.is_some(), "{arrived:?}");
    assert!(events(&recap(&a)).is_empty());
}

#[test]
fn a_tracker_whose_events_all_wait_for_its_init_stays_owed_its_window() {
    owed_until_its_events_can_show(0);
}

#[test]
fn a_tracker_with_only_its_init_in_causal_order_stays_owed_its_window() {
    owed_until_its_events_can_show(1);
}

#[test]
fn a_recap_that_only_owes_a_window_leaves_the_time_a_later_tracker_starts_at() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let (_other, b) = beside(&a, Machine::new);
    a.bead(["init", "--prefix", "one"]);
    create(&a, "Seen");
    recap(&a);
    let elsewhere = crate::sandbox();
    let c = Machine::new(&elsewhere, "c");
    c.bead(["init", "--prefix", "three"]);
    create(&c, "Written between the recaps");
    b.bead(["init", "--prefix", "two"]);
    assert!(events(&recap(&a)).is_empty());
    let store = c.store();
    std::fs::rename(&store, a.home().join(store.file_name().unwrap())).unwrap();
    let synced = recap(&a);
    assert_eq!(each(&synced, "title"), ["Written between the recaps"]);
    assert!(events(&recap(&a)).is_empty());
}

#[test]
fn the_cursor_files_cannot_be_taken_for_a_store() {
    let sandbox = crate::sandbox();
    let mut a = Machine::new(&sandbox, "a");
    for workspace in ["recap.json", "recap.lock"] {
        a.extra.insert("BEAD_WORKSPACE".into(), workspace.into());
        a.bead(["init", "--prefix", "ex", "--offline"]);
        a.bead(["create", workspace, "--offline"]);
    }
    let answer = recap(&a);
    assert_eq!(answer["workspaces"].as_array().unwrap().len(), 2);
    assert_eq!(events(&answer).len(), 2);
    assert!(a.home().join("recap.json/events").is_dir());
    assert!(a.home().join(".recap.json").is_file());
    assert!(events(&recap(&a)).is_empty());
}

#[test]
fn a_cursor_that_is_not_one_is_reported_and_never_replaced() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    create(&a, "Unseen");
    let path = a.home().join(".recap.json");
    for bytes in [
        "{",
        "[]",
        r#"{"version":2,"at":null,"workspaces":{}}"#,
        r#"{"version":1,"at":-5,"workspaces":{}}"#,
        r#"{"version":1,"at":null,"workspaces":{"x":{"frontier":["not-an-id"]}}}"#,
        r#"{"version":1,"at":null,"workspaces":{"x":{"frontier":[],"since":5}}}"#,
        r#"{"version":1,"at":null,"workspaces":{"x":{"since":-5}}}"#,
        r#"{"version":1,"at":null,"workspaces":{"x":["01a14b4b-95d9-7c23-b4ee-7497eb80f4e6"]}}"#,
        r#"{"version":1,"at":null,"workspaces":{},"future":true}"#,
    ] {
        std::fs::write(&path, bytes).unwrap();
        for args in [&["recap", "--json"][..], &["recap", "--advance", "--json"]] {
            let run = a.run(args);
            assert_eq!(
                (run.returncode(), code(&run)),
                (1, "IO".to_owned()),
                "{bytes}"
            );
            assert!(run.stdout.is_empty());
            assert!(run.stderr.contains(".recap.json"), "{}", run.stderr);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), bytes);
        }
    }
    std::fs::remove_file(path).unwrap();
    assert_eq!(events(&recap(&a)).len(), 1);
}

#[test]
fn the_cursor_keeps_a_frontier_however_long_the_history() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let key = create(&a, "Busy");
    for n in 0..30 {
        a.bead([
            "comments",
            "add",
            &key,
            &format!("comment {n}"),
            "--offline",
        ]);
    }
    assert_eq!(events(&recap(&a)).len(), 31);
    let cursor = std::fs::read_to_string(a.home().join(".recap.json")).unwrap();
    let cursor = parse_json(&cursor).unwrap();
    let marks = cursor["workspaces"].as_object().unwrap();
    let (_, mark) = marks.iter().next().unwrap();
    assert_eq!(mark.as_object().unwrap().len(), 1, "{cursor:?}");
    assert_eq!(mark["frontier"].as_array().unwrap().len(), 1, "{cursor:?}");
}

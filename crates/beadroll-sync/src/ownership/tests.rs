use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;

use beadroll_core::json::{Format, Object, Value, write};
use beadroll_store::{Settings, Workspace, layout};
use beadroll_test_support::{Sandbox, built_bead};

use super::{Mode, note_fetched};
use crate::Link;

fn public_remote_counts<'a>(link: &'a Link<'_>) -> &'a HashMap<String, usize> {
    &link.remote_counts
}

/// A claim made offline records the mode replay reads as provisional (`Claiming::provisional`).
#[test]
fn an_offline_claim_is_written_with_the_provisional_mode() {
    assert_eq!(Mode::Offline.as_str(), beadroll_core::op::PROVISIONAL);
    assert_ne!(Mode::Online.as_str(), beadroll_core::op::PROVISIONAL);
    let _ = public_remote_counts;
}

#[test]
fn note_fetched_writes_published_entries_in_deterministic_order() {
    let sandbox = Sandbox::new(built_bead());
    let home = sandbox.root().join("home");
    let vars = BTreeMap::from([
        (OsString::from("BEAD_HOME"), home.into_os_string()),
        (
            OsString::from("BEAD_FAILPOINTS"),
            OsString::from("atomic-write:meta.json@always=sleep(0)"),
        ),
    ]);
    let settings = Arc::new(
        Settings::from_process(
            vars,
            None,
            sandbox.root().as_os_str().to_owned(),
            sandbox.root().to_path_buf(),
            &|_| None,
        )
        .unwrap(),
    );
    for round in 0..8 {
        let ws = Workspace::new(
            Arc::clone(&settings),
            &format!("store-{round}"),
            None,
            None,
            Object::new(),
        )
        .unwrap();
        let mut initial = Object::new();
        initial.insert("events/zzzz0007/000001.jsonl".into(), Value::from(2));
        initial.insert("events/bbbb0002/000001.jsonl".into(), Value::from(5));
        initial.insert("events/dddd0004/000001.jsonl".into(), Value::from(1));
        ws.save_meta(&[("published", Value::from(initial))])
            .unwrap();

        let remote = HashMap::from([
            ("events/ffff0006/000001.jsonl".to_owned(), 1usize),
            ("events/cccc0003/000001.jsonl".to_owned(), 3usize),
            ("events/aaaa0001/000001.jsonl".to_owned(), 2usize),
            ("events/eeee0005/000001.jsonl".to_owned(), 7usize),
            ("events/bbbb0002/000001.jsonl".to_owned(), 2usize),
            ("events/dddd0004/000001.jsonl".to_owned(), 4usize),
            ("events/zzzz0007/000001.jsonl".to_owned(), 6usize),
        ]);
        note_fetched(&ws, &remote);
        let writes = settings.failpoints.hits("atomic-write:meta.json");
        // When every remote file is already recorded at or above its fetched count,
        // note_fetched leaves meta.json untouched.
        note_fetched(&ws, &remote);
        assert_eq!(settings.failpoints.hits("atomic-write:meta.json"), writes);

        let raw = std::fs::read_to_string(ws.dir.join(layout::META)).unwrap();
        let parsed = beadroll_core::json::parse(raw.as_bytes()).unwrap().value;
        let published = parsed.get("published").and_then(Value::as_object).unwrap();
        let keys: Vec<&str> = published.keys().map(String::as_str).collect();
        // Existing keys keep their written (nonlexical) order; newly fetched paths follow sorted.
        assert_eq!(
            keys,
            [
                "events/zzzz0007/000001.jsonl",
                "events/bbbb0002/000001.jsonl",
                "events/dddd0004/000001.jsonl",
                "events/aaaa0001/000001.jsonl",
                "events/cccc0003/000001.jsonl",
                "events/eeee0005/000001.jsonl",
                "events/ffff0006/000001.jsonl",
            ]
        );
        assert_eq!(
            published.get("events/zzzz0007/000001.jsonl"),
            Some(&Value::from(6))
        );
        assert_eq!(
            published.get("events/bbbb0002/000001.jsonl"),
            Some(&Value::from(5))
        );
        assert_eq!(
            published.get("events/dddd0004/000001.jsonl"),
            Some(&Value::from(4))
        );
    }
}

#[test]
fn note_fetched_cleans_up_legacy_remembered_origin_when_counts_are_unchanged() {
    let sandbox = Sandbox::new(built_bead());
    let home = sandbox.root().join("home");
    let vars = BTreeMap::from([
        (OsString::from("BEAD_HOME"), home.into_os_string()),
        (
            OsString::from("BEAD_FAILPOINTS"),
            OsString::from("atomic-write:meta.json@always=sleep(0)"),
        ),
    ]);
    let settings = Arc::new(
        Settings::from_process(
            vars,
            None,
            sandbox.root().as_os_str().to_owned(),
            sandbox.root().to_path_buf(),
            &|_| None,
        )
        .unwrap(),
    );
    let origin_a = OsString::from("https://forge.example/o/a.git");
    let origin_b = OsString::from("https://forge.example/o/b.git");
    let ws_a = Workspace::new(
        Arc::clone(&settings),
        "fixed",
        None,
        Some(origin_a),
        Object::new(),
    )
    .unwrap();
    std::fs::create_dir_all(&ws_a.dir).unwrap();
    let mut published = Object::new();
    published.insert("events/aaaa0001/000001.jsonl".into(), Value::from(3));
    let mut legacy = Object::new();
    legacy.insert(
        "remote".into(),
        Value::from("https://forge.example/o/a.git"),
    );
    legacy.insert("published".into(), Value::from(published));
    std::fs::write(
        ws_a.dir.join(layout::META),
        write(&Value::from(legacy), Format::INDENTED).unwrap(),
    )
    .unwrap();

    let remote = HashMap::from([("events/aaaa0001/000001.jsonl".to_owned(), 3usize)]);
    note_fetched(&ws_a, &remote);
    assert_eq!(settings.failpoints.hits("atomic-write:meta.json"), 1);

    let ws_b = Workspace::new(
        Arc::clone(&settings),
        "fixed",
        None,
        Some(origin_b.clone()),
        Object::new(),
    )
    .unwrap();
    assert_eq!(ws_b.remembered_remote().unwrap(), None);
    assert_eq!(ws_b.endpoint(None).unwrap().unwrap().url, origin_b);

    // Once the legacy origin entry is gone, unchanged counts skip rewriting meta.json.
    note_fetched(&ws_b, &remote);
    assert_eq!(settings.failpoints.hits("atomic-write:meta.json"), 1);
}

#[test]
fn note_fetched_checks_named_remote_only_once_when_fetched_counts_changed() {
    let sandbox = Sandbox::new(built_bead());
    let bin = sandbox.root().join("bin");
    let calls = sandbox.root().join("git.calls");
    std::fs::create_dir_all(&bin).unwrap();
    let fake_git = bin.join("git");
    std::fs::write(
        &fake_git,
        format!(
            "#!/bin/sh\nprintf 'x' >> '{}'\nprintf 'remote.coord.url https://forge.example/o/coord.git\\n'\n",
            calls.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake_git, std::fs::Permissions::from_mode(0o755)).unwrap();

    let vars = BTreeMap::from([
        (
            OsString::from("BEAD_HOME"),
            sandbox.root().join("home").into_os_string(),
        ),
        (
            OsString::from("PATH"),
            OsString::from(format!("{}:/usr/bin:/bin", bin.display())),
        ),
    ]);
    let settings = Arc::new(
        Settings::from_process(
            vars,
            None,
            sandbox.root().as_os_str().to_owned(),
            sandbox.root().to_path_buf(),
            &|_| None,
        )
        .unwrap(),
    );
    let ws = Workspace::new(
        Arc::clone(&settings),
        "coord-store",
        None,
        Some(OsString::from("https://forge.example/o/origin.git")),
        Object::new(),
    )
    .unwrap();
    std::fs::create_dir_all(&ws.dir).unwrap();
    let mut published = Object::new();
    published.insert("events/aaaa0001/000001.jsonl".into(), Value::from(1));
    let mut meta = Object::new();
    meta.insert("remote".into(), Value::from("coord"));
    meta.insert("published".into(), Value::from(published));
    std::fs::write(
        ws.dir.join(layout::META),
        write(&Value::from(meta), Format::INDENTED).unwrap(),
    )
    .unwrap();

    // When counts rise, save_meta already checks whether the remembered remote is origin;
    // note_fetched must not run remembered_remote() beforehand.
    let remote = HashMap::from([("events/aaaa0001/000001.jsonl".to_owned(), 5usize)]);
    note_fetched(&ws, &remote);
    assert_eq!(std::fs::read(&calls).unwrap().len(), 1);

    // When counts are unchanged on a non-origin named remote, remembered_remote() checks once
    // and skips save_meta.
    note_fetched(&ws, &remote);
    assert_eq!(std::fs::read(&calls).unwrap().len(), 2);
}

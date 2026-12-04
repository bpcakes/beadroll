use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::sync::Arc;

use beadroll_core::json::{Format, Int, Object, Value, write};
use beadroll_store::{Endpoint, MetadataRead, Settings, Workspace, layout, published_to};
use beadroll_test_support::{Sandbox, built_bead};

use super::{Mode, note_fetched, note_remote_published};
use crate::Link;

/// The remote a fetch in these tests is from: one no `published_to` names, which runs no git.
fn fetched_from(sandbox: &Sandbox) -> Endpoint {
    Endpoint::at(sandbox.origin())
}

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
        note_fetched(&ws, &fetched_from(&sandbox), None, &remote);
        let writes = settings.failpoints.hits("atomic-write:meta.json");
        // When every remote file is already recorded at or above its fetched count,
        // note_fetched leaves meta.json untouched.
        note_fetched(&ws, &fetched_from(&sandbox), None, &remote);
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
    note_fetched(&ws_a, &fetched_from(&sandbox), None, &remote);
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
    note_fetched(&ws_b, &fetched_from(&sandbox), None, &remote);
    assert_eq!(settings.failpoints.hits("atomic-write:meta.json"), 1);
}

/// A store in `sandbox` named `name`, with no remote of its own and nothing published.
fn store(sandbox: &Sandbox, name: &str) -> Workspace {
    let home = sandbox.root().join("home");
    let vars = BTreeMap::from([(OsString::from("BEAD_HOME"), home.into_os_string())]);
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
    Workspace::new(settings, name, None, None, Object::new()).unwrap()
}

/// The segment these tests count, and its count in `ws`'s published counts.
const SEGMENT: &str = "events/aaaa0001/000001.jsonl";
fn published_count(ws: &Workspace) -> Option<Int> {
    let meta = ws.metadata(MetadataRead::Strict).unwrap();
    meta.published().and_then(|counts| counts.count(SEGMENT))
}

/// Published counts of one: `SEGMENT` at 1.
fn one_published() -> Value {
    let mut published = Object::new();
    published.insert(SEGMENT.into(), Value::from(1));
    Value::from(published)
}

/// Counts recorded for another place than the remote fetched from (`published_to`, after a
/// one-call `--remote`) are left as they are: what one remote holds says nothing of another.
#[test]
fn note_fetched_leaves_the_counts_of_another_remote_as_they_are() {
    let sandbox = Sandbox::new(built_bead());
    let ws = store(&sandbox, "two-remotes");
    let usual = Endpoint::at(sandbox.root().join("usual.git"));
    let other = Endpoint::at(sandbox.root().join("other.git"));
    let to = published_to(&ws, &usual);
    (ws.save_meta(&[("published", one_published()), ("published_to", to)])).unwrap();
    let fetched = HashMap::from([(SEGMENT.to_owned(), 5usize)]);
    note_fetched(&ws, &other, Some(OsStr::new("other")), &fetched);
    assert_eq!(published_count(&ws), Some(Int::from(1)), "the other's");
    note_fetched(&ws, &usual, None, &fetched);
    assert_eq!(published_count(&ws), Some(Int::from(5)));
}

/// Counts with no place recorded, written before `published_to` was, are the usual remote's, as
/// `unpublished_count` reads them: a fetch from a remote named for one call leaves them as they
/// are, and one from the usual remote raises them and saves them with it as their place, as a sync
/// saves its own.
#[test]
fn note_fetched_takes_counts_with_no_place_for_the_usual_remotes() {
    let sandbox = Sandbox::new(built_bead());
    let ws = store(&sandbox, "no-place");
    let usual = Endpoint::at(sandbox.root().join("usual.git"));
    let other = Endpoint::at(sandbox.root().join("other.git"));
    (ws.save_meta(&[("published", one_published())])).unwrap();
    let place = |ws: &Workspace| {
        let meta = ws.metadata(MetadataRead::Strict).unwrap();
        meta.value("published_to").cloned()
    };
    let fetched = HashMap::from([(SEGMENT.to_owned(), 5usize)]);
    note_fetched(&ws, &other, Some(OsStr::new("other")), &fetched);
    assert_eq!(published_count(&ws), Some(Int::from(1)), "the other's");
    assert_eq!(place(&ws), None, "given the other's place");
    note_fetched(&ws, &usual, None, &fetched);
    assert_eq!(published_count(&ws), Some(Int::from(5)));
    assert_eq!(place(&ws), Some(published_to(&ws, &usual)), "no place");
}

/// Settings whose checkout `git` appends a byte per call to `calls` inside an apostrophe-named
/// directory, with `atomic-write:meta.json` counted in `settings.failpoints`.
fn settings_with_fake_git(sandbox: &Sandbox) -> (Arc<Settings>, PathBuf) {
    let quoted = sandbox.root().join("quote's");
    let bin = quoted.join("bin");
    let calls = quoted.join("git.calls");
    std::fs::create_dir_all(&bin).unwrap();
    let fake_git = bin.join("git");
    std::fs::write(
        &fake_git,
        "#!/bin/sh\nprintf 'x' >> \"$CALLS\"\ncase \"$*\" in\n  *coord*) printf 'remote.coord.url https://forge.example/o/coord.git\\n' ;;\n  *) exit 1 ;;\nesac\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake_git, std::fs::Permissions::from_mode(0o755)).unwrap();

    let path = std::env::join_paths([
        bin.as_path(),
        std::path::Path::new("/usr/bin"),
        std::path::Path::new("/bin"),
    ])
    .unwrap();
    let vars = BTreeMap::from([
        (
            OsString::from("BEAD_HOME"),
            quoted.join("home").into_os_string(),
        ),
        (
            OsString::from("BEAD_FAILPOINTS"),
            OsString::from("atomic-write:meta.json@always=sleep(0)"),
        ),
        (OsString::from("CALLS"), calls.clone().into_os_string()),
        (OsString::from("PATH"), path),
    ]);
    let settings = Arc::new(
        Settings::from_process(vars, None, quoted.as_os_str().to_owned(), quoted, &|_| None)
            .unwrap(),
    );
    (settings, calls)
}

#[test]
fn note_fetched_checks_named_remote_once_and_skips_write_when_unchanged() {
    let sandbox = Sandbox::new(built_bead());
    let (settings, calls) = settings_with_fake_git(&sandbox);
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

    // When counts rise, save_meta checks whether the remembered remote is origin once and persists
    // the updated count, with its place: `published_to` asks for the checkout's top, its combined
    // rev-parse and then the fact alone here (a run has both from discovery), once a process.
    let remote = HashMap::from([("events/aaaa0001/000001.jsonl".to_owned(), 5usize)]);
    note_fetched(&ws, &fetched_from(&sandbox), None, &remote);
    assert_eq!(std::fs::read(&calls).unwrap().len(), 3);
    assert_eq!(settings.failpoints.hits("atomic-write:meta.json"), 1);
    assert_eq!(
        ws.metadata(MetadataRead::Strict)
            .unwrap()
            .published()
            .and_then(|counts| counts.count("events/aaaa0001/000001.jsonl")),
        Some(Int::from(5))
    );

    // When counts are unchanged on a non-origin named remote, drop_remembered_origin checks once
    // and leaves meta.json untouched.
    note_fetched(&ws, &fetched_from(&sandbox), None, &remote);
    assert_eq!(std::fs::read(&calls).unwrap().len(), 4);
    assert_eq!(settings.failpoints.hits("atomic-write:meta.json"), 1);
}

#[test]
fn note_fetched_checks_rewrite_rules_once_when_cleaning_up_legacy_ssh_origin() {
    let sandbox = Sandbox::new(built_bead());
    let (settings, calls) = settings_with_fake_git(&sandbox);
    let ssh_ws = Workspace::new(
        Arc::clone(&settings),
        "ssh-origin-store",
        None,
        Some(OsString::from("https://forge.example/o/a.git")),
        Object::new(),
    )
    .unwrap();
    std::fs::create_dir_all(&ssh_ws.dir).unwrap();
    let mut ssh_published = Object::new();
    ssh_published.insert("events/aaaa0001/000001.jsonl".into(), Value::from(3));
    let mut ssh_meta = Object::new();
    ssh_meta.insert("remote".into(), Value::from("git@forge.example:o/a.git"));
    ssh_meta.insert("published".into(), Value::from(ssh_published));
    std::fs::write(
        ssh_ws.dir.join(layout::META),
        write(&Value::from(ssh_meta), Format::INDENTED).unwrap(),
    )
    .unwrap();

    // Legacy SSH origin against HTTPS checkout origin checks rewrite rules once per URL (two git
    // calls total) and rewrites meta.json once to drop the legacy remote entry.
    let unchanged = HashMap::from([("events/aaaa0001/000001.jsonl".to_owned(), 3usize)]);
    note_fetched(&ssh_ws, &fetched_from(&sandbox), None, &unchanged);
    assert_eq!(std::fs::read(&calls).unwrap().len(), 2);
    assert_eq!(settings.failpoints.hits("atomic-write:meta.json"), 1);
    assert_eq!(ssh_ws.remembered_remote().unwrap(), None);

    // Subsequent unchanged fetches neither run git nor rewrite meta.json.
    note_fetched(&ssh_ws, &fetched_from(&sandbox), None, &unchanged);
    assert_eq!(std::fs::read(&calls).unwrap().len(), 2);
    assert_eq!(settings.failpoints.hits("atomic-write:meta.json"), 1);
}

/// Saving remote counts on receipt recognition or lost-acknowledgement recovery must preserve the
/// exact `published` map key order written by `Link::published_counts` (all segments first, then
/// all claims, each in path-component order), even when replica A's claims sort before replica B's
/// segments as full strings.
#[test]
fn note_remote_published_matches_published_counts_key_order() {
    let sandbox = Sandbox::new(built_bead());
    let home = sandbox.root().join("home");
    let vars = BTreeMap::from([(OsString::from("BEAD_HOME"), home.into_os_string())]);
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
    let remote = Endpoint::at(sandbox.origin());
    for round in 0..8 {
        let ws = Workspace::new(
            Arc::clone(&settings),
            &format!("remote-order-{round}"),
            None,
            None,
            Object::new(),
        )
        .unwrap();
        let a_dir = ws.events_dir.join("aaaa0001");
        let b_dir = ws.events_dir.join("bbbb0002");
        let a_claims = a_dir.join(layout::CLAIMS);
        let b_claims = b_dir.join(layout::CLAIMS);
        std::fs::create_dir_all(&a_claims).unwrap();
        std::fs::create_dir_all(&b_claims).unwrap();
        std::fs::write(a_dir.join("000001.jsonl"), b"{}\n{}\n").unwrap();
        std::fs::write(a_dir.join("000002.jsonl"), b"{}\n").unwrap();
        std::fs::write(b_dir.join("000001.jsonl"), b"{}\n{}\n{}\n").unwrap();
        let claim_1 = "01900000-0000-7000-8000-000000000001.json";
        let claim_2 = "01900000-0000-7000-8000-000000000002.json";
        let claim_3 = "01900000-0000-7000-8000-000000000003.json";
        std::fs::write(a_claims.join(claim_1), b"{}\n").unwrap();
        std::fs::write(a_claims.join(claim_2), b"{}\n").unwrap();
        std::fs::write(b_claims.join(claim_3), b"{}\n").unwrap();

        let mut link = Link::new(&ws, &remote).unwrap();
        let expected = link.published_counts().unwrap();

        let remote_counts = HashMap::from([
            (format!("events/aaaa0001/claims/{claim_2}"), 1usize),
            ("events/bbbb0002/000001.jsonl".to_owned(), 3usize),
            (format!("events/bbbb0002/claims/{claim_3}"), 1usize),
            ("events/aaaa0001/000002.jsonl".to_owned(), 1usize),
            (format!("events/aaaa0001/claims/{claim_1}"), 1usize),
            ("events/aaaa0001/000001.jsonl".to_owned(), 2usize),
        ]);
        note_remote_published(&ws, &remote, &remote_counts);

        let raw = std::fs::read_to_string(ws.dir.join(layout::META)).unwrap();
        let parsed = beadroll_core::json::parse(raw.as_bytes()).unwrap().value;
        let actual = parsed.get("published").and_then(Value::as_object).unwrap();
        let keys: Vec<&str> = actual.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "events/aaaa0001/000001.jsonl",
                "events/aaaa0001/000002.jsonl",
                "events/bbbb0002/000001.jsonl",
                &format!("events/aaaa0001/claims/{claim_1}"),
                &format!("events/aaaa0001/claims/{claim_2}"),
                &format!("events/bbbb0002/claims/{claim_3}"),
            ]
        );
        assert_eq!(
            write(&Value::from(actual.clone()), Format::INDENTED).unwrap(),
            write(&Value::from(expected), Format::INDENTED).unwrap(),
        );
    }
}

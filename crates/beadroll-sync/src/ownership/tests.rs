use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::sync::Arc;

use beadroll_core::json::{Fields, Format, Int, Object, Value, write};
use beadroll_store::{
    Endpoint, MetadataRead, NonEmptyUrl, Settings, Workspace, layout, published_to,
};
use beadroll_test_support::{Sandbox, built_bead, executable};

use super::{Mode, note_fetched, note_fetched_for, note_remote_published_with};
use crate::Link;
use crate::testing::{settings_in, store, workspace};

const SEGMENT: &str = "events/aaaa0001/000001.jsonl";
const ORIGIN: &str = "https://forge.example/o/a.git";
const COUNT_WRITES: &str = "atomic-write:meta.json@always=sleep(0)";

fn published_entries(ws: &Workspace) -> Object {
    let raw = std::fs::read(ws.dir.join(layout::META)).unwrap();
    let parsed = beadroll_core::json::parse(&raw).unwrap().value;
    parsed
        .get("published")
        .and_then(Value::as_object)
        .unwrap()
        .clone()
}

fn published(count: i64) -> Value {
    Fields::new().with(SEGMENT, count).into_value()
}

fn remember_legacy(ws: &Workspace, remote: &str, count: i64) {
    std::fs::create_dir_all(&ws.dir).unwrap();
    let meta = Fields::new()
        .with("remote", remote)
        .with("published", published(count))
        .into_value();
    std::fs::write(
        ws.dir.join(layout::META),
        write(&meta, Format::INDENTED).unwrap(),
    )
    .unwrap();
}

fn fetched_from(sandbox: &Sandbox) -> Endpoint {
    Endpoint::at(sandbox.origin()).unwrap()
}

fn public_remote_counts<'a>(link: &'a Link<'_>) -> &'a HashMap<String, usize> {
    &link.remote_counts
}

#[test]
fn an_offline_claim_is_written_with_the_provisional_mode() {
    assert_eq!(Mode::Offline.as_str(), beadroll_core::op::PROVISIONAL);
    assert_ne!(Mode::Online.as_str(), beadroll_core::op::PROVISIONAL);
    let _ = public_remote_counts;
}

#[test]
fn note_fetched_writes_published_entries_in_deterministic_order() {
    let sandbox = Sandbox::new(built_bead());
    let settings = settings_in(&sandbox, &[("BEAD_FAILPOINTS", COUNT_WRITES)]);
    for round in 0..8 {
        let ws = workspace(&settings, &format!("store-{round}"), None);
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
        note_fetched(&ws, &fetched_from(&sandbox), None, &remote);
        assert_eq!(settings.failpoints.hits("atomic-write:meta.json"), writes);

        let published = published_entries(&ws);
        let keys: Vec<&str> = published.keys().map(String::as_str).collect();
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
    let settings = settings_in(&sandbox, &[("BEAD_FAILPOINTS", COUNT_WRITES)]);
    let ws_a = workspace(&settings, "fixed", Some(ORIGIN));
    remember_legacy(&ws_a, ORIGIN, 3);

    let remote = HashMap::from([(SEGMENT.to_owned(), 3usize)]);
    note_fetched(&ws_a, &fetched_from(&sandbox), None, &remote);
    assert_eq!(settings.failpoints.hits("atomic-write:meta.json"), 1);

    let origin_b = "https://forge.example/o/b.git";
    let ws_b = workspace(&settings, "fixed", Some(origin_b));
    assert_eq!(ws_b.remembered_remote().unwrap(), None);
    assert_eq!(
        ws_b.endpoint(None).unwrap().unwrap().url.into_os_string(),
        origin_b
    );

    note_fetched(&ws_b, &fetched_from(&sandbox), None, &remote);
    assert_eq!(settings.failpoints.hits("atomic-write:meta.json"), 1);
}

fn published_count(ws: &Workspace) -> Option<Int> {
    let meta = ws.metadata(MetadataRead::Strict).unwrap();
    meta.published().and_then(|counts| counts.count(SEGMENT))
}

fn check_fetch_sources(sandbox: &Sandbox, ws: &Workspace, usual: &Endpoint, before: Option<Value>) {
    let other = Endpoint::at(sandbox.root().join("other.git")).unwrap();
    let place = || {
        let meta = ws.metadata(MetadataRead::Strict).unwrap();
        meta.value("published_to").cloned()
    };
    let fetched = HashMap::from([(SEGMENT.to_owned(), 5usize)]);
    note_fetched(ws, &other, Some(OsStr::new("other")), &fetched);
    assert_eq!(
        published_count(ws),
        Some(Int::from(1)),
        "count after fetching from the other remote"
    );
    assert_eq!(
        place(),
        before,
        "destination after fetching from the other remote"
    );
    note_fetched(ws, usual, None, &fetched);
    assert_eq!(published_count(ws), Some(Int::from(5)));
    assert_eq!(place(), Some(published_to(ws, usual)));
}

#[test]
fn note_fetched_leaves_the_counts_of_another_remote_as_they_are() {
    let sandbox = Sandbox::new(built_bead());
    let ws = store(&sandbox, "two-remotes");
    let usual = Endpoint::at(sandbox.root().join("usual.git")).unwrap();
    let to = published_to(&ws, &usual);
    ws.save_meta(&[("published", published(1)), ("published_to", to.clone())])
        .unwrap();
    check_fetch_sources(&sandbox, &ws, &usual, Some(to));
}

#[test]
fn note_fetched_takes_counts_with_no_place_for_the_usual_remotes() {
    let sandbox = Sandbox::new(built_bead());
    let ws = store(&sandbox, "no-place");
    let usual = Endpoint::at(sandbox.root().join("usual.git")).unwrap();
    ws.save_meta(&[("published", published(1))]).unwrap();
    check_fetch_sources(&sandbox, &ws, &usual, None);
}

fn settings_with_fake_git(sandbox: &Sandbox) -> (Arc<Settings>, PathBuf) {
    let quoted = sandbox.root().join("quote's");
    let bin = quoted.join("bin");
    let calls = quoted.join("git.calls");
    std::fs::create_dir_all(&bin).unwrap();
    executable(
        bin.join("git"),
        "#!/bin/sh\nprintf 'x' >> \"$CALLS\"\ncase \"$*\" in\n  *coord*) printf 'remote.coord.url https://forge.example/o/coord.git\\n' ;;\n  *) exit 1 ;;\nesac\n",
    );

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
            OsString::from(COUNT_WRITES),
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

fn check_fetch(
    sandbox: &Sandbox,
    ws: &Workspace,
    calls: &std::path::Path,
    count: usize,
    expected_calls: usize,
) {
    let remote = HashMap::from([(SEGMENT.to_owned(), count)]);
    note_fetched(ws, &fetched_from(sandbox), None, &remote);
    assert_eq!(std::fs::read(calls).unwrap().len(), expected_calls);
    assert_eq!(ws.settings.failpoints.hits("atomic-write:meta.json"), 1);
    assert_eq!(published_count(ws), Some(Int::from_u64(count as u64)));
}

#[test]
fn note_fetched_checks_named_remote_once_and_skips_write_when_unchanged() {
    let sandbox = Sandbox::new(built_bead());
    let (settings, calls) = settings_with_fake_git(&sandbox);
    let ws = workspace(
        &settings,
        "coord-store",
        Some("https://forge.example/o/origin.git"),
    );
    remember_legacy(&ws, "coord", 1);
    check_fetch(&sandbox, &ws, &calls, 5, 3);
    check_fetch(&sandbox, &ws, &calls, 5, 4);
}

#[test]
fn note_fetched_checks_rewrite_rules_once_when_cleaning_up_legacy_ssh_origin() {
    let sandbox = Sandbox::new(built_bead());
    let (settings, calls) = settings_with_fake_git(&sandbox);
    let ws = workspace(&settings, "ssh-origin-store", Some(ORIGIN));
    remember_legacy(&ws, "git@forge.example:o/a.git", 3);
    check_fetch(&sandbox, &ws, &calls, 3, 2);
    assert_eq!(ws.remembered_remote().unwrap(), None);
    check_fetch(&sandbox, &ws, &calls, 3, 2);
}

#[test]
fn note_remote_published_matches_published_counts_key_order() {
    let sandbox = Sandbox::new(built_bead());
    let settings = settings_in(&sandbox, &[]);
    let remote = fetched_from(&sandbox);
    for round in 0..8 {
        let ws = workspace(&settings, &format!("remote-order-{round}"), None);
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
        note_remote_published_with(&ws, link.sync_meta(), &remote_counts);

        let actual = published_entries(&ws);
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
            write(&Value::from(actual), Format::INDENTED).unwrap(),
            write(&Value::from(expected), Format::INDENTED).unwrap(),
        );
    }
}

#[test]
fn note_fetched_with_preserves_precomputed_destination_after_cancellation() {
    use beadroll_git::{Cancel, Deadline};

    let sandbox = Sandbox::new(built_bead());
    let [machine] = sandbox.machines(["a"]);
    let machine = machine.initialized("t");
    let sub = machine.checkout().join("nested").join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let base_ws = crate::testing::machine_workspace(&sandbox, &machine, "backoff@always=skip");
    let cancel = Arc::new(Cancel::new().unwrap());
    let mut settings = (*base_ws.settings).clone();
    settings.cwd = sub.clone();
    settings.git = settings
        .git
        .with_dir(sub)
        .with_deadline(Deadline::Never, Arc::clone(&cancel));
    let ws = Workspace::new(
        Arc::new(settings),
        &base_ws.id,
        base_ws.name.clone(),
        Some(OsString::from("../origin.git")),
        base_ws.config.clone(),
    )
    .unwrap();
    let endpoint = Endpoint {
        url: NonEmptyUrl::new("../origin.git").unwrap(),
        own_push_url: false,
        name: Some(OsString::from("origin")),
    };
    let sync_meta = ws.resolve_sync_meta(&endpoint).unwrap();
    let expected = sync_meta.published_to().clone();
    ws.save_meta(&[("published", published(1))]).unwrap();

    cancel.cancel();
    let remote = HashMap::from([(SEGMENT.to_owned(), 5usize)]);
    note_fetched_for(&ws, &sync_meta, None, &remote);
    let meta = ws.metadata(MetadataRead::Strict).unwrap();
    assert_eq!(meta.value("published_to"), Some(&expected));
    assert_eq!(
        meta.published().and_then(|counts| counts.count(SEGMENT)),
        Some(Int::from(5))
    );
}

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beadroll_core::id::EventId;
use beadroll_core::journal::JournalOrder;
use beadroll_core::json::{Object, Value};
use beadroll_core::projection::{ContentSum, TextsGeneration};
use beadroll_core::replay::replay;
use beadroll_core::state::{Issue, State};
use beadroll_test_support::events::{
    Event, creation, ordered_id as id, text_field, titled, writer_id,
};

use super::file::{Held, Made};
use super::{file, grown, kept, projection, projection_path, read_texts, resummed, same};
use crate::fs::content_sum;
use crate::journal::{append_events, encode_events, load_journal, write_attempt_file};
use crate::memo::FileKey;
use crate::settings::Settings;
use crate::view::view;
use crate::workspace::Workspace;

pub(super) const HERE: &str = "0000aa01";

fn store(home: &Path, build: Option<&str>) -> Workspace {
    failing(home, build, None)
}

fn failing(home: &Path, build: Option<&str>, failpoints: Option<&str>) -> Workspace {
    let mut settings = Settings::at_home(home, failpoints);
    settings.build = build.map(str::to_owned);
    let ws = crate::testing::workspace(settings, "store");
    std::fs::create_dir_all(ws.events_dir.join(HERE)).unwrap();
    ws
}

fn fresh_store() -> (tempfile::TempDir, Workspace) {
    let home = tempfile::tempdir().unwrap();
    let ws = store(home.path(), Some("this build"));
    (home, ws)
}

fn populated_store() -> (tempfile::TempDir, Workspace) {
    let (home, ws) = fresh_store();
    begun(&ws);
    (home, ws)
}

pub(super) fn event(n: u128, deps: &[u128], op: &str, issue: u128, data: Object) -> Value {
    let deps: Vec<String> = deps.iter().map(|dep| id(*dep)).collect();
    Event::new(&id(n), op)
        .replica(HERE)
        .deps(&deps)
        .issue(&id(issue))
        .data(Value::from(data))
        .json()
}

fn create(n: u128, deps: &[u128], key: &str) -> Value {
    event(n, deps, "create", n, creation(key))
}

fn title(n: u128, deps: &[u128], issue: u128, title: &str) -> Value {
    event(n, deps, "set", issue, titled(title))
}

fn comment(n: u128, deps: &[u128], issue: u128, text: &str) -> Value {
    let mut data = Object::new();
    data.insert("text".into(), Value::from(text));
    event(n, deps, "comment", issue, data)
}

fn uid(n: u128) -> EventId {
    EventId::parse(&id(n)).unwrap()
}

fn begun(ws: &Workspace) {
    let mut init = Object::new();
    init.insert("prefix".into(), Value::from("pr"));
    let events = [
        event(1, &[], "init", 1, init),
        create(2, &[1], "pr-a1"),
        create(3, &[2], "pr-b2"),
        title(4, &[3], 3, "renamed"),
    ];
    append_events(ws, writer_id(HERE), &events).unwrap();
}

fn append_creates(ws: &Workspace, numbers: std::ops::Range<u128>) {
    let creates: Vec<_> = numbers
        .map(|n| create(n, &[n - 1], &format!("pr-{n}")))
        .collect();
    append_events(ws, writer_id(HERE), &creates).unwrap();
}

fn append_title(ws: &Workspace, n: u128) {
    append_events(
        ws,
        writer_id(HERE),
        &[title(n, &[n - 1], 5, &format!("title {n}"))],
    )
    .unwrap();
}

pub(super) fn answers(state: &State) -> String {
    let issues: Vec<String> = (state.issues_by_key().iter())
        .map(|issue| format!("{issue:?}"))
        .collect();
    format!("{issues:?} {:?} {:?}", state.integrity(), state.renames())
}

pub(super) fn replayed(ws: &Workspace) -> String {
    answers(&replay(load_journal(ws).unwrap()).unwrap())
}

pub(super) fn hydrated_projection(ws: &Workspace) -> State {
    let mut projected = projection(ws).unwrap().into_state();
    let uids: Vec<EventId> = projected.issues().map(Issue::uid).collect();
    assert!(read_texts(ws, &mut projected, uids));
    projected
}

fn replays(ws: &Workspace) -> bool {
    let replayed = replayed(ws);
    let projected = hydrated_projection(ws);
    answers(&view(ws).unwrap()) == replayed && answers(&projected) == replayed
}

fn made(ws: &Workspace) -> Option<BTreeMap<String, u64>> {
    let stored = file::read(&projection_path(ws))?;
    Some(
        (stored.made.files.iter())
            .map(|held| (held.path.clone(), held.key.len()))
            .collect(),
    )
}

fn segment(ws: &Workspace) -> PathBuf {
    ws.events_dir.join(HERE).join("000001.jsonl")
}

fn claims(ws: &Workspace) -> PathBuf {
    ws.events_dir.join(HERE).join("claims")
}

fn claimed(ws: &Workspace, n: u128) -> PathBuf {
    claims(ws).join(format!("{}.json", id(n)))
}

fn offline_claim(ws: &Workspace, n: u128, dep: u128, issue: u128) {
    let mut claim = Object::new();
    claim.insert("mode".into(), Value::from("offline"));
    let attempt = [event(n, &[dep], "claim", issue, claim)];
    write_attempt_file(ws, &claimed(ws, n), &attempt).unwrap();
}

fn title_attempt(ws: &Workspace) -> PathBuf {
    let path = claimed(ws, 5);
    write_attempt_file(ws, &path, &[title(5, &[4], 2, "before")]).unwrap();
    path
}

fn aged(path: &Path) {
    let earlier = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
    beadroll_test_support::set_modified(path, earlier);
}

fn unsettle(ws: &Workspace) {
    aged(&projection_path(ws));
}

fn damaged_copies(bytes: &[u8], step: usize, mask: u8) -> impl Iterator<Item = Vec<u8>> {
    let cuts = (0..bytes.len()).map(|cut| bytes[..cut].to_vec());
    let flips = (0..bytes.len()).step_by(step).map(move |at| {
        let mut damaged = bytes.to_vec();
        damaged[at] ^= mask;
        damaged
    });
    cuts.chain(flips)
}

#[test]
fn a_projection_is_kept_and_read_back_as_the_journal_replayed() {
    let (_home, ws) = populated_store();
    assert!(made(&ws).is_none(), "nothing is kept before a command asks");
    assert!(replays(&ws));
    let size = std::fs::metadata(segment(&ws)).unwrap().len();
    let expected = BTreeMap::from([(format!("{HERE}/000001.jsonl"), size)]);
    assert_eq!(made(&ws), Some(expected));
    assert!(replays(&ws));
}

#[test]
fn records_appended_are_applied_after_it() {
    let (_home, ws) = populated_store();
    assert!(replays(&ws));
    append_events(&ws, writer_id(HERE), &[title(5, &[4], 2, "later")]).unwrap();
    offline_claim(&ws, 6, 5, 2);
    assert!(replays(&ws));
    let made = made(&ws).unwrap();
    assert_eq!(made.len(), 2, "{made:?}");
    let size = std::fs::metadata(segment(&ws)).unwrap().len();
    assert_eq!(made.get(&format!("{HERE}/000001.jsonl")), Some(&size));
}

#[test]
fn a_journal_changed_otherwise_is_replayed() {
    let (_home, ws) = populated_store();
    assert!(replays(&ws));
    unsettle(&ws);
    let data = std::fs::read_to_string(segment(&ws)).unwrap();
    std::fs::write(segment(&ws), data.replace("renamed", "RENAMED")).unwrap();
    assert!(replays(&ws));
    let lines: Vec<&str> = data.lines().take(3).collect();
    std::fs::write(segment(&ws), format!("{}\n", lines.join("\n"))).unwrap();
    assert!(replays(&ws));
    let before = made(&ws);
    let mut torn = std::fs::read(segment(&ws)).unwrap();
    torn.extend_from_slice(b"{\"v\": 1, \"id\"");
    std::fs::write(segment(&ws), torn).unwrap();
    assert!(replays(&ws));
    assert_eq!(made(&ws), before);
}

#[test]
fn an_identity_of_the_projections_own_tick_is_read_against_its_sum() {
    let path = format!("{HERE}/000001.jsonl");
    let key = FileKey::from_parts(crate::memo::FileKeyParts {
        len: 40,
        modified: 100,
        changed: 90,
        inode: 7,
        device: 3,
    });
    let held = |sum| Held {
        path: path.clone(),
        key,
        kind: JournalOrder::Sequenced,
        sum,
    };
    let made = |sum| Made {
        build: "this build".to_owned(),
        files: vec![held(sum)],
        texts: TextsGeneration::ZERO,
    };
    let now = [held(None)];
    let sum = Some(ContentSum::from_bytes([9; 16]));
    assert!(same(&made(sum), &now, &[], 101), "settled: nothing to read");
    assert_eq!(grown(&made(sum), &now, 101).unwrap().len(), 0);
    assert!(!same(&made(sum), &now, &[], 100), "of its own tick");
    let tails = grown(&made(sum), &now, 100).unwrap();
    let read: Vec<(&str, u64, Option<ContentSum>)> = (tails.iter())
        .map(|tail| (tail.path.as_str(), tail.from, tail.sum))
        .collect();
    assert_eq!(read, [(path.as_str(), 40, sum)], "read whole, against it");
    assert!(grown(&made(None), &now, 100).is_none(), "nothing summed");
}

#[test]
fn the_index_is_read_and_verified_only_when_requested() {
    let (_home, ws) = populated_store();
    assert!(replays(&ws));
    let path = projection_path(&ws);
    let stored = file::read(&path).unwrap();
    let mut bytes = std::fs::read(&path).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    std::fs::write(&path, &bytes).unwrap();

    let reread = file::read(&path).unwrap();
    assert_eq!(reread.state, stored.state);
    assert!(stored.decode(&ws.settings.failpoints).is_none());
    assert!(reread.decode(&ws.settings.failpoints).is_none());
    assert!(replays(&ws));
}

#[test]
fn a_damaged_projection_is_never_trusted() {
    let (_home, ws) = populated_store();
    assert!(replays(&ws));
    let path = projection_path(&ws);
    let good = std::fs::read(&path).unwrap();
    let assert_repaired = || {
        assert!(replays(&ws));
        assert_eq!(std::fs::read(&path).unwrap(), good);
    };
    for bytes in damaged_copies(&good, 7, 0x10) {
        std::fs::write(&path, &bytes).unwrap();
        assert!(
            file::read(&path)
                .and_then(|stored| stored.decode(&ws.settings.failpoints))
                .is_none()
        );
        assert_repaired();
    }
    std::fs::remove_file(&path).unwrap();
    assert_repaired();
}

#[test]
fn another_builds_projection_is_not_read() {
    let home = tempfile::tempdir().unwrap();
    let ws = store(home.path(), Some("one build"));
    begun(&ws);
    assert!(replays(&ws));
    let other = store(home.path(), Some("another build"));
    assert!(replays(&other));
    let stored = file::read(&projection_path(&ws)).unwrap();
    assert_eq!(stored.made.build, "another build");
    std::fs::remove_file(projection_path(&ws)).unwrap();
    let none = store(home.path(), None);
    assert!(replays(&none));
    assert!(!projection_path(&ws).exists());
}

#[test]
fn nothing_is_kept_where_there_is_no_store() {
    let (_home, ws) = fresh_store();
    std::fs::remove_dir_all(&ws.dir).unwrap();
    assert!(view(&ws).unwrap().prefix().is_none());
    assert!(!ws.dir.exists(), "a read made the store");
}

#[test]
fn a_projection_that_cannot_be_written_leaves_the_last_one() {
    let (home, ws) = populated_store();
    assert!(replays(&ws));
    let before = std::fs::read(projection_path(&ws)).unwrap();
    append_events(&ws, writer_id(HERE), &[title(5, &[4], 2, "later")]).unwrap();
    let full = failing(
        home.path(),
        Some("this build"),
        Some("atomic-write:/projection@always=errno(ENOSPC)"),
    );
    assert!(replays(&full));
    assert_eq!(std::fs::read(projection_path(&ws)).unwrap(), before);
    let left = beadroll_test_support::temporary_names(&ws.dir);
    assert!(left.is_empty(), "{left:?}");
    assert!(replays(&ws));
    assert_ne!(std::fs::read(projection_path(&ws)).unwrap(), before);
}

#[test]
fn a_segment_rewritten_and_then_appended_to_is_replayed() {
    let (_home, ws) = populated_store();
    assert!(replays(&ws));
    let data = std::fs::read_to_string(segment(&ws)).unwrap();
    std::fs::write(segment(&ws), data.replace("renamed", "RENAMED")).unwrap();
    append_events(&ws, writer_id(HERE), &[title(5, &[4], 2, "later")]).unwrap();
    assert!(replays(&ws));
}

#[test]
fn an_earlier_segment_that_grows_is_replayed() {
    let (_home, ws) = fresh_store();
    let mut init = Object::new();
    init.insert("prefix".into(), Value::from("pr"));
    let first = [event(1, &[], "init", 1, init), create(2, &[1], "pr-a1")];
    std::fs::write(segment(&ws), encode_events(first).unwrap()).unwrap();
    let second = ws.events_dir.join(HERE).join("000002.jsonl");
    std::fs::write(
        &second,
        encode_events([title(3, &[2], 2, "second")]).unwrap(),
    )
    .unwrap();
    assert!(replays(&ws));
    let mut labels = Object::new();
    labels.insert("labels".into(), Value::Array(vec![Value::from("ops")]));
    let late = encode_events([event(4, &[3], "label_add", 2, labels)]).unwrap();
    beadroll_test_support::append_bytes(&segment(&ws), &late);
    assert!(replays(&ws));
}

mod attempts;
mod compacted;
mod kept;
mod lifecycle;
mod sources;
mod texts;

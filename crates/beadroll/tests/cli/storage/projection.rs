mod deferred;
mod edges;
mod raced;

use std::os::unix::fs::MetadataExt as _;
use std::path::PathBuf;

use beadroll_test_support::{Machine, Sandbox, printed_id, temporary_names};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReadPath {
    Projection,
    Replay,
}

const READS: [&[&str]; 5] = [
    &["list", "--json"],
    &["list", "-a", "--json"],
    &["ready", "--json"],
    &["blocked", "--json"],
    &["export"],
];

const HISTORY: [&[&str]; 3] = [
    &["log", "--limit", "0", "--json"],
    &["info", "--json"],
    &["machines", "--json"],
];

fn projection(machine: &Machine) -> PathBuf {
    machine.store().join("projection")
}

fn texts(machine: &Machine) -> PathBuf {
    machine.store().join("projection-texts")
}

impl ReadPath {
    fn read(self, machine: &Machine, args: &[&str]) -> String {
        if self == Self::Replay {
            let _ = std::fs::remove_file(projection(machine));
        }
        let run = machine.run(args);
        assert_eq!(run.returncode(), 0, "{args:?}: {}", run.stderr);
        run.stdout
    }
}

fn answers(machine: &Machine, keys: &[String], path: ReadPath) -> Vec<String> {
    let read = |args: &[&str]| path.read(machine, args);
    let mut out: Vec<_> = READS.into_iter().map(read).collect();
    for key in keys {
        out.push(read(&["show", key, "--json"]));
        out.push(read(&["show", key]));
    }
    out.extend(HISTORY.into_iter().map(read));
    out
}

#[track_caller]
fn assert_matches_replay(machine: &Machine, keys: &[String]) {
    let kept = answers(machine, keys, ReadPath::Projection);
    assert_eq!(
        answers(machine, keys, ReadPath::Replay),
        kept,
        "{}",
        machine.name()
    );
}

fn tracker(machine: &Machine) -> Vec<String> {
    machine.bead(["init", "--prefix", "ex"]);
    let mut keys = Vec::new();
    for title in ["first", "second", "third"] {
        keys.push(machine.create(title));
    }
    let (first, second, third) = (&keys[0], &keys[1], &keys[2]);
    machine.bead(["dep", "add", second, first]);
    machine.bead([
        "update",
        third,
        "--add-label",
        "ops",
        "--title",
        "third, again",
    ]);
    machine.bead(["comments", "add", first, "a note"]);
    machine.bead(["claim", first]);
    machine.bead(["close", second, "-r", "done"]);
    keys
}

#[test]
fn bead_answers_alike_with_and_without_its_projection() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "kept-a");
    let keys = tracker(&a);
    let kept = answers(&a, &keys, ReadPath::Projection);
    assert!(projection(&a).is_file(), "a read keeps a projection");
    assert_eq!(answers(&a, &keys, ReadPath::Replay), kept);
    std::fs::write(projection(&a), b"bead projection\ndamaged").unwrap();
    assert_eq!(answers(&a, &keys, ReadPath::Projection), kept);
    let bytes = std::fs::read(projection(&a)).unwrap();
    let made = u64::from_le_bytes(bytes[24..32].try_into().unwrap()) as usize;
    let mut flipped = bytes.clone();
    flipped[96 + made + 5] ^= 0x01;
    std::fs::write(projection(&a), &flipped).unwrap();
    assert_eq!(answers(&a, &keys, ReadPath::Projection), kept);
    assert_eq!(std::fs::read(projection(&a)).unwrap(), bytes);
    let mut flipped = bytes;
    let last = flipped.len() - 1;
    flipped[last] ^= 0x01;
    std::fs::write(projection(&a), &flipped).unwrap();
    assert_eq!(answers(&a, &keys, ReadPath::Projection), kept);
    a.bead(["comments", "add", &keys[2], "after the damage"]);
    assert_matches_replay(&a, &keys);
}

#[test]
fn machines_that_sync_answer_alike_with_and_without_their_projections() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "kept-a");
    let mut keys = tracker(&a);
    a.bead(["sync"]);
    let b = crate::rust_only(&sandbox, "kept-b").synced();
    let _ = answers(&b, &keys, ReadPath::Projection);
    keys.push(b.create("from b"));
    b.bead(["sync"]);
    a.bead(["sync"]);
    a.bead(["update", &keys[3], "--title", "from a"]);
    b.bead(["update", &keys[3], "--title", "also from b"]);
    a.bead(["sync"]);
    b.bead(["sync"]);
    a.bead(["sync"]);
    for machine in [&a, &b] {
        assert_matches_replay(machine, &keys);
    }
    let (mut of_a, mut of_b) = (
        answers(&a, &keys, ReadPath::Projection),
        answers(&b, &keys, ReadPath::Projection),
    );
    of_a.truncate(of_a.len() - HISTORY.len());
    of_b.truncate(of_b.len() - HISTORY.len());
    assert_eq!(of_a, of_b);
}

#[test]
fn ownership_histories_print_alike_with_and_without_the_projection() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "kept-a");
    let b = crate::rust_only(&sandbox, "kept-b");
    let keys = tracker(&a);
    let (first, second, third) = (&keys[0], &keys[1], &keys[2]);
    a.bead(["release", first, "-r", "for now"]);
    a.bead(["claim", third]);
    a.bead(["sync"]);
    b.bead(["sync"]);
    b.bead(["takeover", third, "-r", "a looked dead"]);
    a.run(["close", third, "-r", "done"]).assert_ok();
    b.bead(["reopen", second]);
    b.bead(["claim", second]);
    b.bead(["claim", first, "--offline"]);
    b.bead(["sync"]);
    a.bead(["sync"]);
    a.bead(["claim", first]);
    crate::commands::ownership::plant_lost_claim(&a, first);
    a.bead(["update", first, "--notes", "a later text"]);
    for machine in [&a, &b] {
        assert_matches_replay(machine, &keys);
    }
    let shown = |key: &str| a.show(key);
    assert!(shown(first)["lost_claims"].truthy(), "{:?}", shown(first));
    assert!(shown(third)["stale"].truthy(), "{:?}", shown(third));
    assert!(projection(&a).is_file() && texts(&a).is_file());
    let kept = answers(&a, &keys, ReadPath::Projection);
    assert_eq!(answers(&a, &keys, ReadPath::Projection), kept);
    assert_eq!(answers(&a, &keys, ReadPath::Replay), kept);
}

fn cached_tracker(sandbox: &Sandbox) -> (Machine, Vec<String>, Vec<u8>) {
    let a = crate::rust_only(sandbox, "kept-a");
    let keys = tracker(&a);
    let _ = answers(&a, &keys, ReadPath::Projection);
    let last = std::fs::read(projection(&a)).unwrap();
    (a, keys, last)
}

#[track_caller]
fn kill_during_list(machine: &Machine, point: &str) {
    let killed = machine
        .cmd(["list", "--json"])
        .failpoints(&format!("{point}=sigkill"))
        .run();
    assert_eq!(killed.returncode(), -9, "{}", killed.stderr);
}

#[track_caller]
fn assert_one_temporary(machine: &Machine, prefix: &str) {
    let left = temporary_names(&machine.store());
    assert!(left.len() == 1 && left[0].starts_with(prefix), "{left:?}");
}

#[track_caller]
fn assert_rebuilt(machine: &Machine, keys: &[String], last: &[u8]) {
    assert_ne!(std::fs::read(projection(machine)).unwrap(), last);
    assert_eq!(temporary_names(&machine.store()), Vec::<String>::new());
    assert_matches_replay(machine, keys);
}

#[test]
fn a_bead_killed_as_it_writes_a_projection_leaves_the_last_one() {
    let sandbox = crate::sandbox();
    let (a, keys, last) = cached_tracker(&sandbox);
    a.bead(["create", "after", "--offline"]);
    kill_during_list(&a, "atomic-write:/projection");
    assert_eq!(std::fs::read(projection(&a)).unwrap(), last);
    assert_one_temporary(&a, ".projection.");
    let listed = a.run(["list", "--json"]);
    assert!(listed.stdout.contains("after"), "{}", listed.stdout);
    assert_rebuilt(&a, &keys, &last);
}

#[test]
fn a_bead_killed_as_it_starts_its_text_file_leaves_a_copy_the_next_write_back_removes() {
    let sandbox = crate::sandbox();
    let (a, keys, last) = cached_tracker(&sandbox);
    let texts_before = std::fs::read(texts(&a)).unwrap();
    std::fs::remove_file(projection(&a)).unwrap();
    kill_during_list(&a, "atomic-write:/projection-texts");
    assert_eq!(std::fs::read(texts(&a)).unwrap(), texts_before);
    assert_one_temporary(&a, ".projection-texts.");
    std::fs::write(projection(&a), &last).unwrap();
    let before = std::fs::metadata(texts(&a)).unwrap();
    a.bead(["comments", "add", &keys[0], "after the kill", "--offline"]);
    let listed = a.run(["list", "--json"]);
    assert_eq!(listed.returncode(), 0, "{}", listed.stderr);
    let after = std::fs::metadata(texts(&a)).unwrap();
    assert!(
        after.ino() == before.ino() && after.len() > before.len(),
        "the text file was started again rather than appended to"
    );
    assert_rebuilt(&a, &keys, &last);
}

#[test]
fn a_merge_appends_what_another_machines_segment_lacks() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "kept-a");
    let keys = tracker(&a);
    a.bead(["sync"]);
    let b = crate::rust_only(&sandbox, "kept-b").synced();
    b.bead(["comments", "add", &keys[0], "from b"]);
    a.bead(["sync"]);
    let theirs = a.store().join("events").join(b.id()).join("000001.jsonl");
    let before = std::fs::metadata(&theirs).unwrap();
    b.bead(["comments", "add", &keys[0], "more from b"]);
    a.bead(["sync"]);
    let after = std::fs::metadata(&theirs).unwrap();
    assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
    assert!(after.len() > before.len());
    assert_matches_replay(&a, &keys);
}

#[test]
fn bead_answers_alike_with_its_texts_cut_damaged_or_gone() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "kept-a");
    let keys = tracker(&a);
    a.bead([
        "update",
        &keys[0],
        "--description",
        "why it matters, at length",
        "--notes",
        "and what was tried",
    ]);
    let kept = answers(&a, &keys, ReadPath::Projection);
    assert!(texts(&a).is_file(), "a read keeps the texts apart");
    let good = std::fs::read(texts(&a)).unwrap();
    let mut flipped = good.clone();
    let last = flipped.len() - 1;
    flipped[last] ^= 0x01;
    let mut rebuilt = None;
    for damage in [Some(good[..good.len() / 2].to_vec()), Some(flipped), None] {
        match damage {
            Some(bytes) => std::fs::write(texts(&a), bytes).unwrap(),
            None => std::fs::remove_file(texts(&a)).unwrap(),
        }
        assert_eq!(answers(&a, &keys, ReadPath::Projection), kept);
        let now = std::fs::read(texts(&a)).unwrap();
        assert_eq!(rebuilt.get_or_insert_with(|| now.clone()), &now);
    }
    std::fs::write(texts(&a), &good[..40]).unwrap();
    a.bead(["comments", "add", &keys[0], "after the damage"]);
    assert_matches_replay(&a, &keys);
}

#[test]
fn a_bead_killed_as_it_adds_texts_leaves_the_last_projection() {
    let sandbox = crate::sandbox();
    let (a, keys, last) = cached_tracker(&sandbox);
    a.bead(["comments", "add", &keys[0], "written offline", "--offline"]);
    kill_during_list(&a, "projection.texts-appended");
    assert_eq!(std::fs::read(projection(&a)).unwrap(), last);
    let shown = a.run(["show", &keys[0], "--json"]);
    assert!(shown.stdout.contains("written offline"), "{}", shown.stdout);
    assert_matches_replay(&a, &keys);
}

#[test]
fn a_long_description_is_written_to_the_text_file_once() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "texts-once").initialized("ex");
    let first = sandbox.root().join("first.txt");
    std::fs::write(&first, "d".repeat(100_000)).unwrap();
    let path = first.to_str().unwrap();
    let created = a.bead(["create", "long", "--description-file", path]);
    let key = printed_id(created);
    a.bead(["list"]);
    let made = std::fs::metadata(texts(&a)).unwrap().len();
    assert!(
        (100_000..101_000).contains(&made),
        "{made} bytes for one 100,000-byte text"
    );
    let second = sandbox.root().join("second.txt");
    std::fs::write(&second, "e".repeat(100_000)).unwrap();
    a.bead([
        "update",
        &key,
        "--description-file",
        second.to_str().unwrap(),
    ]);
    a.bead(["show", &key]);
    let grown = std::fs::metadata(texts(&a)).unwrap().len() - made;
    assert!(
        (100_000..101_000).contains(&grown),
        "{grown} bytes added for one 100,000-byte text"
    );
    let keys = [key];
    assert_matches_replay(&a, &keys);
    let shown = a.show(&keys[0]);
    assert_eq!(
        shown["description"].as_str(),
        Some("e".repeat(100_000).as_str())
    );
}

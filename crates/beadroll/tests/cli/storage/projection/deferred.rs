use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use beadroll_test_support::{Gate, Machine, beside, exited_within};

use super::{answers, projection};
use crate::storage::projection::ReadPath;

const TAIL: u64 = 64;

fn imported(machine: &Machine, n: usize) -> Vec<String> {
    machine.bead(["init", "--prefix", "ex"]);
    let export = machine.home().join("export.jsonl");
    let lines: Vec<String> = (1..=n)
        .map(|i| {
            format!(
                "{{\"id\": \"ex-{i}\", \"title\": \"issue {i}\", \"status\": \"open\", \
                 \"priority\": 2, \"issue_type\": \"task\"}}"
            )
        })
        .collect();
    std::fs::write(&export, lines.join("\n") + "\n").unwrap();
    machine.bead(["import", export.to_str().unwrap(), "--offline"]);
    let keys = vec!["ex-1".to_owned(), "ex-2".to_owned(), format!("ex-{n}")];
    let _ = answers(machine, &keys, ReadPath::Projection);
    assert!(projection(machine).is_file(), "a read keeps a projection");
    keys
}

fn journal_bytes(machine: &Machine) -> u64 {
    fn walk(dir: &Path) -> u64 {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return 0;
        };
        (entries.flatten())
            .map(|entry| {
                let path = entry.path();
                match entry.metadata() {
                    Ok(meta) if meta.is_dir() => walk(&path),
                    Ok(meta) => meta.len(),
                    Err(_) => 0,
                }
            })
            .sum()
    }
    walk(&machine.store().join("events"))
}

const SEGMENTS: usize = 24;

fn comment(machine: &Machine, key: &str, text: &str) {
    machine.bead(["comments", "add", key, text, "--offline"]);
}

const LIMIT: Duration = Duration::from_secs(30);

fn comment_within(machine: &Machine, key: &str, text: &str) -> Result<(), String> {
    let mut child = (machine
        .cmd(["comments", "add", key, text, "--offline"])
        .command())
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
    if exited_within(&mut child, LIMIT).is_none() {
        child.kill().unwrap();
        let stuck = child.wait_with_output().unwrap();
        return Err(format!(
            "still waiting after {LIMIT:?}: {}",
            String::from_utf8_lossy(&stuck.stderr)
        ));
    }
    let done = child.wait_with_output().unwrap();
    match done.status.success() {
        true => Ok(()),
        false => Err(String::from_utf8_lossy(&done.stderr).into_owned()),
    }
}

#[test]
fn writes_in_a_row_leave_the_projection_until_the_records_after_it_are_many() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "deferred-row");
    let keys = imported(&a, 300);
    let mut stored = std::fs::read(projection(&a)).unwrap();
    let mut made = journal_bytes(&a);
    let (mut left, mut kept) = (0, 0);
    for n in 0..16 {
        let before = journal_bytes(&a);
        comment(&a, &keys[0], &format!("note {n}"));
        let now = std::fs::read(projection(&a)).unwrap();
        if (before - made) * TAIL > stored.len() as u64 {
            assert_ne!(now, stored, "write {n}: the records before it are many");
            (stored, made, kept) = (now, before, kept + 1);
        } else {
            assert_eq!(now, stored, "write {n}: the records before it are few");
            left += 1;
        }
    }
    assert!(left >= 8 && kept >= 2, "{left} left, {kept} written back");
    assert!(
        journal_bytes(&a) > made,
        "records after the stored projection"
    );
    let read = answers(&a, &keys, ReadPath::Projection);
    assert_ne!(
        std::fs::read(projection(&a)).unwrap(),
        stored,
        "the read wrote it back"
    );
    assert_eq!(answers(&a, &keys, ReadPath::Replay), read);
    let shown = a.run(["show", &keys[0], "--json"]);
    assert!(shown.stdout.contains("note 15"), "{}", shown.stdout);
}

#[test]
fn a_write_killed_between_its_steps_leaves_the_projection_it_found() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "deferred-killed");
    let keys = imported(&a, 300);
    for long in [false, true] {
        for failpoints in [
            "projection.read=sigkill",
            "journal.before-read=sigkill",
            "append.mid=torn-sigkill",
        ] {
            comment(&a, &keys[0], "left to the next read");
            if long {
                let _ = answers(&a, &keys, ReadPath::Projection);
                let (written, made) = (std::fs::read(projection(&a)).unwrap(), journal_bytes(&a));
                while (journal_bytes(&a) - made) * TAIL * 4 <= written.len() as u64 * 3 {
                    comment(&a, &keys[0], "one more");
                }
                assert_eq!(std::fs::read(projection(&a)).unwrap(), written);
                assert!(
                    (journal_bytes(&a) - made) * TAIL <= written.len() as u64,
                    "the killed write would write it back"
                );
            }
            let stored = std::fs::read(projection(&a)).unwrap();
            let killed = (a.cmd(["comments", "add", &keys[1], "killed-mid-write", "--offline"]))
                .env("BEAD_FAILPOINTS", failpoints)
                .run();
            assert_eq!(killed.returncode(), -9, "{failpoints}: {}", killed.stderr);
            assert_eq!(
                std::fs::read(projection(&a)).unwrap(),
                stored,
                "{failpoints}, long {long}"
            );
            assert_eq!(
                answers(&a, &keys, ReadPath::Projection),
                answers(&a, &keys, ReadPath::Replay),
                "{failpoints}, long {long}"
            );
        }
    }
    comment(&a, &keys[0], "after the torn line");
    let _ = answers(&a, &keys, ReadPath::Projection);
    let (stored, made) = (std::fs::read(projection(&a)).unwrap(), journal_bytes(&a));
    while (journal_bytes(&a) - made) * TAIL <= stored.len() as u64 {
        comment(&a, &keys[0], "one more");
    }
    let segments = journal_bytes(&a);
    let killed = (a.cmd(["comments", "add", &keys[1], "killed-mid-write", "--offline"]))
        .env("BEAD_FAILPOINTS", "atomic-write:/projection=sigkill")
        .run();
    assert_eq!(killed.returncode(), -9, "{}", killed.stderr);
    assert_eq!(std::fs::read(projection(&a)).unwrap(), stored);
    assert_eq!(journal_bytes(&a), segments, "killed before its own record");
    comment(&a, &keys[1], "after the kills");
    let read = answers(&a, &keys, ReadPath::Projection);
    assert_eq!(answers(&a, &keys, ReadPath::Replay), read);
    let shown = a.run(["show", &keys[1], "--json"]);
    assert!(shown.stdout.contains("after the kills"), "{}", shown.stdout);
    assert!(
        !shown.stdout.contains("killed-mid-write"),
        "{}",
        shown.stdout
    );
}

#[test]
fn writes_while_a_read_writes_the_projection_back_are_taken_in_by_the_next_read() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "deferred-race");
    let keys = imported(&a, 300);
    comment(&a, &keys[0], "before the read");
    let stored = std::fs::read(projection(&a)).unwrap();
    let gate = Gate::new(&sandbox, "deferred-race");
    let failpoints = format!("atomic-write:/projection={}", gate.action());
    let (read, met) = beside(
        || {
            (a.cmd(["list", "--json"]))
                .env("BEAD_FAILPOINTS", &failpoints)
                .run()
        },
        |finished| {
            gate.meet(finished, || {
                comment_within(&a, &keys[1], "while the read waits").unwrap();
                comment_within(&a, &keys[2], "this one too").unwrap();
                std::fs::read(projection(&a)).unwrap()
            })
        },
    );
    let during = met.unwrap_or_else(|| panic!("the read wrote nothing back: {}", read.stderr));
    assert_eq!(read.returncode(), 0, "{}", read.stderr);
    assert!(read.stdout.contains("ex-1"), "{}", read.stdout);
    assert_eq!(during, stored, "the writes left the stored projection");
    let written = std::fs::read(projection(&a)).unwrap();
    assert_ne!(written, stored, "the read's, made before the writes");
    let answered = answers(&a, &keys, ReadPath::Projection);
    assert_ne!(std::fs::read(projection(&a)).unwrap(), written);
    assert_eq!(answers(&a, &keys, ReadPath::Replay), answered);
    for (key, text) in [
        (&keys[1], "while the read waits"),
        (&keys[2], "this one too"),
    ] {
        let shown = a.run(["show", key, "--json"]);
        assert!(shown.stdout.contains(text), "{}", shown.stdout);
    }
}

#[test]
fn a_merge_extends_the_projection_only_while_concurrent_with_writes_left_after_it() {
    for written_back in [false, true] {
        let sandbox = crate::sandbox();
        let mut a = crate::rust_only(&sandbox, "a");
        let b = crate::rust_only(&sandbox, "b");
        let keys = imported(&a, 300);
        a.extra.insert("BEAD_ROTATE_BYTES".into(), "1".into());
        for n in 0..SEGMENTS {
            comment(&a, &keys[0], &format!("a's segment {n}"));
        }
        a.extra.clear();
        a.bead(["sync"]);
        b.bead(["sync"]);
        comment(&b, &keys[0], "b's first");
        b.bead(["sync"]);
        a.bead(["sync"]);
        let _ = answers(&b, &keys, ReadPath::Projection);
        let stored = std::fs::read(projection(&b)).unwrap();
        for n in 0..3 {
            comment(&b, &keys[1], &format!("b's note {n}"));
        }
        let left = std::fs::read(projection(&b)).unwrap() == stored;
        assert!(left, "b's notes written back");
        comment(&a, &keys[1], "a's note");
        a.bead(["update", &keys[2], "--title", "a's title", "--offline"]);
        a.bead(["sync"]);
        if written_back {
            let _ = answers(&b, &keys, ReadPath::Projection);
            let written = std::fs::read(projection(&b)).unwrap() != stored;
            assert!(written, "b's notes left by a read");
        }
        let synced = (b.cmd(["sync"]))
            .env(
                "BEAD_FAILPOINTS",
                format!("journal.before-read@nth({SEGMENTS})=exit(97)"),
            )
            .run();
        let code = if written_back { 97 } else { 0 };
        assert_eq!(
            synced.returncode(),
            code,
            "written back {written_back}: {}",
            synced.stderr
        );
        let read = answers(&b, &keys, ReadPath::Projection);
        assert_eq!(
            answers(&b, &keys, ReadPath::Replay),
            read,
            "written back {written_back}"
        );
        let shown = b.run(["show", &keys[1], "--json"]);
        for note in ["a's note", "b's note 2"] {
            assert!(shown.stdout.contains(note), "{}", shown.stdout);
        }
    }
}

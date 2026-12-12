use std::path::{Path, PathBuf};
use std::time::Duration;

use beadroll_core::json::{self, Value};
use beadroll_store::{Workspace, memo_path};
use beadroll_sync::unpublished_count;
use beadroll_test_support::{Machine, Sandbox};

use crate::memo::MemoChange;
use crate::support::{sandbox, workspace};

pub(crate) const HOUR: Duration = Duration::from_secs(3600);

fn journal(dir: &Path) -> (Vec<(String, usize)>, Vec<String>) {
    let (mut segments, mut attempts) = (Vec::new(), Vec::new());
    for machine in std::fs::read_dir(dir.join("events")).expect("events") {
        let machine = machine.expect("a journal").path();
        let name = machine
            .file_name()
            .and_then(|n| n.to_str())
            .expect("a name");
        for file in std::fs::read_dir(&machine).expect("a journal") {
            let file = file.expect("a file").path();
            let leaf = file.file_name().and_then(|n| n.to_str()).expect("a name");
            if leaf.ends_with(".jsonl") {
                let lines = std::fs::read(&file).expect("a segment");
                let lines = lines.iter().filter(|b| **b == b'\n').count();
                segments.push((format!("events/{name}/{leaf}"), lines));
            } else if leaf == "claims" {
                for attempt in std::fs::read_dir(&file).expect("claims") {
                    let attempt = attempt.expect("an attempt").path();
                    let leaf = attempt
                        .file_name()
                        .and_then(|n| n.to_str())
                        .expect("a name");
                    attempts.push(format!("events/{name}/claims/{leaf}"));
                }
            }
        }
    }
    (segments, attempts)
}

fn counted_slowly(ws: &Workspace) -> Option<String> {
    ws.endpoint(None).ok().flatten()?;
    let text = std::fs::read(ws.dir.join("meta.json")).unwrap_or_default();
    let meta = match json::parse(&text) {
        Ok(parsed) => parsed.value,
        Err(_) => Value::Object(Box::default()),
    };
    let published = match meta.get("published") {
        Some(Value::Object(published)) => Some(published),
        _ if meta.get("last_sync").is_some_and(Value::truthy) => return None,
        _ => None,
    };
    let known = |name: &str| -> i64 {
        match published.and_then(|published| published.get(name)) {
            Some(Value::Int(n)) => n.to_string().parse().expect("a count"),
            Some(other) => panic!("a count that is not a number: {other:?}"),
            None => 0,
        }
    };
    let (segments, attempts) = journal(&ws.dir);
    let behind: i64 = (segments.iter())
        .map(|(name, lines)| (*lines as i64 - known(name)).max(0))
        .sum();
    let unpublished = attempts
        .iter()
        .filter(|name| published.is_none_or(|published| !published.contains_key(*name)))
        .count();
    Some((behind + unpublished as i64).to_string())
}

fn counted(ws: &Workspace) -> Option<String> {
    unpublished_count(ws)
        .expect("a count")
        .map(|n| n.to_string())
}

pub(crate) fn counts(a: &Machine, sandbox: &Sandbox, when: &str) -> Option<String> {
    let ws = workspace(a, sandbox.origin(), &[]);
    let counted = counted(&ws);
    assert_eq!(counted, counted_slowly(&ws), "{when}");
    counted
}

fn check_memos(a: &Machine, sandbox: &Sandbox, changes: &[MemoChange], expected: &str) {
    for &change in changes {
        change.apply(&workspace(a, sandbox.origin(), &[]));
        let found = counts(a, sandbox, &format!("{change:?}"));
        assert_eq!(found.as_deref(), Some(expected), "{change:?}");
    }
}

fn one_issue(sandbox: &Sandbox) -> (Machine, String) {
    let a = Machine::new(sandbox, "a").initialized("ex");
    let key = a.create("x");
    (a, key)
}

#[test]
fn the_count_is_the_slow_count_on_every_path_and_whatever_the_memo_holds() {
    let sandbox = sandbox();
    let origin = sandbox.origin();
    let (a, key) = one_issue(&sandbox);
    assert_eq!(counts(&a, &sandbox, "published"), Some("0".into()));

    a.bead(["comments", "add", &key, "one", "--offline"]);
    assert_eq!(counts(&a, &sandbox, "a local write"), Some("1".into()));
    a.bead(["comments", "add", &key, "two", "--offline"]);
    assert_eq!(counts(&a, &sandbox, "two local writes"), Some("2".into()));

    for text in ["three", "four"] {
        a.cmd(["comments", "add", &key, text, "--offline"])
            .env("BEAD_ROTATE_BYTES", "1")
            .run()
            .assert_ok();
    }
    let rotated = counts(&a, &sandbox, "a rotated journal").expect("a count");
    assert_eq!(rotated, "4");
    let claim = a.run(["claim", &key, "--offline"]);
    assert_eq!(claim.returncode(), 0, "{}", claim.stderr);
    let claimed = counts(&a, &sandbox, "a claim offline").expect("a count");
    assert!(
        claimed.parse::<i64>().unwrap() > 4,
        "its attempt file counts"
    );

    assert!(memo_path(&workspace(&a, origin, &[])).exists());
    check_memos(
        &a,
        &sandbox,
        &[
            MemoChange::Older(HOUR),
            MemoChange::Corrupt,
            MemoChange::Remove,
        ],
        &claimed,
    );

    a.bead(["sync"]);
    assert_eq!(counts(&a, &sandbox, "a sync"), Some("0".into()));
    check_memos(
        &a,
        &sandbox,
        &[
            MemoChange::Newer(HOUR),
            MemoChange::CorruptAttempt,
            MemoChange::Older(HOUR),
            MemoChange::Remove,
        ],
        "0",
    );
    a.bead(["sync"]);
    MemoChange::Newer(HOUR).apply(&workspace(&a, origin, &[]));
    a.bead(["comments", "add", &key, "five", "--offline"]);
    assert_eq!(counts(&a, &sandbox, "a write after it"), Some("1".into()));

    let away = away_from(origin);
    std::fs::rename(origin, &away).expect("the remote goes");
    let failed = a.run(["sync"]);
    assert_ne!(failed.returncode(), 0, "the remote is gone");
    a.bead(["comments", "add", &key, "six", "--offline"]);
    assert_eq!(counts(&a, &sandbox, "a failed sync"), Some("2".into()));
    std::fs::rename(&away, origin).expect("the remote is back");
    a.bead(["sync"]);
    assert_eq!(counts(&a, &sandbox, "synced again"), Some("0".into()));

    let meta = a.store().join("meta.json");
    let original = std::fs::read_to_string(&meta).expect("meta.json");
    let Value::Object(mut kept) = json::parse(original.as_bytes()).expect("json").value else {
        panic!("an object");
    };
    kept.shift_remove("published");
    kept.shift_remove("last_sync");
    let never = json::write(&Value::Object(kept.clone()), json::Format::INDENTED).expect("json");
    std::fs::write(&meta, never).expect("meta.json");
    let all = counts(&a, &sandbox, "never published").expect("a count");
    let (segments, attempts) = journal(&workspace(&a, origin, &[]).dir);
    let lines: usize = segments.iter().map(|(_, lines)| lines).sum();
    assert_eq!(all, (lines + attempts.len()).to_string());
    kept.insert("last_sync".into(), Value::from("2026-10-16T00:00:00Z"));
    let lost = json::write(&Value::Object(kept), json::Format::INDENTED).expect("json");
    std::fs::write(&meta, lost).expect("meta.json");
    assert_eq!(counts(&a, &sandbox, "synced, counts lost"), None);
}

#[test]
fn a_vouched_segment_is_not_read_by_the_count() {
    let sandbox = sandbox();
    let origin = sandbox.origin();
    let (a, key) = one_issue(&sandbox);
    a.bead(["comments", "add", &key, "one", "--offline"]);
    a.bead(["sync"]);
    assert_eq!(counts(&a, &sandbox, "synced"), Some("0".into()));

    let ws = workspace(&a, origin, &[]);
    let memo = memo_path(&ws);
    let text = std::fs::read_to_string(&memo).expect("a memo");
    let (head, tail) = text.split_once(".jsonl\0").expect("a segment in the memo");
    let (fields, rest) = tail.split_once('\n').expect("a record");
    let mut fields: Vec<String> = fields.split(' ').map(str::to_owned).collect();
    let lines: usize = fields[5].parse().expect("the lines remembered");
    fields[5] = (lines + 5).to_string();
    let believed = format!("{head}.jsonl\0{}\n{rest}", fields.join(" "));
    std::fs::write(&memo, believed).expect("a memo");
    MemoChange::Newer(HOUR).apply(&ws);

    let ws = workspace(&a, origin, &[]);
    let counted = counted(&ws);
    assert_eq!(counted, Some("5".into()), "the memo is believed");
}

pub(crate) fn away_from(origin: &Path) -> PathBuf {
    let mut name = origin.file_name().expect("a name").to_os_string();
    name.push(".away");
    origin.with_file_name(name)
}

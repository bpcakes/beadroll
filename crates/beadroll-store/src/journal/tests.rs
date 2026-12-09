use super::*;

use beadroll_core::json::Object;
use beadroll_test_support::events::{Event, id};

#[test]
fn events_encode_alike_given_by_value_or_by_reference() {
    let events: Vec<Value> = (1..=3)
        .map(|n| {
            let mut event = Object::new();
            event.insert("v".into(), Value::from(1));
            event.insert("op".into(), Value::from("comment"));
            event.insert("text".into(), Value::from(format!("line {n}: \u{e9}\n")));
            Value::from(event)
        })
        .collect();
    let by_reference = encode_events(&events).unwrap();
    assert_eq!(by_reference.iter().filter(|b| **b == b'\n').count(), 3);
    assert_eq!(encode_events(events).unwrap(), by_reference);
}

#[test]
fn a_segment_is_whole_by_its_last_byte() {
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str, data: &[u8]| {
        let path = dir.path().join(name);
        std::fs::write(&path, data).unwrap();
        path
    };
    assert!(ends_whole(&file("empty", b"")).unwrap());
    assert!(ends_whole(&file("whole", b"{}\n{}\n")).unwrap());
    assert!(!ends_whole(&file("torn", b"{}\n{\"v\"")).unwrap());
    assert!(!ends_whole(&file("unended", b"{}")).unwrap());
    let folder = dir.path().join("000001.jsonl");
    std::fs::create_dir(&folder).unwrap();
    assert!(!ends_whole(&folder).unwrap(), "left to the whole read");
    let missing = dir.path().join("missing");
    let read = std::fs::read(&missing).unwrap_err();
    assert_eq!(
        ends_whole(&missing).unwrap_err(),
        Error::Io(IoError::at(&read, &missing))
    );
}

fn pending_workspace(home: &Path) -> Workspace {
    let settings = Arc::new(crate::Settings::at_home(home, None));
    let ws = Workspace::new(
        settings,
        "store",
        None,
        None,
        crate::Configuration::default(),
    )
    .unwrap();
    std::fs::create_dir_all(pending_dir(&ws)).unwrap();
    ws
}

#[test]
fn a_locked_read_skips_an_unreadable_pending_attempt_and_a_sweep_reports_it() {
    let home = tempfile::tempdir().unwrap();
    let ws = pending_workspace(home.path());
    let pending = pending_dir(&ws);
    let unreadable = pending.join(format!("{}.json", id(1)));
    let receipt = unreadable.with_extension("command");
    std::fs::create_dir(&unreadable).unwrap();
    std::fs::write(&receipt, b"{}").unwrap();
    let read_error = std::fs::read(&unreadable).unwrap_err();

    let valid = [Event::new(&id(2), "claim").json()];
    let (path, _) = pending_paths(&ws, &valid).unwrap();
    std::fs::write(path, encode_events(&valid).unwrap()).unwrap();

    let lock = ws.lock().unwrap();
    assert_eq!(load_pending(&ws).unwrap(), [valid]);
    assert_eq!(
        sweep_pending(&lock).unwrap_err(),
        Error::Io(IoError::at(&read_error, &unreadable))
    );
    assert!(unreadable.is_dir());
    assert_eq!(std::fs::read(receipt).unwrap(), b"{}");
}

#[test]
fn load_pending_stays_read_only_and_sweep_removes_receipt_before_junk_attempt() {
    let home = tempfile::tempdir().unwrap();
    let ws = pending_workspace(home.path());
    let junk = pending_dir(&ws).join("01900000-0000-7000-8000-0000000000aa.json");
    let receipt = junk.with_extension("command");
    std::fs::write(&junk, b"{").unwrap();
    std::fs::create_dir(&receipt).unwrap();
    let lock = ws.lock().unwrap();
    assert!(load_pending(&ws).unwrap().is_empty());
    assert!(junk.exists() && receipt.is_dir());
    let error = sweep_pending(&lock).unwrap_err();
    assert_eq!(error.code(), beadroll_core::code::Code::Io);
    assert!(
        junk.exists(),
        "junk attempt must remain if removing its receipt failed"
    );
    std::fs::remove_dir(&receipt).unwrap();
    std::fs::write(&receipt, b"{}").unwrap();
    assert!(sweep_pending(&lock).unwrap().is_empty());
    assert!(!junk.exists() && !receipt.exists());
}

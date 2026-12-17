use super::*;

use beadroll_core::json::Object;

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

fn segment_bytes(n: usize) -> Vec<u8> {
    use beadroll_test_support::events::{Event, ordered_id};
    let event = Event::new(&ordered_id(n), "init")
        .replica("1234abcd")
        .json();
    let mut data = encode_events([event]).unwrap();
    let len = match n {
        11 => 16,
        21 => 512 * 1024 + 1,
        _ => 32 * 1024,
    };
    data.resize(data.len().max(len), b' ');
    data.push(b'\n');
    match n {
        2 => data.extend_from_slice(b"bad\n{}\ninvalid\n"),
        3 | 5 => {
            let depth = if n == 3 {
                json::MAX_DEPTH - 1
            } else {
                json::MAX_DEPTH
            };
            let id = ordered_id(100 + n);
            let nest = format!("{}0{}", "[".repeat(depth), "]".repeat(depth));
            let line = format!(r#"{{"id":"{id}","data":{nest}}}"#);
            data.extend_from_slice(line.as_bytes());
            data.push(b'\n');
        }
        6 | 7 => {
            let depth = if n == 6 {
                json::MAX_DEPTH - 1
            } else {
                json::MAX_DEPTH
            };
            let id = ordered_id(200 + n);
            let nest = format!("{}0{}", "{\"a\":".repeat(depth), "}".repeat(depth));
            let line = format!(r#"{{"id":"{id}","data":{nest}}}"#);
            data.extend_from_slice(line.as_bytes());
            data.push(b'\n');
        }
        13 => data.extend_from_slice(b"{"),
        14 => data.extend_from_slice(b"{}\n"),
        _ => {}
    }
    data
}

fn segment_fixture(prepare_workers: usize) -> (tempfile::TempDir, Workspace, Vec<PathBuf>) {
    let home = tempfile::tempdir().unwrap();
    let mut settings = crate::Settings::at_home(home.path(), None);
    settings.prepare_workers = prepare_workers;
    let ws = crate::testing::workspace(settings, "store");
    let dir = ws.events_dir.join("1234abcd");
    std::fs::create_dir_all(&dir).unwrap();
    let files = (0..35)
        .map(|n| {
            let path = dir.join(format!("{n:06}.jsonl"));
            std::fs::write(&path, segment_bytes(n)).unwrap();
            path
        })
        .collect();
    (home, ws, files)
}

fn serial(journal: &mut Journal, files: &[PathBuf]) {
    for path in files {
        let data = std::fs::read(path).unwrap();
        journal.add_segment(&data, "1234abcd", &path.display().to_string());
    }
}

fn same_records(expected: &mut Journal, actual: &mut Journal) {
    let a = expected.settled_view();
    let b = actual.settled_view();
    assert!(a.records().eq(b.records()));
    assert!(a.events().iter().eq(b.events().iter()));
    assert!(a.order().iter().eq(b.order().iter()));
    assert_eq!(a.invalid(), b.invalid());
    assert_eq!(a.quarantined(), b.quarantined());
}

#[test]
fn listed_segments_preserve_records_problems_and_file_keys_across_windows() {
    let (_home, ws, files) = segment_fixture(3);
    let mut actual = Journal::new();
    let mut expected = actual.clone();
    let meta = load_listed_into(
        &ws,
        &files,
        ContentSums::Compute,
        AttemptReads::Strict,
        &mut actual,
    )
    .unwrap();
    let stats = window::last_run_stats();
    assert_eq!(stats.workers_started, 3);
    assert!(stats.prepared_installs >= 25, "{stats:?}");
    assert!(!meta.whole);
    assert!(actual.settled().is_some());
    assert_eq!(meta.segments.len(), files.len());
    for (entry, path) in meta.segments.iter().zip(&files) {
        let (bytes, key) = read_keyed(path).unwrap();
        assert_eq!(*entry, (key, Some(content_sum(&bytes))));
    }
    serial(&mut expected, &files);
    same_records(&mut expected, &mut actual);

    let (_serial_home, serial_ws, serial_files) = segment_fixture(0);
    let mut direct = Journal::new();
    let mut serial_expected = direct.clone();
    load_listed_into(
        &serial_ws,
        &serial_files,
        ContentSums::Skip,
        AttemptReads::Strict,
        &mut direct,
    )
    .unwrap();
    assert_eq!(window::last_run_stats(), window::RunStats::default());
    serial(&mut serial_expected, &serial_files);
    same_records(&mut serial_expected, &mut direct);
}

#[test]
fn unreadable_segment_leaves_exactly_the_successful_prefix_in_the_journal() {
    let (_home, ws, files) = segment_fixture(3);
    for stop in [0, 1, 7, 10, 31, 34] {
        let mut listed = files.clone();
        let missing = ws.events_dir.join("1234abcd/absent.jsonl");
        listed[stop] = missing.clone();
        let mut actual = Journal::new();
        let mut expected = actual.clone();
        let error = load_listed_into(
            &ws,
            &listed,
            ContentSums::Skip,
            AttemptReads::Strict,
            &mut actual,
        )
        .err()
        .unwrap();
        assert!(error.to_string().contains(&missing.display().to_string()));
        if stop >= 10 {
            let stats = window::last_run_stats();
            assert_eq!(stats.workers_started, 3);
            assert!(stats.prepared_installs > 0, "{stats:?}");
        }
        serial(&mut expected, &files[..stop]);
        assert_eq!(actual.settled().is_some(), expected.settled().is_some());
        same_records(&mut expected, &mut actual);
    }
}

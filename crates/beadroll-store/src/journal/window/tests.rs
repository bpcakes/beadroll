use std::sync::atomic::{AtomicUsize, Ordering};

use beadroll_core::json;
use beadroll_test_support::events::{Event, ordered_id};

use super::*;

type Window<'a> = super::Window<'a, ()>;
type Worker = super::Worker<()>;
const WINDOW: usize = WORKERS * 2;

fn eligible_segment(index: usize) -> Vec<u8> {
    let event = Event::new(&ordered_id(index), "init").json();
    let mut data = crate::journal::encode_events([event]).unwrap();
    data.resize(MIN_BYTES, b' ');
    data.push(b'\n');
    data
}

fn nested_objects(depth: usize) -> String {
    format!("{}0{}", "{\"a\":".repeat(depth), "}".repeat(depth))
}

fn same_journal(actual: &mut Journal, expected: &mut Journal) {
    let a = actual.settled_view();
    let b = expected.settled_view();
    assert!(a.records().eq(b.records()));
    assert!(a.order().iter().eq(b.order().iter()));
    assert_eq!(a.invalid(), b.invalid());
    assert_eq!(a.quarantined(), b.quarantined());
}

#[test]
fn disconnected_workers_replay_the_original_bytes_in_input_order() {
    let mut actual = Journal::new();
    let mut expected = actual.clone();
    let (input, jobs) = mpsc::channel();
    let (results, output) = mpsc::channel();
    drop(jobs);
    drop(results);
    let stopped = Worker {
        input,
        output,
        task: thread::spawn(|| ()),
    };
    let mut reader = actual.segment_reader();
    let active = Worker::start(reader.parser()).unwrap();
    let mut window = Window {
        reader,
        max_workers: 2,
        pool: Pool::Active {
            workers: vec![stopped, active],
            next: 0,
        },
        pending: VecDeque::new(),
        sums: Vec::new(),
        prepared_installs: 0,
    };
    for i in 0..11 {
        let origin = format!("segment {i}");
        let data = eligible_segment(i);
        expected.add_segment(&data, "a", &origin);
        window.push(data, "a".into(), origin);
        assert!(window.pending.len() < WINDOW);
    }
    window.install();
    assert_eq!(window.prepared_installs, 5);
    drop(window);
    same_journal(&mut actual, &mut expected);
}

#[test]
fn worker_exiting_after_accepting_jobs_falls_back_in_input_order() {
    let mut actual = Journal::new();
    let mut expected = actual.clone();
    let mut reader = actual.segment_reader();
    let dying_parser = reader.parser();
    let (input, jobs) = mpsc::channel::<Arc<Vec<u8>>>();
    let (results, output) = mpsc::channel::<Option<(PreparedSegment, ())>>();
    let task = thread::spawn(move || {
        if let Ok(first) = jobs.recv() {
            let _ = results.send(dying_parser.parse(first).map(|parsed| (parsed, ())));
        }
        // Accept a second submission so its slot is populated, then exit without replying.
        let _ = jobs.recv();
    });
    let dying = Worker {
        input,
        output,
        task,
    };
    let healthy = Worker::start(reader.parser()).unwrap();
    let mut window = Window {
        reader,
        max_workers: 2,
        pool: Pool::Active {
            workers: vec![dying, healthy],
            next: 0,
        },
        pending: VecDeque::new(),
        sums: Vec::new(),
        prepared_installs: 0,
    };
    for i in 0..10 {
        let origin = format!("segment {i}");
        let replica = if i % 3 == 0 { "b" } else { "a" };
        let data = eligible_segment(i);
        expected.add_segment(&data, replica, &origin);
        window.push(data, replica.into(), origin);
        assert!(window.pending.len() < WINDOW);
    }
    window.install();
    // One reply from the dying worker plus five from the healthy worker.
    assert_eq!(window.prepared_installs, 6);
    drop(window);
    same_journal(&mut actual, &mut expected);
}

#[test]
fn mismatched_worker_reply_falls_back_to_queued_segment_bytes() {
    let mut actual = Journal::new();
    let mut expected = actual.clone();
    let mut reader = actual.segment_reader();
    let parser = reader.parser();
    let (input, jobs) = mpsc::channel::<Arc<Vec<u8>>>();
    let (results, output) = mpsc::channel::<Option<(PreparedSegment, ContentSum)>>();
    let task = thread::spawn(move || {
        let first = jobs.recv().unwrap();
        let second = jobs.recv().unwrap();
        for bytes in [second, first] {
            let sum = content_sum(&bytes);
            let _ = results.send(parser.parse(bytes).map(|p| (p, sum)));
        }
    });
    let swapped = super::Worker {
        input,
        output,
        task,
    };
    let mut window = super::Window {
        reader,
        max_workers: 1,
        pool: Pool::Active {
            workers: vec![swapped],
            next: 0,
        },
        pending: VecDeque::new(),
        sums: Vec::new(),
        prepared_installs: 0,
    };
    for (i, replica) in [(0, "a"), (1, "b")] {
        let origin = format!("segment {i}");
        let data = eligible_segment(i);
        expected.add_segment(&data, replica, &origin);
        window.push(data, replica.into(), origin);
    }
    window.install();
    assert_eq!(window.prepared_installs, 0);
    assert_eq!(
        window.sums,
        [0, 1].map(|i| content_sum(&eligible_segment(i)))
    );
    drop(window);
    same_journal(&mut actual, &mut expected);
}

#[test]
fn zero_worker_startup_flushes_pending_segments_and_stays_serial() {
    let mut actual = Journal::new();
    let mut expected = actual.clone();
    let mut window = Window::new(&mut actual, MIN_FILES, WORKERS).unwrap();

    let first = eligible_segment(0);
    expected.add_segment(&first, "a", "first");
    window.push_with(first, "a".into(), "first".into(), |_| None);
    assert!(matches!(window.pool, Pool::Waiting));
    assert_eq!(window.pending.len(), 1);

    let short = crate::journal::encode_events([Event::new(&ordered_id(1), "init").json()]).unwrap();
    expected.add_segment(&short, "a", "short");
    window.push_with(short, "a".into(), "short".into(), |_| None);
    assert!(matches!(window.pool, Pool::Waiting));
    assert_eq!(window.pending.len(), 2);

    let second = eligible_segment(2);
    expected.add_segment(&second, "a", "second");
    window.push_with(second, "a".into(), "second".into(), |_| None);
    assert!(matches!(window.pool, Pool::Serial));
    assert!(window.pending.is_empty());

    let third = eligible_segment(3);
    expected.add_segment(&third, "a", "third");
    window.push_with(third, "a".into(), "third".into(), |_| None);
    assert!(matches!(window.pool, Pool::Serial));
    assert!(window.pending.is_empty());
    assert_eq!(window.prepared_installs, 0);
    drop(window);
    same_journal(&mut actual, &mut expected);
}

#[test]
fn dropping_window_disconnects_output_so_workers_stop_after_current_job() {
    let mut journal = Journal::new();
    let mut reader = journal.segment_reader();
    let parser = reader.parser();
    let (input0, jobs0) = mpsc::channel::<Arc<Vec<u8>>>();
    let (results0, output0) = mpsc::channel::<Option<(PreparedSegment, ())>>();
    let (input1, jobs1) = mpsc::channel::<Arc<Vec<u8>>>();
    let (_results1, output1) = mpsc::channel::<Option<(PreparedSegment, ())>>();
    let (entered_tx, entered_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let parsed_count = Arc::new(AtomicUsize::new(0));
    let count_in_worker = Arc::clone(&parsed_count);
    let task0 = thread::spawn(move || {
        for bytes in jobs0 {
            let n = count_in_worker.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
            }
            if results0
                .send(parser.parse(bytes).map(|parsed| (parsed, ())))
                .is_err()
            {
                break;
            }
        }
    });
    // Worker 1 has no queued jobs; Drop must disconnect worker 0's output and
    // worker 1's input before joining worker 0, so worker 1 releases worker 0
    // strictly after worker 0's output channel is closed.
    let task1 = thread::spawn(move || {
        for _ in jobs1 {}
        let _ = release_tx.send(());
    });
    for i in 0..3 {
        input0.send(Arc::new(eligible_segment(i))).unwrap();
    }
    let window = Window {
        reader,
        max_workers: 2,
        pool: Pool::Active {
            workers: vec![
                Worker {
                    input: input0,
                    output: output0,
                    task: task0,
                },
                Worker {
                    input: input1,
                    output: output1,
                    task: task1,
                },
            ],
            next: 0,
        },
        pending: VecDeque::new(),
        sums: Vec::new(),
        prepared_installs: 0,
    };
    entered_rx.recv().unwrap();
    drop(window);
    assert_eq!(parsed_count.load(Ordering::SeqCst), 1);
}

#[test]
fn worker_prepares_deep_nested_objects_at_depth_limit_and_declines_deeper() {
    let mut actual = Journal::new();
    let mut expected = actual.clone();
    let mut window = Window::new(&mut actual, MIN_FILES, WORKERS).unwrap();

    let mut segments = Vec::new();
    for (idx, depth) in [
        (0, None),
        (1, Some(json::MAX_DEPTH - 1)),
        (2, Some(json::MAX_DEPTH)),
        (3, None),
    ] {
        let mut data = eligible_segment(idx);
        if let Some(depth) = depth {
            let id = ordered_id(200 + idx);
            let line = format!(r#"{{"id":"{id}","data":{}}}"#, nested_objects(depth));
            data.extend_from_slice(line.as_bytes());
            data.push(b'\n');
        }
        segments.push((format!("segment {idx}"), data));
    }
    for (origin, data) in segments {
        expected.add_segment(&data, "a", &origin);
        window.push(data, "a".into(), origin);
    }
    window.install();
    assert!(matches!(window.pool, Pool::Active { .. }));
    // Three valid eligible segments (including MAX_DEPTH - 1 nested objects) prepare on workers;
    // the MAX_DEPTH segment is declined and installed via the serial fallback.
    assert_eq!(window.prepared_installs, 3);
    drop(window);
    same_journal(&mut actual, &mut expected);
}

#[test]
fn isolated_eligible_files_start_no_workers() {
    let mut journal = Journal::new();
    let mut window = Window::new(&mut journal, MIN_FILES, WORKERS).unwrap();
    for n in 0..2 * WINDOW {
        let size = if n % WINDOW == 0 { MIN_BYTES } else { 12 };
        window.push(vec![b' '; size], "a".into(), "empty".into());
        assert!(matches!(window.pool, Pool::Waiting));
        assert!(window.pending.len() < WINDOW);
    }
    window.install();
    assert!(window.pending.is_empty());
    assert_eq!(window.prepared_installs, 0);
}

#[test]
fn short_histories_zero_workers_and_unusual_segment_sizes_start_no_workers() {
    let mut journal = Journal::new();
    assert!(Window::new(&mut journal, MIN_FILES - 1, WORKERS).is_none());
    assert!(Window::new(&mut journal, MIN_FILES, 0).is_none());
    for bytes in [32 * 1024 - 1, 512 * 1024 + 1] {
        let mut window = Window::new(&mut journal, MIN_FILES, WORKERS).unwrap();
        window.push(vec![b' '; bytes], "a".into(), "empty".into());
        assert!(matches!(window.pool, Pool::Waiting));
        assert!(window.pending.is_empty());
    }
}

#[test]
fn checked_segments_keep_their_own_checksums_in_input_order() {
    let mut chunks = vec![
        eligible_segment(1),
        Vec::new(),
        eligible_segment(2),
        b"bad\n".to_vec(),
    ];
    let mut invalid = eligible_segment(3);
    invalid.extend_from_slice(b"broken\n");
    chunks.push(invalid);
    chunks.push(vec![b' '; MAX_BYTES + 1]);
    chunks.extend((4..=13).map(eligible_segment));
    assert_eq!(chunks.len(), MIN_CHECKSUM_FILES);

    let empty = Journal::new();
    let mut expected = empty.clone();
    for (i, data) in chunks.iter().enumerate() {
        expected.add_segment(data, "a", &i.to_string());
    }
    let checks: Vec<_> = chunks.iter().map(|bytes| content_sum(bytes)).collect();
    for workers in [0, 1, WORKERS, CHECKSUM_WORKERS, usize::MAX] {
        let files = chunks.iter().enumerate().map(|(i, data)| {
            Ok(Segment {
                bytes: data.clone(),
                replica: "a".into(),
                origin: i.to_string(),
            })
        });
        let mut actual = empty.clone();
        let held = read::<ContentSum>(&mut actual, workers, files).unwrap();
        assert_eq!(held, checks);
        let stats = last_run_stats();
        assert!(stats.workers_started <= workers.min(CHECKSUM_WORKERS));
        if workers > 0 {
            assert!(stats.prepared_installs >= 4);
        }
        same_journal(&mut actual, &mut expected);
    }
}

#[test]
fn short_windows_and_small_cpu_budgets_leave_checksums_on_the_reader() {
    for spare in [0, 1, 2, 3, 4, 5, usize::MAX] {
        assert!(!delegate(MIN_CHECKSUM_FILES - 1, spare));
        assert_eq!(delegate(MIN_CHECKSUM_FILES, spare), spare >= 4);
        assert_eq!(delegate(usize::MAX, spare), spare >= 4);
    }
}

#[test]
fn a_failed_worker_launch_keeps_the_checksum_prefix_in_order() {
    let mut journal = Journal::new();
    let mut queued =
        super::Window::<ContentSum>::new(&mut journal, MIN_CHECKSUM_FILES, CHECKSUM_WORKERS)
            .unwrap();
    let mut expected = Vec::new();
    for i in 0..MIN_CHECKSUM_FILES {
        let data = eligible_segment(i);
        expected.push(content_sum(&data));
        queued.push_with(data, "a".into(), i.to_string(), |_| None);
    }
    queued.install();
    assert_eq!(queued.sums, expected);
    assert_eq!(queued.prepared_installs, 0);
}

use super::*;
use crate::{Settings, testing::workspace};

fn settings(home: &std::path::Path, spare: usize, spec: Option<&str>) -> Workspace {
    let mut settings = Settings::at_home(home, spec);
    settings.prepare_workers = spare;
    workspace(settings, "store")
}

#[test]
fn the_budget_keeps_small_lists_and_single_cpu_reads_serial() {
    assert_eq!(helpers(MIN_FILES - 1, usize::MAX), 0);
    assert_eq!(helpers(usize::MAX, 0), 0);
    assert_eq!(helpers(MIN_FILES, 1), 1);
    assert_eq!(helpers(MANY_FILES - 1, usize::MAX), 3);
    assert_eq!(helpers(MANY_FILES, 2), 2);
    assert_eq!(helpers(MANY_FILES, usize::MAX), MAX_READERS);
    assert_eq!(helpers(usize::MAX, usize::MAX), MAX_READERS);
}

#[test]
fn orders_bytes_and_errors_by_input_and_restarts_at_the_first_oversized_file() {
    let home = tempfile::tempdir().unwrap();
    let mut names = Vec::new();
    for i in 0..13u8 {
        let path = home.path().join(i.to_string());
        std::fs::write(&path, [i]).unwrap();
        names.push(path);
    }
    let mut files: Vec<_> = names
        .iter()
        .cycle()
        .take(MIN_FILES + CHUNK * 19 + 3)
        .cloned()
        .collect();
    let big = home.path().join("big");
    std::fs::write(&big, vec![42; LIMIT as usize + 1]).unwrap();
    let link = home.path().join("link");
    std::os::unix::fs::symlink(&names[4], &link).unwrap();
    let absent = home.path().join("absent");
    let at = MIN_FILES + 3;
    let snapshot = |files: &[PathBuf], spare| {
        let ws = settings(home.path(), spare, None);
        let mut out = Vec::new();
        visit(&ws, files, |path, bytes| {
            out.push((path.to_owned(), bytes.map_err(|e| e.kind())));
            Ok(())
        })
        .unwrap();
        out
    };
    for target in [&names[4], &big, &link, &absent] {
        assert_eq!(read_ahead(target, LIMIT).is_some(), target == &names[4]);
        files[at] = target.clone();
        let expected = snapshot(&files, 0);
        assert_eq!(last_run_stats(), RunStats::default());
        assert_eq!(expected.len(), files.len());
        if target == &big {
            assert_eq!(expected[at].1.as_ref().unwrap().0.len(), LIMIT as usize + 1);
        } else if target == &absent {
            assert_eq!(expected[at].1, Err(io::ErrorKind::NotFound));
        } else {
            assert_eq!(expected[at].1.as_ref().unwrap().0, [4]);
        }
        let expected_prepared = if target == &names[4] { files.len() } else { at };
        for n in 1..=3 {
            assert_eq!(snapshot(&files, n), expected);
            assert_eq!(
                last_run_stats(),
                RunStats {
                    passes: 1,
                    first_workers: n,
                    second_workers: 0,
                    spawned_workers: n,
                    prepared_installs: expected_prepared,
                }
            );
        }
    }
}

#[test]
fn stops_consuming_on_the_first_error_and_preserves_injected_read_order() {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("claim");
    std::fs::write(&file, b"ok").unwrap();
    let files = vec![file; MANY_FILES + CHUNK * 21];
    for spec in [None, Some("journal.read-attempt@nth(34)=errno(EIO)")] {
        let ws = settings(home.path(), MAX_READERS, spec);
        let mut seen = 0;
        let result = visit(&ws, &files, |_, bytes| {
            seen += 1;
            if seen == 34 {
                assert_eq!(bytes.is_err(), spec.is_some());
                Err(Error::Validation("stopped".into()))
            } else {
                assert_eq!(bytes.unwrap().0, b"ok");
                Ok(())
            }
        });
        assert_eq!(seen, 34);
        assert!(matches!(result, Err(Error::Validation(_))));
        if spec.is_some() {
            assert_eq!(ws.settings.failpoints.hits("journal.read-attempt"), 34);
            assert_eq!(last_run_stats(), RunStats::default());
        } else {
            assert_eq!(
                last_run_stats(),
                RunStats {
                    passes: 1,
                    first_workers: 3,
                    second_workers: 0,
                    spawned_workers: 3,
                    prepared_installs: 34,
                }
            );
        }
    }
}

#[test]
fn extra_readers_require_a_complete_sample_spending_over_four_fifths_of_time_waiting() {
    let next = |done, waiting, installing, limit| {
        Progress {
            done,
            waiting,
            installing,
        }
        .next(limit)
    };
    assert_eq!(next(SAMPLE - 1, 200, 1, MAX_READERS), 0);
    for cap in 4..=MAX_READERS {
        assert_eq!(next(SAMPLE, 0, 0, cap), 3);
        assert_eq!(next(SAMPLE, 399, 100, cap), 3);
        assert_eq!(next(SAMPLE, 400, 100, cap), 3);
        assert_eq!(next(SAMPLE, 401, 100, cap), cap);
    }
}

#[test]
fn the_sample_ignores_backward_clock_steps() {
    let mut sample = Progress::default();
    sample.observe(0, 3, 5);
    sample.observe(5, 4, 10);
    sample.observe(10, 11, 9);
    sample.observe(-4, -2, 7);
    assert_eq!(sample.waiting, 5);
    assert_eq!(sample.installing, 11);
}

#[test]
fn a_short_block_in_either_phase_restarts_at_the_exact_path() {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("claim");
    std::fs::write(&file, b"ok").unwrap();
    let absent = home.path().join("absent");
    let ws = settings(home.path(), MAX_READERS, None);
    for missing in [SAMPLE - 1, SAMPLE, SAMPLE + 2 * CHUNK + 1] {
        let mut files = vec![file.clone(); MANY_FILES];
        files[missing] = absent.clone();
        let mut seen = 0;
        let result = visit(&ws, &files, |path, bytes| {
            if seen == missing {
                assert_eq!(path, &absent);
                assert_eq!(bytes.unwrap_err().kind(), io::ErrorKind::NotFound);
            } else {
                assert_eq!(path, &file);
                assert_eq!(bytes.unwrap().0, b"ok");
            }
            seen += 1;
            if seen == missing + 3 {
                return Err(Error::Validation("complete".into()));
            }
            Ok(())
        });
        assert!(matches!(result, Err(Error::Validation(_))));
        assert_eq!(seen, missing + 3);
        let stats = last_run_stats();
        if missing < SAMPLE {
            assert_eq!(stats.passes, 1);
            assert_eq!(stats.first_workers, 3);
            assert_eq!(stats.second_workers, 0);
        } else {
            assert_eq!(stats.passes, 2);
            assert_eq!(stats.first_workers, 3);
            assert!(stats.second_workers == 3 || stats.second_workers == MAX_READERS);
        }
        assert_eq!(stats.prepared_installs, missing);
    }
}

#[test]
fn partial_worker_startup_joins_started_helpers_and_falls_back_serially() {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("claim");
    std::fs::write(&file, b"ok").unwrap();

    let small = vec![file.clone(); MIN_FILES + 5];
    let ws = settings(home.path(), 3, None);
    let mut seen = 0;
    visit_with(
        &ws,
        &small,
        SpawnLimit::AtMost(1),
        || 0,
        |path, bytes| {
            assert_eq!(path, &file);
            assert_eq!(bytes.unwrap().0, b"ok");
            seen += 1;
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(seen, small.len());
    assert_eq!(
        last_run_stats(),
        RunStats {
            passes: 0,
            first_workers: 0,
            second_workers: 0,
            spawned_workers: 1,
            prepared_installs: 0,
        }
    );

    // Phase 1 completes with 3 workers, then phase 2 fails to spawn all 8 and falls back serially.
    let large = vec![file.clone(); MANY_FILES];
    let ws = settings(home.path(), MAX_READERS, None);
    let mut step = 0usize;
    let mut seen = 0;
    visit_with(
        &ws,
        &large,
        SpawnLimit::AtMost(3),
        || {
            let t = match step % 3 {
                0 => 0,
                1 => 500,
                _ => 600,
            };
            step += 1;
            t
        },
        |path, bytes| {
            assert_eq!(path, &file);
            assert_eq!(bytes.unwrap().0, b"ok");
            seen += 1;
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(seen, large.len());
    assert_eq!(
        last_run_stats(),
        RunStats {
            passes: 1,
            first_workers: 3,
            second_workers: 0,
            spawned_workers: 6,
            prepared_installs: SAMPLE,
        }
    );
}

#[test]
fn second_pass_scales_reader_count_from_observed_wait_share() {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("claim");
    std::fs::write(&file, b"ok").unwrap();
    let files = vec![file.clone(); MANY_FILES];
    let ws = settings(home.path(), MAX_READERS, None);

    for (ready_ns, end_ns, expected_second) in [(500, 600, MAX_READERS), (400, 500, 3)] {
        let mut step = 0usize;
        let mut seen = 0;
        visit_with(
            &ws,
            &files,
            SpawnLimit::Unlimited,
            || {
                let t = match step % 3 {
                    0 => 0,
                    1 => ready_ns,
                    _ => end_ns,
                };
                step += 1;
                t
            },
            |path, bytes| {
                assert_eq!(path, &file);
                assert_eq!(bytes.unwrap().0, b"ok");
                seen += 1;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(seen, files.len());
        assert_eq!(
            last_run_stats(),
            RunStats {
                passes: 2,
                first_workers: 3,
                second_workers: expected_second,
                spawned_workers: 3 + expected_second,
                prepared_installs: files.len(),
            }
        );
    }
}

#[test]
fn read_ahead_accepts_files_at_the_limit_and_declines_non_regular_entries() {
    let home = tempfile::tempdir().unwrap();
    let exact = home.path().join("exact");
    std::fs::write(&exact, vec![7u8; LIMIT as usize]).unwrap();
    let expected = crate::fs::read_keyed(&exact).unwrap();
    assert_eq!(read_ahead(&exact, LIMIT), Some(expected));

    let over = home.path().join("over");
    std::fs::write(&over, vec![7u8; LIMIT as usize + 1]).unwrap();
    assert_eq!(read_ahead(&over, LIMIT), None);

    let dir = home.path().join("dir");
    std::fs::create_dir(&dir).unwrap();
    assert_eq!(read_ahead(&dir, LIMIT), None);

    let fifo = home.path().join("fifo");
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap();
    assert!(status.success(), "mkfifo failed for {}", fifo.display());
    assert_eq!(read_ahead(&fifo, LIMIT), None);
}

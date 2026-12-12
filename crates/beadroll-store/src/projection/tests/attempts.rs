use std::time::{Duration, Instant};

use super::*;

#[test]
fn an_allocation_failure_reading_an_accepted_attempt_fails_the_view() {
    let home = tempfile::tempdir().unwrap();
    let ws = failing(
        home.path(),
        Some("this build"),
        Some("journal.read-attempt=errno(ENOMEM)"),
    );
    begun(&ws);
    let mut data = Object::new();
    data.insert("mode".into(), Value::from("online"));
    let claim = [event(5, &[4], "claim", 2, data)];
    let path = crate::validated_attempt_path(&ws, &claim)
        .unwrap()
        .into_path();
    write_attempt_file(&ws, &path, &claim).unwrap();

    let errno = rustix::io::Errno::NOMEM.raw_os_error();
    let expected = beadroll_git::IoError::at(&std::io::Error::from_raw_os_error(errno), &path);
    assert_eq!(
        view(&ws).unwrap_err(),
        crate::ViewError::Store(crate::Error::Io(expected))
    );
    assert_eq!(ws.settings.failpoints.hits("journal.read-attempt"), 1);
    let state = view(&ws).unwrap();
    assert_eq!(
        state
            .issue_named(&id(2))
            .unwrap()
            .claim()
            .unwrap()
            .id
            .to_string(),
        id(5)
    );
}

#[test]
fn attempts_are_listed_afresh_once_the_segments_are_read() {
    for stored in [true, false] {
        let home = tempfile::tempdir().unwrap();
        let ws = store(home.path(), Some("this build"));
        begun(&ws);
        if stored {
            assert!(replays(&ws));
        }
        let claims = ws.events_dir.join(HERE).join("claims");
        std::fs::create_dir_all(&claims).unwrap();
        let before = crate::claim_files(&ws).unwrap().to_vec();
        assert!(before.is_empty());
        let mut data = Object::new();
        data.insert("mode".into(), Value::from("online"));
        data.insert("generation".into(), Value::from(1));
        let claim = event(5, &[4], "claim", 2, data);
        write_attempt_file(&ws, &claims.join(format!("{}.json", id(5))), &[claim]).unwrap();
        append_events(
            &ws,
            writer_id(HERE),
            &[title(6, &[5], 2, "after the claim")],
        )
        .unwrap();
        ws.claims.borrow_mut().seed_same_tick(&claims, before);
        let read = projection(&ws).unwrap().into_state();
        assert!(
            read.pending().is_empty(),
            "stored {stored}: {:?}",
            read.pending()
        );
        assert!(
            answers(&read).contains("after the claim"),
            "stored {stored}"
        );
        assert!(replays(&ws));
    }
}

#[test]
fn a_record_read_from_the_segments_finds_the_attempt_it_builds_on() {
    for stored in [true, false] {
        let home = tempfile::tempdir().unwrap();
        let ws = store(home.path(), Some("this build"));
        begun(&ws);
        if stored {
            assert!(replays(&ws));
        }
        append_events(&ws, writer_id(HERE), &[title(5, &[4], 2, "grown")]).unwrap();
        let claims = ws.events_dir.join(HERE).join("claims");
        std::fs::create_dir_all(&claims).unwrap();
        let gate = home.path().join("gate");
        let with = |suffix: &str| home.path().join(format!("gate{suffix}"));
        let spec = format!("journal.before-read=pause-until({})", gate.display());
        let read = std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let ws = failing(home.path(), Some("this build"), Some(&spec));
                let read = projection(&ws).unwrap().into_state();
                let reads = ws.settings.failpoints.hits("journal.before-read");
                (read.pending().is_empty(), answers(&read), reads)
            });
            let started = Instant::now();
            while !with(".ready").exists() && !reader.is_finished() {
                assert!(started.elapsed() < Duration::from_secs(60), "never paused");
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(
                with(".ready").exists(),
                "stored {stored}: never read a segment"
            );
            let mut data = Object::new();
            data.insert("mode".into(), Value::from("online"));
            data.insert("generation".into(), Value::from(1));
            let claim = event(6, &[5], "claim", 2, data);
            write_attempt_file(&ws, &claims.join(format!("{}.json", id(6))), &[claim]).unwrap();
            append_events(
                &ws,
                writer_id(HERE),
                &[title(7, &[6], 2, "after the claim")],
            )
            .unwrap();
            std::fs::write(with(".go"), b"").unwrap();
            reader.join().unwrap()
        });
        let (settled, answers, reads) = read;
        assert!(settled, "stored {stored}: {answers}");
        assert!(answers.contains("after the claim"), "stored {stored}");
        assert_eq!(reads, 1, "stored {stored}: segments read");
        assert!(replays(&ws));
    }
}

fn settle(ws: &Workspace) {
    let later = std::time::SystemTime::now() + Duration::from_secs(60);
    crate::testing::set_modified(&projection_path(ws), later);
}

#[test]
fn a_waiting_projection_reads_changed_records_only_during_replay() {
    for kind in [JournalOrder::Sequenced, JournalOrder::Attempt] {
        let home = tempfile::tempdir().unwrap();
        let ws = store(home.path(), Some("this build"));
        begun(&ws);
        append_events(&ws, writer_id(HERE), &[title(6, &[4, 99], 2, "waiting")]).unwrap();
        assert!(!projection(&ws).unwrap().extendable());
        settle(&ws);

        let reader = failing(
            home.path(),
            Some("this build"),
            Some("journal.before-read@always=sleep(0);journal.read-attempt@always=sleep(0)"),
        );
        let reads = |point| reader.settings.failpoints.hits(point);
        assert!(!projection(&reader).unwrap().extendable());
        assert_eq!(reads("journal.before-read"), 0);
        assert_eq!(reads("journal.read-attempt"), 0);

        let next = [title(7, &[6], 3, "also waiting")];
        match kind {
            JournalOrder::Sequenced => append_events(&ws, writer_id(HERE), &next).unwrap(),
            JournalOrder::Attempt => {
                write_attempt_file(
                    &ws,
                    crate::validated_attempt_path(&ws, &next).unwrap().path(),
                    &next,
                )
                .unwrap();
            }
        }
        let projected = projection(&reader).unwrap();
        let replayed = replay(load_journal(&ws).unwrap()).unwrap();
        assert!(
            replayed
                .pending()
                .contains(&EventId::parse(&id(7)).unwrap())
        );
        assert_eq!(projected.state().pending(), replayed.pending());
        assert_eq!(reads("journal.before-read"), 1, "{kind:?}");
        assert_eq!(
            reads("journal.read-attempt"),
            u64::from(kind == JournalOrder::Attempt)
        );
    }
}

#[test]
fn a_waiting_projection_only_verifies_the_file_of_its_own_tick() {
    for kind in [JournalOrder::Sequenced, JournalOrder::Attempt] {
        let home = tempfile::tempdir().unwrap();
        let ws = store(home.path(), Some("this build"));
        begun(&ws);
        let waiting = [title(6, &[4, 99], 2, "waiting")];
        let path = match kind {
            JournalOrder::Sequenced => {
                let path = ws.events_dir.join(HERE).join("000002.jsonl");
                std::fs::write(&path, crate::journal::encode_events(&waiting).unwrap()).unwrap();
                path
            }
            JournalOrder::Attempt => {
                let path = crate::validated_attempt_path(&ws, &waiting)
                    .unwrap()
                    .into_path();
                write_attempt_file(&ws, &path, &waiting).unwrap();
                path
            }
        };
        let tick = std::time::SystemTime::now() + Duration::from_secs(60);
        crate::testing::set_modified(&path, tick);
        assert!(!projection(&ws).unwrap().extendable());
        crate::testing::set_modified(&projection_path(&ws), tick);

        let reader = failing(
            home.path(),
            Some("this build"),
            Some("journal.before-read@always=sleep(0);journal.read-attempt@always=sleep(0)"),
        );
        let state = view(&reader).unwrap();
        assert!(state.pending().contains(&EventId::parse(&id(6)).unwrap()));
        assert_eq!(
            reader.settings.failpoints.hits("journal.before-read"),
            u64::from(kind == JournalOrder::Sequenced)
        );
        assert_eq!(reader.settings.failpoints.hits("journal.read-attempt"), 0);
    }
}

#[test]
fn a_changed_attempt_replays_without_reading_the_saved_index() {
    for replacement in [None, Some("replaced")] {
        let home = tempfile::tempdir().unwrap();
        let ws = store(home.path(), Some("this build"));
        begun(&ws);
        let event = [title(5, &[4], 2, "initial")];
        let path = crate::validated_attempt_path(&ws, &event)
            .unwrap()
            .into_path();
        write_attempt_file(&ws, &path, &event).unwrap();
        assert!(projection(&ws).unwrap().extendable());
        settle(&ws);
        let reader = failing(
            home.path(),
            Some("this build"),
            Some("projection.read-index@always=sleep(0);journal.before-read@always=sleep(0)"),
        );
        assert!(answers(projection(&reader).unwrap().state()).contains("initial"));
        let reads = |point| reader.settings.failpoints.hits(point);
        assert_eq!(reads("projection.read-index"), 1);
        assert_eq!(reads("journal.before-read"), 0);

        match replacement {
            Some(text) => write_attempt_file(&ws, &path, &[title(5, &[4], 2, text)]).unwrap(),
            None => std::fs::remove_file(&path).unwrap(),
        }
        let answer = answers(projection(&reader).unwrap().state());
        assert!(!answer.contains("initial"));
        if let Some(text) = replacement {
            assert!(answer.contains(text));
        }
        assert_eq!(reads("projection.read-index"), 1);
        assert_eq!(reads("journal.before-read"), 1);
    }
}

#[test]
fn a_waiting_projection_replays_on_an_attempt_checksum_mismatch() {
    let home = tempfile::tempdir().unwrap();
    let ws = store(home.path(), Some("this build"));
    begun(&ws);
    let waiting = [title(6, &[4, 99], 2, "waiting")];
    let path = crate::validated_attempt_path(&ws, &waiting)
        .unwrap()
        .into_path();
    write_attempt_file(&ws, &path, &waiting).unwrap();
    let tick = std::time::SystemTime::now() + Duration::from_secs(60);
    crate::testing::set_modified(&path, tick);
    let mut cached = projection(&ws).unwrap();
    assert!(!cached.extendable());
    let mut made = file::read(&projection_path(&ws)).unwrap().made;
    let attempt = made
        .files
        .iter_mut()
        .find(|f| f.kind == JournalOrder::Attempt)
        .unwrap();
    assert_eq!(FileKey::of(&path), Some(attempt.key));
    let mut corrupted = attempt.sum.unwrap().into_bytes();
    corrupted[0] ^= 1;
    attempt.sum = Some(ContentSum::from_bytes(corrupted));
    super::super::save(&ws, made, &mut cached);
    crate::testing::set_modified(&projection_path(&ws), tick);

    let reader = failing(
        home.path(),
        Some("this build"),
        Some("projection.read-index@always=sleep(0);journal.read-attempt@always=sleep(0)"),
    );
    assert!(
        view(&reader)
            .unwrap()
            .pending()
            .contains(&EventId::parse(&id(6)).unwrap())
    );
    assert_eq!(reader.settings.failpoints.hits("journal.read-attempt"), 1);
    assert_eq!(reader.settings.failpoints.hits("projection.read-index"), 0);
}

#[test]
fn an_attempt_is_stat_ed_once_a_locked_phase_and_again_once_bead_writes_it() {
    let home = tempfile::tempdir().unwrap();
    let ws = store(home.path(), Some("this build"));
    begun(&ws);
    let path = ws
        .events_dir
        .join(HERE)
        .join("claims")
        .join(format!("{}.json", id(5)));
    write_attempt_file(&ws, &path, &[title(5, &[4], 2, "before")]).unwrap();
    assert!(replays(&ws));
    assert_eq!(ws.claims.borrow().identities(), 0, "kept outside the lock");
    let guard = ws.lock().unwrap();
    assert!(replays(&ws));
    assert_eq!(ws.claims.borrow().identities(), 1);
    settle(&ws);
    write_attempt_file(&ws, &path, &[title(5, &[4], 2, "AFTER!")]).unwrap();
    assert_eq!(ws.claims.borrow().identities(), 0, "forgotten by the write");
    let state = projection(&ws).unwrap().into_state();
    assert!(answers(&state).contains("AFTER!"));
    assert!(replays(&ws));
    drop(guard);
    assert_eq!(
        ws.claims.borrow().identities(),
        0,
        "forgotten with the lock"
    );
}

#[test]
fn a_settled_attempt_keeps_its_sum_when_the_projection_catches_up() {
    let home = tempfile::tempdir().unwrap();
    let ws = store(home.path(), Some("this build"));
    begun(&ws);
    let attempt = [title(5, &[4], 2, "attempted")];
    let path = crate::validated_attempt_path(&ws, &attempt)
        .unwrap()
        .into_path();
    write_attempt_file(&ws, &path, &attempt).unwrap();
    assert!(projection(&ws).unwrap().extendable());
    let summed = Some(content_sum(&std::fs::read(&path).unwrap()));
    let kept_sum = || {
        let made = file::read(&projection_path(&ws)).unwrap().made;
        let attempts: Vec<&Held> = (made.files.iter())
            .filter(|held| held.kind == JournalOrder::Attempt)
            .collect();
        assert_eq!(attempts.len(), 1, "{attempts:?}");
        attempts[0].sum
    };
    assert_eq!(kept_sum(), summed);
    settle(&ws);

    append_events(&ws, writer_id(HERE), &[title(6, &[5], 3, "appended")]).unwrap();
    let reader = failing(
        home.path(),
        Some("this build"),
        Some("journal.read-attempt@always=sleep(0)"),
    );
    let replays = || reader.settings.failpoints.hits("journal.read-attempt");
    assert!(answers(&view(&reader).unwrap()).contains("appended"));
    assert_eq!(replays(), 0, "caught up without reading the attempt");
    assert_eq!(kept_sum(), summed);

    unsettle(&ws);
    assert!(answers(&view(&reader).unwrap()).contains("appended"));
    assert_eq!(replays(), 0, "of its own tick, read against its sum");
    assert_eq!(kept_sum(), summed);
}

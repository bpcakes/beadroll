use std::time::{Duration, SystemTime};

use beadroll_test_support::Gate;

use super::*;

fn write_attempt(ws: &Workspace, events: &[Value]) -> PathBuf {
    let path = crate::validated_attempt_path(ws, events)
        .unwrap()
        .into_path();
    write_attempt_file(ws, &path, events).unwrap();
    path
}

fn claim_then_update(ws: &Workspace, n: u128) {
    let mut data = Object::new();
    data.insert("mode".into(), Value::from("online"));
    data.insert("generation".into(), Value::from(1));
    let claim = event(n, &[n - 1], "claim", 2, data);
    write_attempt_file(ws, &claimed(ws, n), &[claim]).unwrap();
    append_events(
        ws,
        writer_id(HERE),
        &[title(n + 1, &[n], 2, "after the claim")],
    )
    .unwrap();
}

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
    let path = write_attempt(&ws, &claim);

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
        let (_home, ws) = populated_store();
        if stored {
            assert!(replays(&ws));
        }
        let claims = claims(&ws);
        std::fs::create_dir_all(&claims).unwrap();
        let before = crate::claim_files(&ws).unwrap().to_vec();
        assert!(before.is_empty());
        claim_then_update(&ws, 5);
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
        let (home, ws) = populated_store();
        if stored {
            assert!(replays(&ws));
        }
        append_events(&ws, writer_id(HERE), &[title(5, &[4], 2, "grown")]).unwrap();
        std::fs::create_dir_all(claims(&ws)).unwrap();
        let gate = Gate::from_path(home.path().join("gate"));
        let spec = gate.at("journal.before-read");
        let read = std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let ws = failing(home.path(), Some("this build"), Some(&spec));
                let read = projection(&ws).unwrap().into_state();
                let reads = ws.settings.failpoints.hits("journal.before-read");
                (read.pending().is_empty(), answers(&read), reads)
            });
            let met = gate.meet_for(Duration::from_secs(60), &|| reader.is_finished(), || {
                claim_then_update(&ws, 6);
            });
            assert!(met.is_some(), "stored {stored}: never read a segment");
            reader.join().unwrap()
        });
        let (settled, answers, reads) = read;
        assert!(settled, "stored {stored}: {answers}");
        assert!(answers.contains("after the claim"), "stored {stored}");
        assert_eq!(reads, 1, "stored {stored}: segments read");
        assert!(replays(&ws));
    }
}

fn counting_reader(home: &Path) -> Workspace {
    failing(
        home,
        Some("this build"),
        Some("journal.before-read@always=sleep(0);journal.read-attempt@always=sleep(0)"),
    )
}

fn future_tick() -> SystemTime {
    SystemTime::now() + Duration::from_secs(60)
}

fn settle(ws: &Workspace) {
    crate::testing::set_modified(&projection_path(ws), future_tick());
}

#[test]
fn a_waiting_projection_reads_changed_records_only_during_replay() {
    for kind in [JournalOrder::Sequenced, JournalOrder::Attempt] {
        let (home, ws) = populated_store();
        append_events(&ws, writer_id(HERE), &[title(6, &[4, 99], 2, "waiting")]).unwrap();
        assert!(!projection(&ws).unwrap().extendable());
        settle(&ws);

        let reader = counting_reader(home.path());
        let reads = |point| reader.settings.failpoints.hits(point);
        assert!(!projection(&reader).unwrap().extendable());
        assert_eq!(reads("journal.before-read"), 0);
        assert_eq!(reads("journal.read-attempt"), 0);

        let next = [title(7, &[6], 3, "also waiting")];
        match kind {
            JournalOrder::Sequenced => append_events(&ws, writer_id(HERE), &next).unwrap(),
            JournalOrder::Attempt => {
                write_attempt(&ws, &next);
            }
        }
        let projected = projection(&reader).unwrap();
        let replayed = replay(load_journal(&ws).unwrap()).unwrap();
        assert!(replayed.pending().contains(&uid(7)));
        assert_eq!(projected.state().pending(), replayed.pending());
        assert_eq!(reads("journal.before-read"), 1, "{kind:?}");
        assert_eq!(
            reads("journal.read-attempt"),
            u64::from(kind == JournalOrder::Attempt)
        );
    }
}

fn waiting_file(ws: &Workspace, kind: JournalOrder) -> (PathBuf, SystemTime) {
    let waiting = [title(6, &[4, 99], 2, "waiting")];
    let path = match kind {
        JournalOrder::Sequenced => {
            let path = ws.events_dir.join(HERE).join("000002.jsonl");
            std::fs::write(&path, crate::journal::encode_events(&waiting).unwrap()).unwrap();
            path
        }
        JournalOrder::Attempt => write_attempt(ws, &waiting),
    };
    let tick = future_tick();
    crate::testing::set_modified(&path, tick);
    (path, tick)
}

#[test]
fn a_waiting_projection_only_verifies_the_file_of_its_own_tick() {
    for kind in [JournalOrder::Sequenced, JournalOrder::Attempt] {
        let (home, ws) = populated_store();
        let (_, tick) = waiting_file(&ws, kind);
        assert!(!projection(&ws).unwrap().extendable());
        crate::testing::set_modified(&projection_path(&ws), tick);

        let reader = counting_reader(home.path());
        let state = view(&reader).unwrap();
        assert!(state.pending().contains(&uid(6)));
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
        let (home, ws) = populated_store();
        let event = [title(5, &[4], 2, "initial")];
        let path = write_attempt(&ws, &event);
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
    let (home, ws) = populated_store();
    let (path, tick) = waiting_file(&ws, JournalOrder::Attempt);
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
    assert!(view(&reader).unwrap().pending().contains(&uid(6)));
    assert_eq!(reader.settings.failpoints.hits("journal.read-attempt"), 1);
    assert_eq!(reader.settings.failpoints.hits("projection.read-index"), 0);
}

#[test]
fn an_attempt_is_stat_ed_once_a_locked_phase_and_again_once_bead_writes_it() {
    let (_home, ws) = populated_store();
    let path = title_attempt(&ws);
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
    let (home, ws) = populated_store();
    let attempt = [title(5, &[4], 2, "attempted")];
    let path = write_attempt(&ws, &attempt);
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

#[test]
fn an_attempt_of_the_projections_own_tick_is_read_against_its_sum() {
    let (_home, ws) = fresh_store();
    let path = title_attempt(&ws);
    let bytes = std::fs::read(&path).unwrap();
    let now = kept(&ws, &path, FileKey::of(&path), JournalOrder::Attempt, None).unwrap();
    let was = |sum| Held { sum, ..now.clone() };
    let summed = was(Some(content_sum(&bytes)));
    assert_eq!(resummed(&ws, &path, &summed, &now), Some(summed.clone()));
    assert_eq!(
        resummed(&ws, &path, &was(Some(ContentSum::ZERO)), &now),
        None
    );
    assert_eq!(resummed(&ws, &path, &was(None), &now), None);
    let listed = Held {
        key: now.key.up_to(now.key.len() + 1),
        ..now.clone()
    };
    assert_eq!(resummed(&ws, &path, &summed, &listed), None);
    let changed = String::from_utf8(bytes)
        .unwrap()
        .replace("before", "AFTER!");
    std::fs::write(&path, &changed).unwrap();
    assert_eq!(resummed(&ws, &path, &summed, &now), None);
    let now = kept(&ws, &path, FileKey::of(&path), JournalOrder::Attempt, None).unwrap();
    let after = was(Some(content_sum(changed.as_bytes())));
    assert_eq!(
        resummed(&ws, &path, &after, &now),
        Some(Held {
            sum: after.sum,
            ..now
        }),
        "the file it is now, against the sum of its bytes now"
    );
}

#[test]
fn an_attempt_rewritten_in_place_invalidates_the_projection() {
    let (_home, ws) = populated_store();
    let path = title_attempt(&ws);
    assert!(replays(&ws));
    unsettle(&ws);
    let data = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, data.replace("before", "AFTER!")).unwrap();
    assert!(replays(&ws));
    let state = view(&ws).unwrap();
    assert!(answers(&state).contains("AFTER!"));
    std::fs::remove_file(&path).unwrap();
    assert!(replays(&ws));
}

#[test]
fn a_new_lock_phase_lists_attempts_afresh() {
    let (_home, ws) = fresh_store();
    title_attempt(&ws);
    let guard = ws.lock().unwrap();
    let first = crate::claim_files(&ws).unwrap();
    assert!(std::sync::Arc::ptr_eq(
        &first,
        &crate::claim_files(&ws).unwrap()
    ));
    drop(guard);
    let _guard = ws.lock().unwrap();
    let again = crate::claim_files(&ws).unwrap();
    assert_eq!(first, again);
    assert!(!std::sync::Arc::ptr_eq(&first, &again));
}

#[test]
fn leaving_a_lock_guard_ends_the_cache_phase_on_error_and_unwind() {
    let (_home, ws) = fresh_store();
    let mut before = None;
    let mut fail = || -> Result<(), &'static str> {
        let _guard = ws.lock().unwrap();
        assert!(ws.holding());
        before = Some(crate::claim_files(&ws).unwrap());
        Err("caller failed")
    };
    let error = fail();
    assert_eq!(error, Err("caller failed"));
    assert!(!ws.holding());
    let probe = std::fs::File::options()
        .read(true)
        .write(true)
        .open(ws.dir.join("lock"))
        .unwrap();
    probe.try_lock().expect("released after error");
    probe.unlock().unwrap();
    let after = crate::claim_files(&ws).unwrap();
    assert!(!Arc::ptr_eq(before.as_ref().unwrap(), &after));

    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = ws.lock().unwrap();
        before = Some(crate::claim_files(&ws).unwrap());
        panic!("caller unwinds");
    }));
    assert!(panic.is_err());
    assert!(!ws.holding());
    probe.try_lock().expect("released after unwind");
    probe.unlock().unwrap();
    let _guard = ws.lock().unwrap();
    assert!(!Arc::ptr_eq(
        before.as_ref().unwrap(),
        &crate::claim_files(&ws).unwrap()
    ));
}

#[test]
fn an_attempt_written_here_is_listed_whatever_the_times_say() {
    let (_home, ws) = fresh_store();
    let claims = claims(&ws);
    title_attempt(&ws);
    let _guard = ws.lock().unwrap();
    let listed = crate::claim_files(&ws).unwrap();
    assert_eq!(&*listed, &[claimed(&ws, 5)]);
    assert_eq!(ws.claims.borrow().listed(), 1, "the directory's names");
    let when = std::fs::metadata(&claims).unwrap().modified().unwrap();
    write_attempt_file(&ws, &claimed(&ws, 6), &[title(6, &[5], 2, "after")]).unwrap();
    assert_eq!(ws.claims.borrow().listed(), 0, "forgotten by the write");
    crate::testing::set_modified(&claims, when);
    let both = crate::claim_files(&ws).unwrap();
    assert_eq!(&*both, &[claimed(&ws, 5), claimed(&ws, 6)]);
}

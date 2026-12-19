use super::*;

const TRACK_READS: &str = "journal.before-read@always=sleep(0)";

#[test]
fn repeated_reads_reuse_replay_until_the_binding_or_segments_change() {
    let tmp = tempfile::tempdir().unwrap();
    let (settings, store) = setup_store(&tmp, None, Some(TRACK_READS));
    let replica = store.initial_binding().replica;
    let id = id_at(10_000, 1);
    let line = |body| open_line(id, replica, body);
    write_segment(&store, replica, "000001.jsonl", &line("first"));
    let mut previous = None;
    for _ in 0..10 {
        let read = load_board_snapshot_readonly_reusing(&store, previous.as_ref()).unwrap();
        assert_eq!(read.projection().message(id).unwrap().body, "first");
        previous = Some(read);
    }
    assert_eq!(settings.failpoints.hits("journal.before-read"), 1);

    {
        let mut transport = store.lock_transport(Deadline::Never, None).unwrap();
        let mut ws = store.lock_ws(Deadline::Never, None).unwrap();
        let mut next = ws.binding().clone();
        next.binding_epoch += 1;
        ws.replace_binding(&mut transport, next).unwrap();
    }
    let fresh = load_board_snapshot_readonly_reusing(&store, previous.as_ref()).unwrap();
    assert_eq!(fresh.binding(), &store.read_verified_binding().unwrap());
    assert_eq!(settings.failpoints.hits("journal.before-read"), 2);

    write_segment(&store, replica, "000001.jsonl", &line("other"));
    let fresh = load_board_snapshot_readonly_reusing(&store, Some(&fresh)).unwrap();
    assert_eq!(fresh.projection().message(id).unwrap().body, "other");
    assert_eq!(settings.failpoints.hits("journal.before-read"), 3);
    let other = ReplicaId::from_u32(u32::from_str_radix(replica.as_str(), 16).unwrap() ^ 1);
    write_segment(
        &store,
        other,
        "000001.jsonl",
        &open_line(id_at(10_001, 2), other, "new"),
    );
    let fresh = load_board_snapshot_readonly_reusing(&store, Some(&fresh)).unwrap();
    assert_eq!(fresh.projection().threads().len(), 2);

    let path = store
        .workspace()
        .events_dir
        .join(other.as_str())
        .join("000001.jsonl");
    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink("missing", path).unwrap();
    assert!(matches!(
        load_board_snapshot_readonly_reusing(&store, Some(&fresh)),
        Err(Error::Io(_))
    ));
}

#[test]
fn reusing_a_validated_cache_hit_does_not_depend_on_the_cache_file_surviving() {
    let tmp = tempfile::tempdir().unwrap();
    let (settings, store) = setup_store(&tmp, Some("build-1"), Some(TRACK_READS));
    let replica = store.initial_binding().replica;
    let id = id_at(10_000, 1);
    write_segment(
        &store,
        replica,
        "000001.jsonl",
        &open_line(id, replica, "first"),
    );
    let expected = locked_projection(&store.lock_ws(Deadline::Never, None).unwrap());
    let first = load_board_snapshot_readonly_reusing(&store, None).unwrap();
    std::fs::remove_file(board_projection_path(&store)).unwrap();
    let reused = load_board_snapshot_readonly_reusing(&store, Some(&first)).unwrap();
    assert!(Arc::ptr_eq(&first, &reused));
    assert_eq!(reused.projection().as_ref(), &expected);
    assert_eq!(settings.failpoints.hits("journal.before-read"), 1);
    let path = store
        .workspace()
        .events_dir
        .join(replica.as_str())
        .join("000001.jsonl");
    std::fs::remove_file(path).unwrap();
    let empty = load_board_snapshot_readonly_reusing(&store, Some(&reused)).unwrap();
    assert!(empty.projection().threads().is_empty());
}

#[test]
fn an_interrupted_append_is_replayed_until_its_record_has_a_newline() {
    use std::io::Write as _;

    let tmp = tempfile::tempdir().unwrap();
    let (settings, store) = setup_store(&tmp, Some("build-1"), Some(TRACK_READS));
    let replica = store.initial_binding().replica;
    let id = id_at(10_000, 1);
    let line = open_line(id, replica, "completed");
    let (torn, suffix) = line.split_at(line.len() - 2);
    write_segment(&store, replica, "000001.jsonl", torn);
    let read = |previous| load_board_snapshot_readonly_reusing(&store, previous).unwrap();
    let first = read(None);
    let second = read(Some(&first));
    assert!(!Arc::ptr_eq(&first, &second));
    assert!(second.projection().message(id).is_none());
    assert_eq!(settings.failpoints.hits("journal.before-read"), 2);

    let path = store
        .workspace()
        .events_dir
        .join(replica.as_str())
        .join("000001.jsonl");
    let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(&suffix[..1]).unwrap();
    let missing_lf = read(Some(&second));
    assert_eq!(
        missing_lf.projection().message(id).unwrap().body,
        "completed"
    );
    let replayed = read(Some(&missing_lf));
    assert!(!Arc::ptr_eq(&missing_lf, &replayed));
    assert_eq!(settings.failpoints.hits("journal.before-read"), 4);

    file.write_all(&suffix[1..]).unwrap();
    let complete = read(Some(&replayed));
    let reused = read(Some(&complete));
    assert!(Arc::ptr_eq(&complete, &reused));
    assert_eq!(reused.projection().message(id).unwrap().body, "completed");
    assert_eq!(settings.failpoints.hits("journal.before-read"), 5);
    assert!(!board_projection_path(&store).exists());
}

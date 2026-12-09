use super::*;
use crate::CrashHooks;

#[test]
fn an_unreadable_files_error_names_its_path_after_the_strerror() {
    let error = io::Error::from_raw_os_error(rustix::io::Errno::ACCESS.raw_os_error());
    assert_eq!(
        os_error_str(&error, Path::new("/s/claims/x.json")),
        "Permission denied: /s/claims/x.json"
    );
}

#[test]
fn a_listing_is_in_the_order_of_its_names() {
    let dir = tempfile::tempdir().unwrap();
    let names: [&[u8]; 9] = [
        b"a",
        b"a.json",
        b"a-b",
        b"a.b.json",
        b"B",
        b"a0",
        b".hidden",
        b"\xff",
        b"a\x01",
    ];
    let mut sorted: Vec<&[u8]> = Vec::new();
    for name in names {
        match std::fs::write(dir.path().join(OsStr::from_bytes(name)), b"") {
            Ok(()) => sorted.push(name),
            Err(error)
                if error.raw_os_error() == Some(rustix::io::Errno::ILSEQ.raw_os_error())
                    && std::str::from_utf8(name).is_err() => {}
            Err(error) => panic!("cannot make {name:?}: {error}"),
        }
    }
    sorted.sort();
    let listed = dir_entries(dir.path()).unwrap();
    let listed: Vec<&[u8]> = (listed.iter())
        .map(|path| path.file_name().unwrap().as_bytes())
        .collect();
    assert_eq!(listed, sorted);
    let globbed = glob_ending(dir.path(), "");
    let globbed: Vec<&[u8]> = (globbed.iter())
        .map(|path| path.file_name().unwrap().as_bytes())
        .collect();
    assert_eq!(globbed, sorted);
}

#[test]
fn a_file_read_is_known_by_the_file_its_bytes_came_from() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("attempt.json");
    std::fs::write(&path, b"first\n").unwrap();
    let (data, key) = read_keyed(&path).unwrap();
    let key = key.unwrap();
    assert_eq!(data, b"first\n");
    assert_eq!(Some(key), FileKey::of(&path));
    let other = dir.path().join(".attempt.json.tmp");
    std::fs::write(&other, b"second\n").unwrap();
    std::fs::rename(&other, &path).unwrap();
    let now = FileKey::of(&path).unwrap();
    assert!(!now.same_file(&key), "the replacement is another file");
    assert_eq!(read_keyed(&path).unwrap().1, Some(now));
}

#[test]
fn a_read_with_no_room_for_its_length_is_an_error_not_an_abort() {
    assert_eq!(read_up_to(&b"first\nmore"[..], 6).unwrap(), b"first\n");
    let error = read_up_to(&b"first\n"[..], u64::MAX).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::OutOfMemory);
}

#[test]
fn decode_errors_report_bytes_positions_and_reasons() {
    let message = |data: &[u8]| utf8_error(data, &std::str::from_utf8(data).unwrap_err());
    assert_eq!(
        message(b"ab\xff"),
        "'utf-8' codec can't decode byte 0xff in position 2: invalid start byte"
    );
    assert_eq!(
        message(b"\xe4\x41"),
        "'utf-8' codec can't decode byte 0xe4 in position 0: invalid continuation byte"
    );
    assert_eq!(
        message(b"x\xe4\xb8"),
        "'utf-8' codec can't decode bytes in position 1-2: unexpected end of data"
    );
    assert_eq!(
        message(b"\xe4\xb8\x41"),
        "'utf-8' codec can't decode bytes in position 0-1: invalid continuation byte"
    );
    assert_eq!(
        message(b"\xed\xa0\x80"),
        "'utf-8' codec can't decode byte 0xed in position 0: invalid continuation byte"
    );
}

#[test]
fn atomic_writes_leave_nothing_behind_and_keep_private_modes() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("a/b/file.json");
    write_atomic(&target, b"{}", FileMode::Private, &Failpoints::none()).unwrap();
    let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    assert_eq!(std::fs::read(&target).unwrap(), b"{}");
    let names: Vec<_> = dir_entries(target.parent().unwrap()).unwrap();
    assert_eq!(names, std::slice::from_ref(&target));
    let blocked = dir.path().join("file-not-dir");
    std::fs::write(&blocked, "").unwrap();
    let error = write_atomic(
        &blocked.join("x"),
        b"",
        FileMode::Private,
        &Failpoints::none(),
    )
    .unwrap_err();
    assert_eq!(error.code().as_str(), "IO");
}

#[test]
fn a_file_written_from_parts_is_their_bytes_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("texts");
    let parts: [&[u8]; 3] = [b"head", b"", b"texts\n"];
    write_atomic_parts(&target, &parts, FileMode::Private, &Failpoints::none()).unwrap();
    assert_eq!(std::fs::read(&target).unwrap(), b"headtexts\n");
    let names: Vec<_> = dir_entries(dir.path()).unwrap();
    assert_eq!(names, std::slice::from_ref(&target));
}

#[test]
fn a_cache_is_written_whole_or_not_at_all_and_passes_the_failpoints() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("a/b/projection-texts");
    let parts: [&[u8]; 3] = [b"head", b"", b"texts\n"];
    write_cache_parts(&target, &parts, &Failpoints::none()).unwrap();
    assert_eq!(std::fs::read(&target).unwrap(), b"headtexts\n");
    let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let spec = "atomic-write:-texts=errno(ENOSPC);atomic-written:-texts@always=sleep(0)";
    let failpoints = Failpoints::from_env(
        Some(OsStr::new(spec)),
        CrashHooks {
            before_push: false,
            after_push: false,
        },
    )
    .unwrap();
    let error = write_cache_parts(&target, &[b"other"], &failpoints).unwrap_err();
    assert_eq!(error.code().as_str(), "IO");
    assert_eq!(failpoints.hits("atomic-write:-texts"), 1);
    assert_eq!(failpoints.hits("atomic-written:-texts"), 0);
    assert_eq!(std::fs::read(&target).unwrap(), b"headtexts\n");
    write_cache_parts(&target, &[b"other"], &failpoints).unwrap();
    assert_eq!(failpoints.hits("atomic-written:-texts"), 1);
    assert_eq!(std::fs::read(&target).unwrap(), b"other");
    let names: Vec<_> = dir_entries(target.parent().unwrap()).unwrap();
    assert_eq!(names, std::slice::from_ref(&target));
}

#[test]
fn suffixes_and_globs_handle_hidden_names() {
    assert!(has_suffix(Path::new("/x/000001.jsonl"), ".jsonl"));
    assert!(!has_suffix(Path::new("/x/.jsonl"), ".jsonl"));
    assert!(has_suffix(Path::new("/x/.b.json"), ".json"));
    let dir = tempfile::tempdir().unwrap();
    for name in ["a.json", ".b.json", "C.JSON", "d.json.tmp", ".json"] {
        std::fs::write(dir.path().join(name), "").unwrap();
    }
    let found: Vec<String> = glob_ending(dir.path(), ".json")
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(found, [".b.json", ".json", "a.json"]);
}

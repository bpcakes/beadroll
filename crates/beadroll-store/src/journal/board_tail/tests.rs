use super::*;
use crate::testing::failpoints;

fn json_object_of_len(total_without_lf: usize) -> Vec<u8> {
    let prefix = b"{\"k\":\"";
    let suffix = b"\"}";
    let pad = total_without_lf - prefix.len() - suffix.len();
    let mut out = Vec::with_capacity(total_without_lf);
    out.extend_from_slice(prefix);
    out.resize(prefix.len() + pad, b'a');
    out.extend_from_slice(suffix);
    assert_eq!(out.len(), total_without_lf);
    out
}

#[test]
fn board_tail_enforces_exact_262144_byte_bound_and_requires_json_object() {
    assert_eq!(classify_board_tail(b""), BoardTail::Whole);
    assert_eq!(classify_board_tail(b"{}\n"), BoardTail::Whole);

    for non_object in [
        b"123".as_slice(),
        b"null",
        b"[]",
        b"\"hello\"",
        b"true",
        b"{\"v\":2,\"v\":2}",
        b"\xff\xfe",
    ] {
        assert_eq!(
            classify_board_tail(non_object),
            BoardTail::Torn {
                valid_prefix_len: 0
            }
        );
        assert!(complete_board_prefix(non_object).is_empty());
    }

    let exact_fit = json_object_of_len(BOARD_MAX_EVENT_BYTES - 1);
    assert_eq!(
        classify_board_tail(&exact_fit),
        BoardTail::CompleteMissingNewline
    );
    let mut expected = exact_fit.clone();
    expected.push(b'\n');
    assert_eq!(complete_board_prefix(&exact_fit), expected);

    let one_too_long = json_object_of_len(BOARD_MAX_EVENT_BYTES);
    assert_eq!(
        classify_board_tail(&one_too_long),
        BoardTail::Torn {
            valid_prefix_len: 0
        }
    );
    assert!(complete_board_prefix(&one_too_long).is_empty());

    let mut with_prefix = b"{\"v\":2}\n".to_vec();
    let cut = with_prefix.len();
    with_prefix.extend_from_slice(&one_too_long);
    assert_eq!(
        classify_board_tail(&with_prefix),
        BoardTail::Torn {
            valid_prefix_len: cut
        }
    );
    assert_eq!(complete_board_prefix(&with_prefix), b"{\"v\":2}\n");
}

#[test]
fn repair_board_tail_streams_oversized_and_preserves_torn_collisions() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Clock::system();
    let no_faults = Failpoints::default();

    let seg = dir.path().join("000001.jsonl");
    let mut content = b"{\"v\":2}\n".to_vec();
    let oversized = vec![b'x'; BOARD_MAX_EVENT_BYTES + SCAN_CHUNK * 3 + 17];
    content.extend_from_slice(&oversized);
    std::fs::write(&seg, &content).unwrap();

    let stamp = 1_700_000_000i128;
    assert_eq!(
        repair_board_tail_at(&seg, stamp, &no_faults).unwrap(),
        BoardTail::Torn {
            valid_prefix_len: 8
        }
    );
    assert_eq!(std::fs::read(&seg).unwrap(), b"{\"v\":2}\n");
    let first_torn = dir.path().join(format!("000001.jsonl.torn-{stamp}"));
    assert_eq!(std::fs::read(&first_torn).unwrap(), oversized);

    // Fault on collided quarantine flush targets exact -1 path, cleans up temp, leaves segment intact.
    let mut second = b"{\"v\":2}\n".to_vec();
    second.extend_from_slice(b"123");
    std::fs::write(&seg, &second).unwrap();
    let faults = failpoints(&format!("atomic-flush:.torn-{stamp}-1=errno(EIO)"));
    assert!(repair_board_tail_at(&seg, stamp, &faults).is_err());
    assert_eq!(faults.hits(&format!("atomic-flush:.torn-{stamp}-1")), 1);
    assert_eq!(std::fs::read(&seg).unwrap(), second);
    let second_torn = dir.path().join(format!("000001.jsonl.torn-{stamp}-1"));
    assert!(!second_torn.exists());
    let torn_pid_tmp = dir.path().join(format!(
        ".000001.jsonl.torn-{stamp}-1.{}.tmp",
        std::process::id()
    ));
    assert!(!torn_pid_tmp.exists());

    // Pre-existing segment PID temp file is preserved via fallback temp naming; dangling
    // symlink at a quarantine slot is treated as occupied so flush targets the next suffix.
    let seg_pid_tmp = dir
        .path()
        .join(format!(".000001.jsonl.{}.tmp", std::process::id()));
    std::fs::write(&seg_pid_tmp, b"keep-me").unwrap();
    let dangling = dir.path().join(format!("000001.jsonl.torn-{stamp}-1"));
    std::os::unix::fs::symlink(dir.path().join("no-such-target"), &dangling).unwrap();
    let third_torn = dir.path().join(format!("000001.jsonl.torn-{stamp}-2"));
    let dangling_faults = failpoints(&format!("atomic-flush:.torn-{stamp}-2=errno(EIO)"));
    assert!(repair_board_tail_at(&seg, stamp, &dangling_faults).is_err());
    assert_eq!(
        dangling_faults.hits(&format!("atomic-flush:.torn-{stamp}-2")),
        1
    );
    assert!(!third_torn.exists());
    assert_eq!(
        repair_board_tail_at(&seg, stamp, &no_faults).unwrap(),
        BoardTail::Torn {
            valid_prefix_len: 8
        }
    );
    assert_eq!(std::fs::read(&first_torn).unwrap(), oversized);
    assert_eq!(std::fs::read(&third_torn).unwrap(), b"123");
    assert_eq!(std::fs::read(&seg).unwrap(), b"{\"v\":2}\n");
    assert_eq!(std::fs::read(&seg_pid_tmp).unwrap(), b"keep-me");

    let unended = dir.path().join("000002.jsonl");
    std::fs::write(&unended, b"{\"v\":2}").unwrap();
    assert_eq!(
        repair_board_tail(&unended, &clock, &no_faults).unwrap(),
        BoardTail::CompleteMissingNewline
    );
    assert_eq!(std::fs::read(&unended).unwrap(), b"{\"v\":2}\n");
}

#[test]
fn repair_board_tail_rejects_symlinks_directories_and_fifos() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Clock::system();
    let no_faults = Failpoints::default();
    let target = dir.path().join("000001.jsonl");
    std::fs::write(&target, b"{\"v\":2}\n").unwrap();

    let link = dir.path().join("000003.jsonl");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert!(repair_board_tail(&link, &clock, &no_faults).is_err());

    let subdir = dir.path().join("000004.jsonl");
    std::fs::create_dir(&subdir).unwrap();

    let fifo = dir.path().join("000005.jsonl");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    for path in [&subdir, &fifo] {
        let err = repair_board_tail(path, &clock, &no_faults).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "board journal segment is not a regular file: {}",
                path.display()
            )
        );
    }
}

#[test]
fn long_255_byte_segment_name_repairs_torn_tail_and_writes_atomically_within_name_max() {
    let dir = tempfile::tempdir().unwrap();
    let no_faults = Failpoints::default();
    let long_name = format!("{}.jsonl", "0".repeat(248) + "1");
    assert_eq!(long_name.len(), 255);
    let seg = dir.path().join(&long_name);

    // Verify `write_atomic_unflushed` stays within POSIX NAME_MAX for a 255-byte filename.
    let mut unflushed = crate::fs::Unflushed::default();
    crate::fs::write_atomic_unflushed(&seg, b"{\"v\":2}\n{\"torn\":", &mut unflushed, &no_faults)
        .unwrap();
    unflushed.flush(&no_faults).unwrap();

    // Verify `repair_board_tail` rewrites and archives the torn suffix within POSIX NAME_MAX.
    let stamp = 1_700_000_000_000_000_000i128;
    assert_eq!(
        repair_board_tail_at(&seg, stamp, &no_faults).unwrap(),
        BoardTail::Torn {
            valid_prefix_len: 8
        }
    );
    assert_eq!(std::fs::read(&seg).unwrap(), b"{\"v\":2}\n");
    let torn_files: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".torn-"))
        .collect();
    assert_eq!(torn_files.len(), 1);
    assert!(torn_files[0].len() <= 255);
    assert_eq!(
        std::fs::read(dir.path().join(&torn_files[0])).unwrap(),
        b"{\"torn\":"
    );
}

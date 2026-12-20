use super::super::tests::locked_projection;
use super::*;

#[test]
fn safe_forget_removes_only_abandoned_segment_temporaries() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = test_settings(tmp.path());
    let (_, store, dir, _) = install_published_sha256_board(&settings, b"{}\n");
    let dead = crate::fs::abandoned::testing::ended(crate::fs::abandoned::testing::process());
    let forget = || {
        forget_board(
            &settings,
            ForgetTarget::Alias("company"),
            ForceMode::Safe,
            Deadline::Never,
            None,
        )
    };
    for name in [
        format!(".000000.jsonl.{}-1.tmp", std::process::id()),
        format!(".notes.{dead}-1.tmp"),
        format!(".000000.jsonl.fork-backup.{dead}-1.tmp"),
        format!(".000000.jsonl.torn-2.tmp.{dead}-1.tmp"),
        format!(".000000.jsonl.torn-2-1024.{dead}-1.tmp"),
        format!(".000000.jsonl.0{dead}.tmp"),
        format!(".000000.jsonl.{dead}-01.tmp"),
        format!(".000000.jsonl.{dead}-0.tmp"),
        format!(".000000.jsonl.{dead}-1.tmp.bak"),
        format!(".tmp-0123456789abcdeg.{dead}-1.tmp"),
    ] {
        let path = dir.join(name);
        std::fs::write(&path, b"untouched").unwrap();
        assert!(matches!(forget(), Err(Error::Config(_))));
        assert_eq!(std::fs::read(&path).unwrap(), b"untouched");
        std::fs::remove_file(path).unwrap();
    }
    let link = dir.join(format!(".000000.jsonl.{dead}-1.tmp"));
    std::os::unix::fs::symlink("000000.jsonl", &link).unwrap();
    assert!(matches!(forget(), Err(Error::Config(_))));
    assert!(link.is_symlink());
    std::fs::remove_file(link).unwrap();

    for name in [
        format!(".000000.jsonl.{dead}.tmp"),
        format!(".000000.jsonl.torn-2.{dead}.tmp"),
        format!(".000000.jsonl.torn-2-1023.{dead}-2.tmp"),
        format!(".000000.jsonl.fork-412-suffix-2.{dead}-1.tmp"),
        format!(".000001.jsonl.{dead}-1.tmp"),
        format!(".tmp-0123456789abcdef.{dead}-2.tmp"),
    ] {
        std::fs::write(dir.join(name), b"partial").unwrap();
    }
    forget().unwrap();
    assert!(!store.dir().exists());
}

#[test]
fn locked_scans_clean_only_abandoned_board_files() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = test_settings(tmp.path());
    let (_, store, dir, _) = install_published_sha256_board(&settings, b"{}\n");
    let dead = crate::fs::abandoned::testing::ended(crate::fs::abandoned::testing::process());
    let root = store.dir().parent().unwrap();
    let removed = [
        root.join(format!(".registry.json.{dead}-1.tmp")),
        store.dir().join(format!(".binding.json.{dead}-1.tmp")),
        store.dir().join(format!(".meta.json.{dead}-2.tmp")),
        store.dir().join(format!(".board-projection.{dead}-3.tmp")),
        dir.join(format!(".000000.jsonl.{dead}-4.tmp")),
        store.dir().join(format!(".snoozes.json.{dead}-5.tmp")),
    ];
    let kept = [
        root.join(format!(".binding.json.{dead}-1.tmp")),
        store.dir().join(format!(".notes.{dead}-2.tmp")),
        store.dir().join(".board-projection.operator.tmp"),
        store.dir().join(".snoozes.json.operator.tmp"),
        store
            .dir()
            .join(format!(".snoozes.json.{}-6.tmp", std::process::id())),
        store
            .dir()
            .join(format!(".board-projection.{}-1.tmp", std::process::id())),
    ];
    for path in removed.iter().chain(&kept) {
        std::fs::write(path, b"partial").unwrap();
    }
    board_segment_files(store.workspace()).unwrap();
    assert!(removed.iter().all(|path| path.exists()));
    let _reg = BoardRegistryLock::acquire(&settings, Deadline::Never, None).unwrap();
    let lock = store.lock_ws(Deadline::Never, None).unwrap();
    locked_projection(&lock);
    for path in removed {
        assert!(!path.exists(), "{}", path.display());
    }
    for path in kept {
        assert!(path.exists(), "{}", path.display());
    }
}

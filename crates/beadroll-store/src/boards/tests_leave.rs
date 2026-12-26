mod temporaries;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use beadroll_core::board::DEFAULT_BOARD_REF;
use beadroll_git::{Deadline, ObjectFormat, ObjectKind, Oid, object_id};

use super::tests::{install_board, sample_binding, test_settings, test_settings_with_failpoints};
use super::*;
use crate::error::Error;
use crate::fs::{LockCreate, LockedFile};
use crate::layout;
use crate::settings::Settings;

fn install_published_sha256_board(
    settings: &Arc<Settings>,
    seg_bytes: &[u8],
) -> (BoardBinding, Box<BoardStore>, PathBuf, Oid) {
    let staged = StagedBoardDir::begin(settings, Deadline::Never, None).unwrap();
    let binding = sample_binding(
        "board-0195a3f1abcd",
        DEFAULT_BOARD_REF,
        staged.generation(),
        ObjectFormat::Sha256,
    );
    let seg_oid = object_id(ObjectKind::Blob, seg_bytes, ObjectFormat::Sha256);
    let mut published = PublishedState::empty_for(&binding);
    published.segments.insert(
        "events/a1b2c3d4/000000.jsonl".to_owned(),
        SegmentDigest {
            len: seg_bytes.len() as u64,
            oid: seg_oid.clone(),
        },
    );
    let meta = BoardMeta {
        last_sync: Some("2026-12-16T20:00:00Z".to_owned()),
        published_state: Some(published),
    };
    let InstallOutcome::Installed { store, .. } = staged
        .install(
            Arc::clone(settings),
            InstallRequest {
                binding: &binding,
                meta: &meta,
                alias: AliasChoice::Explicit("company"),
                alias_handle: None,
                set_default: SetDefault::MakeDefaultIfFirst,
                deadline: Deadline::Never,
                cancel: None,
            },
        )
        .unwrap()
    else {
        panic!("expected Installed");
    };
    let seg_dir = store.dir().join(layout::EVENTS).join("a1b2c3d4");
    std::fs::create_dir_all(&seg_dir).unwrap();
    std::fs::write(seg_dir.join("000000.jsonl"), seg_bytes).unwrap();
    (binding, store, seg_dir, seg_oid)
}

#[test]
fn doctor_lists_sorted_relative_artifacts_while_safe_forget_stops_at_the_first_blocker() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let events = dir.join(layout::EVENTS);
    let replica = events.join("a1b2c3d4");
    let staged = dir.join(".rekey-11223344");
    let uncertain = dir.join(layout::BOARD_UNCERTAIN_PUSH);
    let dirty = dir.join(layout::BOARD_PUBLICATION_DIRTY);
    std::fs::create_dir_all(&replica).unwrap();
    std::fs::create_dir(&staged).unwrap();
    std::fs::create_dir(dir.join(".rekey-done-11223344")).unwrap();
    std::os::unix::fs::symlink("missing", &uncertain).unwrap();
    std::fs::write(&dirty, b"").unwrap();
    std::fs::write(replica.join("segment.torn-1"), b"").unwrap();
    let archive = events.join("other.fork-2");
    std::fs::create_dir(&archive).unwrap();
    std::fs::write(archive.join("nested.torn-3"), b"").unwrap();
    assert_eq!(
        inspect_recovery_artifacts(dir).unwrap(),
        [
            ".rekey-11223344",
            "events/a1b2c3d4/segment.torn-1",
            "events/other.fork-2",
            "publication-dirty",
            "uncertain-push.json",
        ]
    );

    let link = events.join("zzz");
    std::os::unix::fs::symlink("missing", &link).unwrap();
    assert!(matches!(inspect_recovery_artifacts(dir), Err(Error::Io(_))));
    let assert_blocker = |text: &str| {
        let err = preflight::ensure_no_recovery_artifacts(dir, "bead board sync --board ops")
            .unwrap_err();
        assert!(
            matches!(err, Error::Config(ref msg) if msg.contains(text)),
            "{err}"
        );
    };
    assert_blocker("uncertain-push.json");
    std::fs::remove_file(uncertain).unwrap();
    assert_blocker("publication-dirty");
    std::fs::remove_file(dirty).unwrap();
    assert_blocker("unfinished rekey staging directory (.rekey-11223344)");
    std::fs::remove_dir(staged).unwrap();
    assert_blocker("recovery artifact \"segment.torn-1\"");
    std::fs::remove_file(link).unwrap();
    let binding = sample_binding(
        "board-0195a3f1abcd",
        DEFAULT_BOARD_REF,
        "1111222233334444",
        ObjectFormat::Sha1,
    );
    assert!(!preflight::has_unpublished_local_state(dir, &binding).unwrap());
}

#[test]
fn publication_checks_only_trust_digests_for_the_current_binding() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = test_settings(tmp.path());
    let (mut binding, store, _, _) = install_published_sha256_board(&settings, b"{}\n");
    let dir = store.dir();
    preflight::ensure_all_segments_published(dir, &binding, "bead board sync").unwrap();
    assert!(!preflight::has_unpublished_local_state(dir, &binding).unwrap());

    binding.ssh_command = Some("ssh -4".to_owned());
    let sync = "bead board sync --board ops";
    let err = preflight::ensure_all_segments_published(dir, &binding, sync).unwrap_err();
    assert!(
        matches!(err, Error::Config(ref msg) if msg.contains("unpublished local segment")
            && msg.ends_with("; run `bead board sync --board ops` or pass `--force`")),
        "{err}"
    );
    assert!(preflight::has_unpublished_local_state(dir, &binding).unwrap());
}

#[test]
fn forget_enforces_aliases_artifacts_unknown_entries_digests_and_lock_deadline() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = test_settings(tmp.path());
    let seg_bytes = b"{\"v\":2,\"id\":\"0195a3f1\"}\n";
    let (binding, store, seg_dir, seg_oid) = install_published_sha256_board(&settings, seg_bytes);
    let seg_path = seg_dir.join("000000.jsonl");
    let assert_safe_err = |target: ForgetTarget<'_>| {
        assert!(matches!(
            forget_board(&settings, target, ForceMode::Safe, Deadline::Never, None),
            Err(Error::Config(_))
        ));
    };

    assert_safe_err(ForgetTarget::StoreHash(&binding.store_id));
    {
        let reg_lock = BoardRegistryLock::acquire(&settings, Deadline::Never, None).unwrap();
        let mut r = reg_lock.load().unwrap();
        r.boards.insert(
            "mirror".to_owned(),
            RegistryEntry {
                dir: binding.dir_name(),
                generation: binding.generation.clone(),
                handle: None,
            },
        );
        reg_lock.save(&r, &settings.failpoints).unwrap();
    }
    assert_safe_err(ForgetTarget::Alias("company"));
    leave_alias(&settings, "mirror", Deadline::Never, None).unwrap();

    // Recovery artifacts and unexpected events entries block safe forget.
    {
        let ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
        ws_lock
            .write_uncertain_push(&UncertainPush {
                binding_epoch: 1,
                endpoint: binding.endpoint.clone(),
                fetched_tip: None,
                commit_oid: seg_oid,
                commit_published: PublishedState::empty_for(&binding),
            })
            .unwrap();
    }
    assert_safe_err(ForgetTarget::Alias("company"));
    store
        .lock_ws(Deadline::Never, None)
        .unwrap()
        .clear_uncertain_push()
        .unwrap();

    let rekey_dir = store.dir().join(".rekey-11223344");
    std::fs::create_dir_all(&rekey_dir).unwrap();
    assert_safe_err(ForgetTarget::Alias("company"));
    std::fs::remove_dir_all(&rekey_dir).unwrap();

    let root_fork = store.dir().join("events.fork-123");
    std::fs::create_dir_all(&root_fork).unwrap();
    assert_safe_err(ForgetTarget::Alias("company"));
    std::fs::remove_dir_all(&root_fork).unwrap();

    for extra in [
        seg_dir.join("000000.jsonl.fork-123"),
        seg_dir.join("000000.jsonl.torn-123"),
        seg_dir.join("unexpected.txt"),
        store.dir().join(layout::EVENTS).join("stray-file"),
    ] {
        std::fs::write(&extra, b"{}\n").unwrap();
        assert_safe_err(ForgetTarget::Alias("company"));
        std::fs::remove_file(&extra).unwrap();
    }

    for bad in [
        b"{\"v\":2,\"id\":\"0195a3f1\"}".as_slice(),
        b"{\"v\":2,\"id\":\"0195a3f2\"}\n",
    ] {
        std::fs::write(&seg_path, bad).unwrap();
        assert_safe_err(ForgetTarget::Alias("company"));
    }
    std::fs::write(&seg_path, seg_bytes).unwrap();

    // Held transport.lock times out cleanly.
    let held = store.lock_transport(Deadline::Never, None).unwrap();
    let short = Deadline::At(Instant::now() + Duration::from_millis(40));
    assert!(matches!(
        forget_board(
            &settings,
            ForgetTarget::Alias("company"),
            ForceMode::Safe,
            short,
            None
        ),
        Err(Error::Timeout)
    ));
    drop(held);

    forget_board(
        &settings,
        ForgetTarget::Alias("company"),
        ForceMode::Safe,
        Deadline::Never,
        None,
    )
    .unwrap();
    assert!(!store.dir().exists());
    assert!(
        BoardRegistry::read_and_cleanup(&settings)
            .unwrap()
            .boards
            .is_empty()
    );
}

#[test]
fn force_forget_handles_corrupt_store_and_retired_sweep_reconciles_crashed_registry() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = test_settings(tmp.path());
    let (_, store) = install_board(
        &settings,
        "board-0195a3f1abcd",
        DEFAULT_BOARD_REF,
        ObjectFormat::Sha1,
        &BoardMeta::default(),
        "broken",
        SetDefault::MakeDefaultIfFirst,
    );
    // Corrupt binding.json and replace transport.lock with a symlink; ForceMode::Force still succeeds.
    std::fs::write(store.dir().join(layout::BOARD_BINDING), b"{corrupt").unwrap();
    let tlock = store.dir().join(layout::BOARD_TRANSPORT_LOCK);
    std::fs::remove_file(&tlock).unwrap();
    std::os::unix::fs::symlink(store.dir().join(layout::LOCK), &tlock).unwrap();

    forget_board(
        &settings,
        ForgetTarget::Alias("broken"),
        ForceMode::Force,
        Deadline::Never,
        None,
    )
    .unwrap();
    assert!(!store.dir().exists());

    // Simulate a crash between renaming store_dir -> .retired-<dir> and updating registry.json.
    let (crashed_binding, crashed_store) = install_board(
        &settings,
        "board-crash",
        DEFAULT_BOARD_REF,
        ObjectFormat::Sha1,
        &BoardMeta::default(),
        "crashed",
        SetDefault::MakeDefaultIfFirst,
    );
    let boards_dir = boards_root(&settings).unwrap();
    let retired = boards_dir.join(format!(
        "{}{}",
        layout::BOARD_RETIRED_PREFIX,
        crashed_binding.dir_name()
    ));
    std::fs::rename(crashed_store.dir(), &retired).unwrap();

    // While registry.lock is held, read_and_cleanup skips the sweep; once free, it reconciles
    // registry.json (removing `crashed` and clearing `default`) BEFORE deleting `.retired-*`.
    let reg_lock_path = boards_dir.join(layout::BOARD_REGISTRY_LOCK);
    let held =
        LockedFile::open_until(&reg_lock_path, LockCreate::Create, Deadline::Never, None).unwrap();
    let before = BoardRegistry::read_and_cleanup(&settings).unwrap();
    assert!(retired.exists());
    assert!(before.boards.contains_key("crashed"));
    drop(held);

    // If flushing the reconciled registry fails, keep `.retired-*` intact for the next sweep.
    let fp_sweep =
        test_settings_with_failpoints(tmp.path(), Some("dir-flush:registry.json=errno(EIO)"));
    let _ = BoardRegistry::read_and_cleanup(&fp_sweep).unwrap();
    assert!(retired.exists());

    let after = BoardRegistry::read_and_cleanup(&settings).unwrap();
    assert!(!retired.exists());
    assert!(!after.boards.contains_key("crashed"));
    assert!(after.default.is_none());

    // Post-rename dir-flush failure during forget_board does NOT resurrect the retired store.
    let (_, flush_store) = install_board(
        &settings,
        "board-flush",
        DEFAULT_BOARD_REF,
        ObjectFormat::Sha1,
        &BoardMeta::default(),
        "flushed",
        SetDefault::MakeDefaultIfFirst,
    );
    let fp_post =
        test_settings_with_failpoints(tmp.path(), Some("dir-flush:registry.json=errno(EIO)"));
    assert!(
        forget_board(
            &fp_post,
            ForgetTarget::Alias("flushed"),
            ForceMode::Force,
            Deadline::Never,
            None,
        )
        .is_err()
    );
    assert!(!flush_store.dir().exists());
    let cleaned = BoardRegistry::read_and_cleanup(&settings).unwrap();
    assert!(!cleaned.boards.contains_key("flushed"));
}

#[test]
fn install_pin_mismatch_coexisting_retired_sweep_and_existing_retired_destination_are_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = test_settings(tmp.path());
    let boards_dir = boards_root(&settings).unwrap();

    // Install rejects a mismatched published_state pin before writing binding or registering.
    let staged = StagedBoardDir::begin(&settings, Deadline::Never, None).unwrap();
    let binding = sample_binding(
        "board-pin",
        DEFAULT_BOARD_REF,
        staged.generation(),
        ObjectFormat::Sha1,
    );
    let mut wrong_pin = PublishedState::empty_for(&binding);
    wrong_pin.pin.endpoint = "/srv/other.git".to_owned();
    let bad_meta = BoardMeta {
        last_sync: None,
        published_state: Some(wrong_pin),
    };
    assert!(matches!(
        staged.install(
            Arc::clone(&settings),
            InstallRequest {
                binding: &binding,
                meta: &bad_meta,
                alias: AliasChoice::Explicit("badpin"),
                alias_handle: None,
                set_default: SetDefault::Keep,
                deadline: Deadline::Never,
                cancel: None,
            }
        ),
        Err(Error::Config(_))
    ));

    // Coexisting `.retired-<dir>` alongside live `<dir>` is neither swept nor overwritten by forget.
    let (live_bind, live_store) = install_board(
        &settings,
        "board-live",
        DEFAULT_BOARD_REF,
        ObjectFormat::Sha1,
        &BoardMeta::default(),
        "live",
        SetDefault::MakeDefaultIfFirst,
    );
    let stray_retired = boards_dir.join(format!(
        "{}{}",
        layout::BOARD_RETIRED_PREFIX,
        live_bind.dir_name()
    ));
    std::fs::create_dir_all(&stray_retired).unwrap();
    let reg = BoardRegistry::read_and_cleanup(&settings).unwrap();
    assert!(reg.boards.contains_key("live"));
    assert!(live_store.dir().exists());
    assert!(stray_retired.exists());
    assert!(
        forget_board(
            &settings,
            ForgetTarget::Alias("live"),
            ForceMode::Force,
            Deadline::Never,
            None,
        )
        .is_err()
    );
    assert!(stray_retired.exists());
    assert!(live_store.dir().exists());
}

#[test]
fn install_rolls_back_before_registry_rename_and_preserves_after_rename() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = test_settings(tmp.path());
    let boards_dir = boards_root(&settings).unwrap();

    let fp_pre =
        test_settings_with_failpoints(tmp.path(), Some("atomic-write:registry.json=errno(EIO)"));
    let staged_pre = StagedBoardDir::begin(&settings, Deadline::Never, None).unwrap();
    let bind_pre = sample_binding(
        "board-pre",
        DEFAULT_BOARD_REF,
        staged_pre.generation(),
        ObjectFormat::Sha1,
    );
    assert!(
        staged_pre
            .install(
                Arc::clone(&fp_pre),
                InstallRequest {
                    binding: &bind_pre,
                    meta: &BoardMeta::default(),
                    alias: AliasChoice::Explicit("pre"),
                    alias_handle: None,
                    set_default: SetDefault::Keep,
                    deadline: Deadline::Never,
                    cancel: None,
                }
            )
            .is_err()
    );
    assert!(!boards_dir.join(bind_pre.dir_name()).exists());
    assert!(
        !BoardRegistry::read_and_cleanup(&settings)
            .unwrap()
            .boards
            .contains_key("pre")
    );

    let fp_post =
        test_settings_with_failpoints(tmp.path(), Some("dir-flush:registry.json=errno(EIO)"));
    let staged_post = StagedBoardDir::begin(&settings, Deadline::Never, None).unwrap();
    let bind_post = sample_binding(
        "board-post",
        DEFAULT_BOARD_REF,
        staged_post.generation(),
        ObjectFormat::Sha1,
    );
    assert!(
        staged_post
            .install(
                Arc::clone(&fp_post),
                InstallRequest {
                    binding: &bind_post,
                    meta: &BoardMeta::default(),
                    alias: AliasChoice::Explicit("post"),
                    alias_handle: None,
                    set_default: SetDefault::Keep,
                    deadline: Deadline::Never,
                    cancel: None,
                }
            )
            .is_err()
    );
    // Because registry.json rename already landed, final_dir was NOT deleted.
    assert!(boards_dir.join(bind_post.dir_name()).exists());
    assert!(BoardStore::open_alias(Arc::clone(&settings), "post").is_ok());
}

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use beadroll_core::board::{
    BOARD_FORMAT, BOARD_KIND_CURRENT, DEFAULT_BOARD_PREFIX, DEFAULT_BOARD_REF, board_store_id,
};
use beadroll_core::id::ReplicaId;
use beadroll_git::{Deadline, ObjectFormat, Oid};

use super::*;
use crate::discover::workspaces_named;
use crate::error::Error;
use crate::fs::{LockCreate, LockedFile};
use crate::layout;
use crate::recap::home_stores;
use crate::settings::Settings;

fn test_settings(home: &Path) -> Arc<Settings> {
    let vars = BTreeMap::from([(OsString::from("BEAD_HOME"), home.as_os_str().to_owned())]);
    Arc::new(
        Settings::from_process(
            vars,
            Some(home.to_path_buf()),
            home.as_os_str().to_owned(),
            home.to_path_buf(),
            &|_| None,
        )
        .unwrap(),
    )
}

fn sample_binding(
    workspace: &str,
    ref_name: &str,
    generation: &str,
    format: ObjectFormat,
) -> BoardBinding {
    BoardBinding {
        format: BOARD_FORMAT,
        kind: BOARD_KIND_CURRENT.to_owned(),
        store_id: board_store_id(ref_name, workspace),
        generation: generation.to_owned(),
        binding_epoch: 1,
        replica: ReplicaId::parse("a1b2c3d4").unwrap(),
        workspace: workspace.to_owned(),
        prefix: DEFAULT_BOARD_PREFIX.to_owned(),
        object_format: format,
        ref_name: ref_name.to_owned(),
        remote: "/srv/team-board.git".to_owned(),
        endpoint: "/srv/team-board.git".to_owned(),
        ssh_command: None,
    }
}

fn try_install_board(
    settings: &Arc<Settings>,
    binding: &BoardBinding,
    meta: &BoardMeta,
    alias: &str,
    set_default: SetDefault,
) -> Result<InstallOutcome, Error> {
    let staged = StagedBoardDir::begin(settings, Deadline::Never, None)?;
    staged.install(
        Arc::clone(settings),
        InstallRequest {
            binding,
            meta,
            alias,
            alias_handle: None,
            set_default,
            deadline: Deadline::Never,
            cancel: None,
        },
    )
}

fn install_board(
    settings: &Arc<Settings>,
    binding: &BoardBinding,
    meta: &BoardMeta,
    alias: &str,
    set_default: SetDefault,
) -> InstallOutcome {
    try_install_board(settings, binding, meta, alias, set_default).unwrap()
}

#[test]
fn binding_meta_and_uncertain_push_round_trip_and_reject_bad_files() {
    let dir = tempfile::tempdir().unwrap();
    let failpoints = crate::Failpoints::default();
    let mut binding = sample_binding(
        "board-0195a3f1abcd",
        DEFAULT_BOARD_REF,
        "1111222233334444",
        ObjectFormat::Sha1,
    );
    binding.ssh_command = Some("ssh -i /keys/board".to_owned());
    binding.write(dir.path(), &failpoints).unwrap();
    assert_eq!(
        BoardBinding::read(dir.path()).unwrap(),
        Some(binding.clone())
    );

    let mut bad = binding.clone();
    bad.ssh_command = Some("ssh\n-oProxyCommand=bad".to_owned());
    assert!(matches!(bad.validate(), Err(Error::Config(_))));

    // BoardMeta preserves an empty `segments: {}` object instead of dropping it.
    let meta = BoardMeta {
        last_sync: Some("2026-12-16T20:00:00Z".to_owned()),
        published_state: Some(PublishedState::empty_for(&binding)),
    };
    meta.write(dir.path(), &failpoints).unwrap();
    let raw_meta = std::fs::read_to_string(dir.path().join(layout::META)).unwrap();
    assert!(raw_meta.contains("\"segments\": {}"));
    assert_eq!(BoardMeta::read(dir.path()).unwrap(), meta);

    let oid = Oid::parse(&"ab".repeat(20)).unwrap();
    let uncertain = UncertainPush {
        binding_epoch: 1,
        endpoint: binding.endpoint.clone(),
        fetched_tip: None,
        commit_oid: oid,
        commit_published: PublishedState::empty_for(&binding),
    };
    uncertain.write(dir.path(), &failpoints).unwrap();
    assert_eq!(UncertainPush::read(dir.path()).unwrap(), Some(uncertain));
    UncertainPush::clear(dir.path(), &failpoints).unwrap();
    assert_eq!(UncertainPush::read(dir.path()).unwrap(), None);

    // Symlink and FIFO config files are rejected without blocking.
    let target = dir.path().join("other.json");
    std::fs::write(&target, b"{}").unwrap();
    let binding_path = dir.path().join(layout::BOARD_BINDING);
    std::fs::remove_file(&binding_path).unwrap();
    std::os::unix::fs::symlink(&target, &binding_path).unwrap();
    assert!(BoardBinding::read(dir.path()).is_err());

    let fifo_dir = tempfile::tempdir().unwrap();
    let fifo = fifo_dir.path().join(layout::BOARD_BINDING);
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    assert!(BoardBinding::read(fifo_dir.path()).is_err());
}

#[test]
fn default_alias_slugifies_and_disambiguates_collisions() {
    let mut existing = BTreeMap::new();
    let dummy = || RegistryEntry {
        dir: "0123456789abcdef-fedcba9876543210".to_owned(),
        generation: "fedcba9876543210".to_owned(),
        handle: None,
    };
    assert_eq!(
        default_alias_for_remote("git@github.com:Org/Company_Board.git", &existing),
        "company_board"
    );
    assert_eq!(default_alias_for_remote("///", &existing), "board");
    existing.insert("company".to_owned(), dummy());
    assert_eq!(
        default_alias_for_remote("https://host/org/Company.git/", &existing),
        "company-2"
    );
    existing.insert("company-2".to_owned(), dummy());
    assert_eq!(
        default_alias_for_remote("https://host/org/Company.git", &existing),
        "company-3"
    );
}

#[test]
fn staging_sweeps_abandoned_preserves_live_and_enforces_unique_active_boards() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = test_settings(tmp.path());
    let boards_dir = boards_root(&settings).unwrap();

    // Begin two concurrent stagings: live stays alive; abandoned drops its lock without deleting dir.
    let live = StagedBoardDir::begin(&settings, Deadline::Never, None).unwrap();
    let live_path = live.path().to_path_buf();
    let abandoned = boards_dir.join(".tmp-deadbeefcafebabe");
    std::fs::create_dir_all(&abandoned).unwrap();
    let abandoned_lock = abandoned.join(layout::BOARD_OWNER_LOCK);
    std::fs::write(&abandoned_lock, b"").unwrap();
    let no_lock_abandoned = boards_dir.join(".tmp-0011223344556677");
    std::fs::create_dir_all(&no_lock_abandoned).unwrap();

    // Starting a third staging sweeps both abandoned dirs while preserving `live`.
    let third = StagedBoardDir::begin(&settings, Deadline::Never, None).unwrap();
    let third_path = third.path().to_path_buf();
    assert!(!abandoned.exists());
    assert!(!no_lock_abandoned.exists());
    assert!(live_path.exists());
    drop(third);
    assert!(!third_path.exists());

    // Install `live` as `company` and verify 0700/0600 permissions.
    let binding = sample_binding(
        "board-0195a3f1abcd",
        DEFAULT_BOARD_REF,
        "1111222233334444",
        ObjectFormat::Sha1,
    );
    let meta = BoardMeta {
        last_sync: None,
        published_state: Some(PublishedState::empty_for(&binding)),
    };
    let InstallOutcome::Installed(store) = live
        .install(
            Arc::clone(&settings),
            InstallRequest {
                binding: &binding,
                meta: &meta,
                alias: "company",
                alias_handle: Some("georg".to_owned()),
                set_default: SetDefault::MakeDefaultIfFirst,
                deadline: Deadline::Never,
                cancel: None,
            },
        )
        .unwrap()
    else {
        panic!("expected Installed");
    };
    assert_eq!(store.dir_name(), binding.dir_name());
    assert_eq!(
        std::fs::metadata(store.dir()).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(store.dir().join(layout::BOARD_BINDING))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(!store.dir().join(layout::BOARD_OWNER_LOCK).exists());

    // Tracker scanners ignore `.boards/` completely.
    assert!(home_stores(&settings).unwrap().is_empty());
    assert!(
        workspaces_named(&settings, OsStr::new("company"), "other")
            .unwrap()
            .is_empty()
    );

    // Duplicate alias or duplicate active (workspace, ref_name) is rejected.
    let binding2 = sample_binding(
        "board-0195a3f1abcd",
        DEFAULT_BOARD_REF,
        "5555666677778888",
        ObjectFormat::Sha1,
    );
    assert!(matches!(
        try_install_board(&settings, &binding2, &meta, "company", SetDefault::Keep),
        Err(Error::Config(_))
    ));
    assert!(matches!(
        try_install_board(&settings, &binding2, &meta, "second", SetDefault::Keep),
        Err(Error::Config(_))
    ));
}

#[test]
fn board_store_rejects_tracker_lock_reloads_binding_and_detects_generation_change() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = test_settings(tmp.path());
    let binding = sample_binding(
        "board-0195a3f1abcd",
        DEFAULT_BOARD_REF,
        "aaaa1111bbbb2222",
        ObjectFormat::Sha1,
    );
    let meta = BoardMeta::default();
    let InstallOutcome::Installed(store) = install_board(
        &settings,
        &binding,
        &meta,
        "team",
        SetDefault::MakeDefaultIfFirst,
    ) else {
        panic!("expected Installed");
    };

    // Format 1 Workspace::lock() is forbidden on board workspaces.
    assert!(store.workspace().lock().is_err());

    // Replace binding under ws.lock (bumping binding_epoch); another handle sees updated binding.
    let peer = BoardStore::open_alias(Arc::clone(&settings), "team").unwrap();
    {
        let mut ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
        let mut bad_epoch = ws_lock.binding().clone();
        assert!(matches!(
            ws_lock.replace_binding(bad_epoch.clone()),
            Err(Error::Config(_))
        ));
        bad_epoch.binding_epoch = 2;
        bad_epoch.endpoint = "/srv/moved-board.git".to_owned();
        bad_epoch.ssh_command = Some("ssh -F /dev/null".to_owned());
        ws_lock.replace_binding(bad_epoch).unwrap();
        assert_eq!(ws_lock.binding().binding_epoch, 2);
    }
    let reloaded = peer.lock_transport(Deadline::Never, None).unwrap();
    assert_eq!(reloaded.binding().binding_epoch, 2);
    assert_eq!(reloaded.binding().endpoint, "/srv/moved-board.git");
    drop(reloaded);

    // Replacing the lock file on disk causes verify_path to return NotJoined.
    let lock_path = store.dir().join(layout::LOCK);
    std::fs::remove_file(&lock_path).unwrap();
    assert!(matches!(
        peer.lock_ws(Deadline::Never, None),
        Err(Error::NotJoined(_))
    ));

    // Reopening with a mismatched generation fails with NotJoined.
    assert!(matches!(
        BoardStore::open(Arc::clone(&settings), store.dir_name(), "0000000000000000"),
        Err(Error::NotJoined(_))
    ));
}

#[test]
fn leave_retains_store_and_reattaches_alias() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = test_settings(tmp.path());
    let binding = sample_binding(
        "board-0195a3f1abcd",
        DEFAULT_BOARD_REF,
        "1234567890abcdef",
        ObjectFormat::Sha256,
    );
    let meta = BoardMeta {
        last_sync: Some("2026-12-16T20:00:00Z".to_owned()),
        published_state: Some(PublishedState::empty_for(&binding)),
    };
    let InstallOutcome::Installed(_store) = install_board(
        &settings,
        &binding,
        &meta,
        "company",
        SetDefault::MakeDefaultIfFirst,
    ) else {
        panic!("expected Installed");
    };

    // Plain leave unregisters alias and clears default while retaining store.
    leave_alias(&settings, "company", Deadline::Never, None).unwrap();
    let reg = BoardRegistry::read_and_cleanup(&settings).unwrap();
    assert!(reg.default.is_none());
    assert!(reg.boards.is_empty());
    let retained = list_retained_stores(&settings).unwrap();
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0].0, binding.dir_name());

    // Installing again discovers the retained store; reattach restores alias cleanly.
    let fresh_binding = sample_binding(
        "board-0195a3f1abcd",
        DEFAULT_BOARD_REF,
        "fedcba0987654321",
        ObjectFormat::Sha256,
    );
    let InstallOutcome::RetainedStoreExists { dir, .. } = install_board(
        &settings,
        &fresh_binding,
        &meta,
        "company",
        SetDefault::MakeDefault,
    ) else {
        panic!("expected RetainedStoreExists");
    };
    assert_eq!(dir, binding.dir_name());
    reattach_retained_store(
        Arc::clone(&settings),
        ReattachRequest {
            dir_name: &binding.dir_name(),
            expected_generation: &binding.generation,
            alias: "company",
            alias_handle: None,
            set_default: SetDefault::MakeDefault,
            deadline: Deadline::Never,
            cancel: None,
        },
    )
    .unwrap();
    let reg = BoardRegistry::read_and_cleanup(&settings).unwrap();
    assert_eq!(reg.default.as_deref(), Some("company"));
    assert!(reg.boards.contains_key("company"));
}

fn install_published_sha256_board(
    settings: &Arc<Settings>,
    seg_bytes: &[u8],
) -> (BoardBinding, Box<BoardStore>, std::path::PathBuf, Oid) {
    let binding = sample_binding(
        "board-0195a3f1abcd",
        DEFAULT_BOARD_REF,
        "1234567890abcdef",
        ObjectFormat::Sha256,
    );
    let seg_oid = git_blob_oid(ObjectFormat::Sha256, seg_bytes).unwrap();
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
    let InstallOutcome::Installed(store) = install_board(
        settings,
        &binding,
        &meta,
        "company",
        SetDefault::MakeDefaultIfFirst,
    ) else {
        panic!("expected Installed");
    };
    let seg_dir = store.dir().join(layout::EVENTS).join("a1b2c3d4");
    std::fs::create_dir_all(&seg_dir).unwrap();
    std::fs::write(seg_dir.join("000000.jsonl"), seg_bytes).unwrap();
    (binding, store, seg_dir, seg_oid)
}

#[test]
fn forget_enforces_aliases_artifacts_segment_digests_and_lock_deadline() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = test_settings(tmp.path());
    let seg_bytes = b"{\"v\":2,\"id\":\"0195a3f1\"}\n";
    let (binding, store, seg_dir, seg_oid) = install_published_sha256_board(&settings, seg_bytes);
    let seg_path = seg_dir.join("000000.jsonl");

    // Active alias cannot be forgotten via StoreHash; multiple aliases on same dir also block forget.
    let assert_safe_forget_err = |target: ForgetTarget<'_>| {
        assert!(matches!(
            forget_board(&settings, target, ForceMode::Safe, Deadline::Never, None),
            Err(Error::Config(_))
        ));
    };
    assert_safe_forget_err(ForgetTarget::StoreHash(&binding.store_id));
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
    assert_safe_forget_err(ForgetTarget::Alias("company"));
    leave_alias(&settings, "mirror", Deadline::Never, None).unwrap();

    // Recovery artifacts block safe forget: uncertain-push.json, .rekey-*, *.fork-*, *.torn-*.
    let uncertain = UncertainPush {
        binding_epoch: 1,
        endpoint: binding.endpoint.clone(),
        fetched_tip: None,
        commit_oid: seg_oid,
        commit_published: PublishedState::empty_for(&binding),
    };
    uncertain.write(store.dir(), &settings.failpoints).unwrap();
    assert_safe_forget_err(ForgetTarget::Alias("company"));
    UncertainPush::clear(store.dir(), &settings.failpoints).unwrap();

    let rekey_dir = store.dir().join(".rekey-11223344");
    std::fs::create_dir_all(&rekey_dir).unwrap();
    assert_safe_forget_err(ForgetTarget::Alias("company"));
    std::fs::remove_dir_all(&rekey_dir).unwrap();

    for artifact in ["000000.jsonl.fork-123", "000000.jsonl.torn-123"] {
        let p = seg_dir.join(artifact);
        std::fs::write(&p, b"{}\n").unwrap();
        assert_safe_forget_err(ForgetTarget::Alias("company"));
        std::fs::remove_file(&p).unwrap();
    }

    // Unrepaired tail and same-length modified OID block safe forget.
    for bad in [
        b"{\"v\":2,\"id\":\"0195a3f1\"}".as_slice(),
        b"{\"v\":2,\"id\":\"0195a3f2\"}\n",
    ] {
        std::fs::write(&seg_path, bad).unwrap();
        assert_safe_forget_err(ForgetTarget::Alias("company"));
    }
    std::fs::write(&seg_path, seg_bytes).unwrap();

    // Held transport.lock times out cleanly instead of blocking forever.
    let held = store.lock_transport(Deadline::Never, None).unwrap();
    let short = Deadline::At(Instant::now() + Duration::from_millis(40));
    let timed = forget_board(
        &settings,
        ForgetTarget::Alias("company"),
        ForceMode::Safe,
        short,
        None,
    );
    assert!(matches!(timed, Err(Error::Timeout)));
    drop(held);

    // All guards satisfied: safe forget succeeds and removes both alias and directory.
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
fn force_forget_handles_damaged_store_and_retired_dirs_sweep_on_read() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = test_settings(tmp.path());
    let binding = sample_binding(
        "board-0195a3f1abcd",
        DEFAULT_BOARD_REF,
        "abcdef0123456789",
        ObjectFormat::Sha1,
    );
    let InstallOutcome::Installed(store) = install_board(
        &settings,
        &binding,
        &BoardMeta::default(),
        "broken",
        SetDefault::MakeDefaultIfFirst,
    ) else {
        panic!("expected Installed");
    };
    // Corrupt binding.json and add unpublished segment; ForceMode::Force still cleans it up.
    std::fs::write(store.dir().join(layout::BOARD_BINDING), b"{corrupt").unwrap();
    let seg_dir = store.dir().join(layout::EVENTS).join("a1b2c3d4");
    std::fs::create_dir_all(&seg_dir).unwrap();
    std::fs::write(seg_dir.join("000000.jsonl"), b"{\"v\":2}\n").unwrap();

    forget_board(
        &settings,
        ForgetTarget::Alias("broken"),
        ForceMode::Force,
        Deadline::Never,
        None,
    )
    .unwrap();
    assert!(!store.dir().exists());

    // Simulate a leftover `.retired-*` directory: read_and_cleanup skips while locked, sweeps when free.
    let boards_dir = boards_root(&settings).unwrap();
    let retired = boards_dir.join(".retired-0000111122223333-4444555566667777");
    std::fs::create_dir_all(&retired).unwrap();
    let reg_lock_path = boards_dir.join(layout::BOARD_REGISTRY_LOCK);
    let held =
        LockedFile::open_until(&reg_lock_path, LockCreate::Create, Deadline::Never, None).unwrap();
    let _ = BoardRegistry::read_and_cleanup(&settings).unwrap();
    assert!(retired.exists());
    drop(held);
    let _ = BoardRegistry::read_and_cleanup(&settings).unwrap();
    assert!(!retired.exists());
}

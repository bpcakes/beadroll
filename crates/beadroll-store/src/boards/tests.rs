use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Arc;

use beadroll_core::board::{
    BOARD_FORMAT, BOARD_KIND_CURRENT, BoardJournal, BoardProjection, DEFAULT_BOARD_PREFIX,
    DEFAULT_BOARD_REF, board_store_id,
};
use beadroll_core::id::ReplicaId;
use beadroll_git::{Deadline, ObjectFormat, Oid};

use super::*;
use crate::discover::workspaces_named;
use crate::error::Error;
use crate::history::history;
use crate::journal::{append_events, repair_tail, write_attempt_file};
use crate::layout;
use crate::projection::{projection, projection_replayed};
use crate::recap::home_stores;
use crate::settings::Settings;
use crate::testing::failpoints;

pub(super) fn locked_projection(lock: &BoardWsLock<'_>) -> BoardProjection {
    load_board_projection_locked_into(lock, &mut BoardJournal::new())
        .unwrap()
        .0
}

pub(super) fn test_settings(home: &Path) -> Arc<Settings> {
    test_settings_with_failpoints(home, None)
}

pub(super) fn test_settings_with_failpoints(home: &Path, spec: Option<&str>) -> Arc<Settings> {
    let vars = BTreeMap::from([(OsString::from("BEAD_HOME"), home.as_os_str().to_owned())]);
    let mut settings = Settings::from_process(
        vars,
        Some(home.to_path_buf()),
        home.as_os_str().to_owned(),
        home.to_path_buf(),
        &|_| None,
    )
    .unwrap();
    if let Some(spec) = spec {
        settings.failpoints = Arc::new(failpoints(spec));
    }
    Arc::new(settings)
}

pub(super) fn sample_binding(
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

pub(super) fn try_install_board(
    settings: &Arc<Settings>,
    workspace: &str,
    ref_name: &str,
    format: ObjectFormat,
    meta: &BoardMeta,
    alias: &str,
    set_default: SetDefault,
) -> Result<(BoardBinding, InstallOutcome), Error> {
    let staged = StagedBoardDir::begin(settings, Deadline::Never, None)?;
    let binding = sample_binding(workspace, ref_name, staged.generation(), format);
    let outcome = staged.install(
        Arc::clone(settings),
        InstallRequest {
            binding: &binding,
            meta,
            alias: AliasChoice::Explicit(alias),
            alias_handle: None,
            set_default,
            deadline: Deadline::Never,
            cancel: None,
        },
    )?;
    Ok((binding, outcome))
}

pub(super) fn install_team_board(settings: &Arc<Settings>) -> (BoardBinding, Box<BoardStore>) {
    install_team_board_with_default(settings, SetDefault::MakeDefaultIfFirst)
}

pub(super) fn install_team_board_with_default(
    settings: &Arc<Settings>,
    set_default: SetDefault,
) -> (BoardBinding, Box<BoardStore>) {
    install_board(
        settings,
        "board-0195a3f1abcd",
        DEFAULT_BOARD_REF,
        ObjectFormat::Sha1,
        &BoardMeta::default(),
        "team",
        set_default,
    )
}

pub(super) fn install_board(
    settings: &Arc<Settings>,
    workspace: &str,
    ref_name: &str,
    format: ObjectFormat,
    meta: &BoardMeta,
    alias: &str,
    set_default: SetDefault,
) -> (BoardBinding, Box<BoardStore>) {
    let (binding, outcome) = try_install_board(
        settings,
        workspace,
        ref_name,
        format,
        meta,
        alias,
        set_default,
    )
    .unwrap();
    let InstallOutcome::Installed { store, .. } = outcome else {
        panic!("expected Installed");
    };
    (binding, store)
}

#[test]
fn binding_meta_and_uncertain_push_round_trip_u64_max_and_reject_bad_files() {
    let dir = tempfile::tempdir().unwrap();
    let fp = crate::Failpoints::default();
    let mut binding = sample_binding(
        "board-0195a3f1abcd",
        DEFAULT_BOARD_REF,
        "1111222233334444",
        ObjectFormat::Sha1,
    );
    binding.ssh_command = Some("ssh -i /keys/board".to_owned());
    for epoch in [u64::MAX, (i64::MAX as u64) + 1] {
        binding.binding_epoch = epoch;
        binding.write_existing(dir.path(), &fp).unwrap();
        assert_eq!(
            BoardBinding::read(dir.path()).unwrap(),
            Some(binding.clone())
        );
    }

    let mut bad = binding.clone();
    bad.ssh_command = Some("ssh\n-oProxyCommand=bad".to_owned());
    assert!(matches!(bad.validate(), Err(Error::Config(_))));

    // Size-cap check rejects oversized binding BEFORE writing.
    let mut oversized = binding.clone();
    oversized.remote = format!("/{}", "a".repeat(70_000));
    assert!(matches!(
        oversized.write_existing(dir.path(), &fp),
        Err(Error::Config(_))
    ));

    // Non-creating writer rejects missing parent directory without creating it.
    let missing = dir.path().join("does-not-exist");
    assert!(binding.write_existing(&missing, &fp).is_err());
    assert!(!missing.exists());

    // BoardMeta uses compact JSON and preserves empty `segments:{}` plus full u64 lengths.
    let meta_empty = BoardMeta {
        last_sync: Some("2026-12-16T20:00:00Z".to_owned()),
        published_state: Some(PublishedState::empty_for(&binding)),
    };
    meta_empty.write_existing(dir.path(), &fp).unwrap();
    let raw_meta = std::fs::read_to_string(dir.path().join(layout::META)).unwrap();
    assert!(raw_meta.contains("\"segments\":{}"));
    assert_eq!(BoardMeta::read(dir.path()).unwrap(), meta_empty);

    let oid = Oid::parse(&"ab".repeat(20)).unwrap();
    let mut ps = PublishedState::empty_for(&binding);
    ps.segments.insert(
        "events/a1b2c3d4/000000.jsonl".to_owned(),
        SegmentDigest {
            len: (i64::MAX as u64) + 7,
            oid: oid.clone(),
        },
    );
    let uncertain = UncertainPush {
        binding_epoch: u64::MAX,
        endpoint: binding.endpoint,
        fetched_tip: None,
        commit_oid: oid,
        commit_published: ps,
    };
    uncertain.write_existing(dir.path(), &fp).unwrap();
    assert_eq!(UncertainPush::read(dir.path()).unwrap(), Some(uncertain));
    UncertainPush::clear_existing(dir.path(), &fp).unwrap();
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
fn registry_rejects_invalid_handles_and_dangling_default_before_mutating_disk() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = test_settings(tmp.path());
    for bad_handle in [
        "",
        "all",
        "Georg",
        "bad handle",
        "name-",
        "name.",
        "alice\nbob",
        "alice\x00",
    ] {
        let staged = StagedBoardDir::begin(&settings, Deadline::Never, None).unwrap();
        let binding = sample_binding(
            "board-0195a3f1abcd",
            DEFAULT_BOARD_REF,
            staged.generation(),
            ObjectFormat::Sha1,
        );
        let res = staged.install(
            Arc::clone(&settings),
            InstallRequest {
                binding: &binding,
                meta: &BoardMeta::default(),
                alias: AliasChoice::Explicit("company"),
                alias_handle: Some(bad_handle.to_owned()),
                set_default: SetDefault::MakeDefaultIfFirst,
                deadline: Deadline::Never,
                cancel: None,
            },
        );
        assert!(matches!(res, Err(Error::Config(_))));
    }
    assert!(
        BoardRegistry::read_and_cleanup(&settings)
            .unwrap()
            .boards
            .is_empty()
    );

    // Direct registry save rejects dangling default alias too.
    let reg_lock = BoardRegistryLock::acquire(&settings, Deadline::Never, None).unwrap();
    let bad_reg = BoardRegistry {
        default: Some("missing".to_owned()),
        ..BoardRegistry::default()
    };
    assert!(matches!(
        reg_lock.save(&bad_reg, &settings.failpoints),
        Err(Error::Config(_))
    ));
}

#[test]
fn staging_enforces_minted_generation_permissions_and_unique_active_boards() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = test_settings(tmp.path());

    // Passing a mismatched (caller-invented) generation is rejected.
    let mismatch_staged = StagedBoardDir::begin(&settings, Deadline::Never, None).unwrap();
    let wrong_gen = sample_binding(
        "board-0195a3f1abcd",
        DEFAULT_BOARD_REF,
        "0000000000000000",
        ObjectFormat::Sha1,
    );
    assert!(matches!(
        mismatch_staged.install(
            Arc::clone(&settings),
            InstallRequest {
                binding: &wrong_gen,
                meta: &BoardMeta::default(),
                alias: AliasChoice::Explicit("bad"),
                alias_handle: None,
                set_default: SetDefault::Keep,
                deadline: Deadline::Never,
                cancel: None,
            }
        ),
        Err(Error::Config(_))
    ));

    // Install with minted generation and verify 0700/0600 permissions + tracker scanner isolation.
    let live = StagedBoardDir::begin(&settings, Deadline::Never, None).unwrap();
    let binding = sample_binding(
        "board-0195a3f1abcd",
        DEFAULT_BOARD_REF,
        live.generation(),
        ObjectFormat::Sha1,
    );
    let meta = BoardMeta {
        last_sync: None,
        published_state: Some(PublishedState::empty_for(&binding)),
    };
    let InstallOutcome::Installed { store, .. } = live
        .install(
            Arc::clone(&settings),
            InstallRequest {
                binding: &binding,
                meta: &meta,
                alias: AliasChoice::Explicit("company"),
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
    assert!(home_stores(&settings).unwrap().is_empty());
    assert!(
        workspaces_named(&settings, OsStr::new("company"), "other")
            .unwrap()
            .is_empty()
    );

    // Duplicate alias or duplicate active (workspace, ref_name) is rejected.
    for alias in ["company", "second"] {
        assert!(matches!(
            try_install_board(
                &settings,
                "board-0195a3f1abcd",
                DEFAULT_BOARD_REF,
                ObjectFormat::Sha1,
                &meta,
                alias,
                SetDefault::Keep,
            ),
            Err(Error::Config(_))
        ));
    }
}

#[test]
fn board_store_rejects_tracker_mutators_and_lock_inversions() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = test_settings(tmp.path());
    let (_, store) = install_team_board(&settings);
    assert!(store.workspace().lock().is_err());
    assert!(store.workspace().save_meta(&[]).is_err());
    assert!(store.workspace().drop_remembered_origin().is_err());
    assert!(store.workspace().ref_name().is_err());
    assert!(
        append_events(
            store.workspace(),
            ReplicaId::parse("a1b2c3d4").unwrap(),
            Vec::<beadroll_core::json::Value>::new(),
        )
        .is_err()
    );
    // Write a real torn segment so repair_tail's guard is exercised (not ENOENT).
    let seg_dir = store.dir().join(layout::EVENTS).join("a1b2c3d4");
    std::fs::create_dir_all(&seg_dir).unwrap();
    let torn_seg = seg_dir.join("000000.jsonl");
    std::fs::write(&torn_seg, b"{\"v\":2").unwrap();
    assert!(repair_tail(store.workspace(), &torn_seg).is_err());
    assert_eq!(std::fs::read(&torn_seg).unwrap(), b"{\"v\":2");
    let dummy_attempt = store.dir().join(layout::PENDING).join("1.json");
    assert!(write_attempt_file(store.workspace(), &dummy_attempt, &[]).is_err());
    assert!(!store.dir().join(layout::PENDING).exists());
    assert!(projection(store.workspace()).is_err());
    assert!(projection_replayed(store.workspace()).is_err());
    assert!(history(store.workspace()).is_err());
    {
        let _t = store.lock_transport(Deadline::Never, None).unwrap();
        assert!(store.lock_transport(Deadline::Never, None).is_err());
    }
    {
        let _w = store.lock_ws(Deadline::Never, None).unwrap();
        assert!(store.lock_transport(Deadline::Never, None).is_err());
    }
}

#[test]
fn board_store_replaces_binding_under_transport_fence_and_detects_unlinked_locks() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = test_settings(tmp.path());
    let (_, store) = install_team_board(&settings);
    let peer = BoardStore::open_alias(Arc::clone(&settings), "team").unwrap();
    {
        let mut t_lock = store.lock_transport(Deadline::Never, None).unwrap();
        let mut ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
        let mut bad_epoch = ws_lock.binding().clone();
        assert!(matches!(
            ws_lock.replace_binding(&mut t_lock, bad_epoch.clone()),
            Err(Error::Config(_))
        ));
        bad_epoch.binding_epoch = 2;
        bad_epoch.object_format = ObjectFormat::Sha256;
        assert!(matches!(
            ws_lock.replace_binding(&mut t_lock, bad_epoch),
            Err(Error::Config(_))
        ));
        let mut good = ws_lock.binding().clone();
        good.binding_epoch = 2;
        good.endpoint = "/srv/moved-board.git".to_owned();
        good.ssh_command = Some("ssh -F /dev/null".to_owned());
        ws_lock.replace_binding(&mut t_lock, good).unwrap();
        assert_eq!(ws_lock.binding().binding_epoch, 2);
        assert_eq!(t_lock.binding().binding_epoch, 2);
        assert_eq!(t_lock.binding().endpoint, "/srv/moved-board.git");
    }
    let reloaded = peer.lock_transport(Deadline::Never, None).unwrap();
    assert_eq!(reloaded.binding().binding_epoch, 2);
    assert_eq!(reloaded.binding().endpoint, "/srv/moved-board.git");
    drop(reloaded);

    // Post-rename dir-flush error on replace_binding still updates both guard snapshots.
    let fp_flush =
        test_settings_with_failpoints(tmp.path(), Some("dir-flush:binding.json=errno(EIO)"));
    let flushed_store = BoardStore::open_alias(fp_flush, "team").unwrap();
    {
        let mut t_lock = flushed_store.lock_transport(Deadline::Never, None).unwrap();
        let mut ws_lock = flushed_store.lock_ws(Deadline::Never, None).unwrap();
        let mut next = ws_lock.binding().clone();
        next.binding_epoch = 3;
        next.endpoint = "/srv/third-board.git".to_owned();
        assert!(ws_lock.replace_binding(&mut t_lock, next).is_err());
        assert_eq!(ws_lock.binding().binding_epoch, 3);
        assert_eq!(t_lock.binding().binding_epoch, 3);
        assert_eq!(t_lock.binding().endpoint, "/srv/third-board.git");
    }

    // Missing binding.json on an active alias blocks installing a duplicate store for the same board.
    std::fs::remove_file(store.dir().join(layout::BOARD_BINDING)).unwrap();
    assert!(matches!(
        try_install_board(
            &settings,
            "board-0195a3f1abcd",
            DEFAULT_BOARD_REF,
            ObjectFormat::Sha1,
            &BoardMeta::default(),
            "dup",
            SetDefault::Keep,
        ),
        Err(Error::Config(_))
    ));

    let remove_lock = |name: &str, kind: &str| {
        let path = store.dir().join(name);
        std::fs::remove_file(&path).unwrap();
        Error::NotJoined(format!("board {kind} lock is gone: {}", path.display()))
    };
    let gone = remove_lock(layout::LOCK, "store");
    assert_eq!(peer.lock_ws(Deadline::Never, None).unwrap_err(), gone);
    let mismatch = BoardStore::open(Arc::clone(&settings), store.dir_name(), "0000000000000000");
    assert!(matches!(mismatch, Err(Error::NotJoined(_))));

    let gone = remove_lock(layout::BOARD_TRANSPORT_LOCK, "transport");
    let err = peer.lock_transport(Deadline::Never, None).unwrap_err();
    assert_eq!(err, gone);
}

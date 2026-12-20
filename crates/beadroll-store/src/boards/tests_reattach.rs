use std::collections::BTreeMap;
use std::sync::Arc;

use beadroll_core::board::DEFAULT_BOARD_REF;
use beadroll_git::{Deadline, ObjectFormat, Oid};

use super::tests::{install_board, install_team_board, test_settings};
use super::*;
use crate::error::Error;
use crate::layout;

fn retained_board(settings: &Arc<Settings>, meta: &BoardMeta) -> (BoardBinding, Box<BoardStore>) {
    let installed = install_board(
        settings,
        "board-0195a3f1abcd",
        DEFAULT_BOARD_REF,
        ObjectFormat::Sha256,
        meta,
        "company",
        SetDefault::MakeDefaultIfFirst,
    );
    leave_alias(settings, "company", Deadline::Never, None).unwrap();
    installed
}

fn reattach_request<'a>(
    dir_name: &'a str,
    expected_binding: &'a BoardBinding,
    rebind: Option<ReattachRebind<'a>>,
) -> ReattachRequest<'a> {
    ReattachRequest {
        dir_name,
        expected_binding,
        rebind,
        alias: AliasChoice::Explicit("company"),
        alias_handle: None,
        set_default: SetDefault::MakeDefault,
        deadline: Deadline::Never,
        cancel: None,
    }
}

fn write_dummy_uncertain(store: &BoardStore, binding: &BoardBinding, oid: Oid) {
    let ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
    ws_lock
        .write_uncertain_push(&UncertainPush {
            binding_epoch: 1,
            endpoint: binding.endpoint.clone(),
            fetched_tip: None,
            commit_oid: oid,
            commit_published: PublishedState::empty_for(binding),
        })
        .unwrap();
}

#[test]
fn staging_sweeps_generated_abandoned_dirs_and_preserves_live_and_user_dirs() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = test_settings(tmp.path());
    let boards_dir = boards_root(&settings).unwrap();

    let live = StagedBoardDir::begin(&settings, Deadline::Never, None).unwrap();
    let live_path = live.path().to_path_buf();
    let abandoned = boards_dir.join(".tmp-deadbeefcafebabe");
    std::fs::create_dir_all(&abandoned).unwrap();
    std::fs::write(abandoned.join(layout::BOARD_OWNER_LOCK), b"").unwrap();
    let no_lock_abandoned = boards_dir.join(".tmp-0011223344556677");
    std::fs::create_dir_all(&no_lock_abandoned).unwrap();
    let populated_lockless = boards_dir.join(".tmp-8899aabbccddeeff");
    std::fs::create_dir_all(&populated_lockless).unwrap();
    std::fs::write(populated_lockless.join("keep"), b"data").unwrap();
    let user_tmp = boards_dir.join(".tmp-recovery");
    let user_retired = boards_dir.join(".retired-backup");
    std::fs::create_dir_all(&user_tmp).unwrap();
    std::fs::create_dir_all(&user_retired).unwrap();

    let third = StagedBoardDir::begin(&settings, Deadline::Never, None).unwrap();
    let third_path = third.path().to_path_buf();
    assert!(!abandoned.exists());
    assert!(!no_lock_abandoned.exists());
    assert!(populated_lockless.join("keep").exists());
    assert!(live_path.exists());
    assert!(user_tmp.exists());
    assert!(user_retired.exists());
    drop(third);
    assert!(!third_path.exists());
    drop(live);
    assert!(!live_path.exists());
}

#[test]
fn leave_retains_store_reports_corrupt_entries_and_reattaches_with_rebind_and_stale_checks() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = test_settings(tmp.path());
    let (binding, store) = retained_board(
        &settings,
        &BoardMeta {
            last_sync: Some("2026-12-16T20:00:00Z".to_owned()),
            published_state: None,
        },
    );
    assert!(
        BoardRegistry::read_and_cleanup(&settings)
            .unwrap()
            .boards
            .is_empty()
    );

    let bad_name = "0011223344556677-8899aabbccddeeff";
    let corrupt_dir = boards_root(&settings).unwrap().join(bad_name);
    std::fs::create_dir_all(&corrupt_dir).unwrap();
    std::fs::write(corrupt_dir.join(layout::BOARD_BINDING), b"{bad").unwrap();
    let retained = list_retained_stores(&settings).unwrap();
    assert_eq!(retained.len(), 2);
    assert!(
        retained
            .iter()
            .any(|r| r.dir == binding.dir_name() && r.binding.is_ok())
    );
    assert!(
        retained
            .iter()
            .any(|r| r.dir == bad_name && r.binding.is_err())
    );

    write_dummy_uncertain(&store, &binding, Oid::parse(&"cd".repeat(32)).unwrap());
    let run_reattach = |expected: &BoardBinding, rebind: Option<ReattachRebind<'_>>| {
        reattach_retained_store(
            Arc::clone(&settings),
            reattach_request(&binding.dir_name(), expected, rebind),
        )
    };
    assert!(matches!(
        run_reattach(
            &binding,
            Some(ReattachRebind {
                remote: "/srv/new.git",
                endpoint: "/srv/new.git",
                ssh_command: None,
                published_state: None,
                force_uncertain: ForceMode::Safe,
            }),
        ),
        Err(Error::Config(_))
    ));
    let mut stale_expected = binding.clone();
    stale_expected.binding_epoch = 99;
    assert!(matches!(
        run_reattach(&stale_expected, None).unwrap(),
        ReattachOutcome::StaleBinding { .. }
    ));
    let ReattachOutcome::Attached {
        store: reattached, ..
    } = run_reattach(
        &binding,
        Some(ReattachRebind {
            remote: "/srv/new.git",
            endpoint: "/srv/new.git",
            ssh_command: Some("ssh -i /keys/new"),
            published_state: None,
            force_uncertain: ForceMode::Force,
        }),
    )
    .unwrap()
    else {
        panic!("expected Attached");
    };
    let b = reattached.initial_binding();
    assert_eq!(
        (
            b.binding_epoch,
            b.endpoint.as_str(),
            b.ssh_command.as_deref()
        ),
        (2, "/srv/new.git", Some("ssh -i /keys/new"))
    );
    assert_eq!(UncertainPush::read(reattached.dir()).unwrap(), None);
    assert_eq!(BoardMeta::read(reattached.dir()).unwrap().last_sync, None);
}

#[test]
fn reattach_checks_alias_and_active_board_conflicts_before_waiting_on_the_store() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = test_settings(tmp.path());
    let (binding, store) = install_team_board(&settings);
    let registry = boards_root(&settings).unwrap().join(layout::BOARD_REGISTRY);
    let before = std::fs::read(&registry).unwrap();
    let _transport = store.lock_transport(Deadline::Never, None).unwrap();
    for (alias, handle, expected) in [
        (
            "bad alias",
            Some("all"),
            r#"invalid board alias "bad alias""#,
        ),
        (
            "team",
            Some("all"),
            r#"board alias handle: invalid board handle "all""#,
        ),
        ("team", None, r#"board alias "team" is already registered"#),
        (
            "other",
            None,
            r#"board is already joined under alias "team""#,
        ),
    ] {
        let err = reattach_retained_store(
            Arc::clone(&settings),
            ReattachRequest {
                alias: AliasChoice::Explicit(alias),
                alias_handle: handle.map(str::to_owned),
                ..reattach_request(store.dir_name(), &binding, None)
            },
        )
        .unwrap_err();
        assert!(
            matches!(&err, Error::Config(message) if message == expected),
            "{err}"
        );
        assert_eq!(std::fs::read(&registry).unwrap(), before);
    }
}

#[test]
fn reattach_validates_before_mutating_and_updates_published_state_without_endpoint_change() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = test_settings(tmp.path());
    let (binding, store) = retained_board(&settings, &BoardMeta::default());

    let bad_pin = PublishedState::empty_for(&binding);
    let run = |rebind: ReattachRebind<'_>| {
        reattach_retained_store(
            Arc::clone(&settings),
            reattach_request(&binding.dir_name(), &binding, Some(rebind)),
        )
    };
    assert!(matches!(
        run(ReattachRebind {
            remote: "/srv/new.git",
            endpoint: "/srv/new.git",
            ssh_command: None,
            published_state: Some(bad_pin),
            force_uncertain: ForceMode::Force,
        }),
        Err(Error::Config(_))
    ));
    assert_eq!(
        BoardBinding::read(store.dir())
            .unwrap()
            .unwrap()
            .binding_epoch,
        1
    );

    let meta_path = store.dir().join(layout::META);
    let prev_meta = std::fs::read(&meta_path).unwrap();
    std::fs::write(&meta_path, b"{corrupt").unwrap();
    assert!(matches!(
        run(ReattachRebind {
            remote: "/srv/new.git",
            endpoint: "/srv/new.git",
            ssh_command: None,
            published_state: None,
            force_uncertain: ForceMode::Force,
        }),
        Err(Error::Config(_))
    ));
    assert_eq!(
        BoardBinding::read(store.dir())
            .unwrap()
            .unwrap()
            .binding_epoch,
        1
    );
    std::fs::write(&meta_path, prev_meta).unwrap();
}

#[test]
fn reattach_preflights_uncertain_push_and_updates_published_state_on_same_endpoint() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = test_settings(tmp.path());
    let (binding, store) = retained_board(&settings, &BoardMeta::default());
    let run = |rebind: Option<ReattachRebind<'_>>| {
        reattach_retained_store(
            Arc::clone(&settings),
            reattach_request(&binding.dir_name(), &binding, rebind),
        )
    };

    // Non-regular uncertain-push.json (directory) fails with Io error BEFORE mutating meta.json or binding.json.
    let bad_marker = store.dir().join(layout::BOARD_UNCERTAIN_PUSH);
    std::fs::create_dir_all(&bad_marker).unwrap();
    let before_meta = BoardMeta::read(store.dir()).unwrap();
    let bad_err = run(Some(ReattachRebind {
        remote: "/srv/new.git",
        endpoint: "/srv/new.git",
        ssh_command: None,
        published_state: None,
        force_uncertain: ForceMode::Force,
    }))
    .unwrap_err();
    assert!(
        bad_err.to_string().contains("not a regular file"),
        "{bad_err}"
    );
    assert_eq!(BoardMeta::read(store.dir()).unwrap(), before_meta);
    assert_eq!(
        BoardBinding::read(store.dir())
            .unwrap()
            .unwrap()
            .binding_epoch,
        1
    );
    std::fs::remove_dir(&bad_marker).unwrap();

    // Stale-epoch uncertain-push.json fails Safe reattach with BOTH rebind: Some(same) and rebind: None.
    {
        let ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
        ws_lock
            .write_uncertain_push(&UncertainPush {
                binding_epoch: 99,
                endpoint: binding.endpoint.clone(),
                fetched_tip: None,
                commit_oid: Oid::parse(&"ef".repeat(32)).unwrap(),
                commit_published: PublishedState::empty_for(&binding),
            })
            .unwrap();
    }
    assert!(matches!(
        run(Some(ReattachRebind {
            remote: &binding.remote,
            endpoint: &binding.endpoint,
            ssh_command: binding.ssh_command.as_deref(),
            published_state: None,
            force_uncertain: ForceMode::Safe,
        })),
        Err(Error::Config(_))
    ));
    assert!(matches!(run(None), Err(Error::Config(_))));
    store
        .lock_ws(Deadline::Never, None)
        .unwrap()
        .clear_uncertain_push()
        .unwrap();

    write_dummy_uncertain(&store, &binding, Oid::parse(&"cd".repeat(32)).unwrap());
    let marker = UncertainPush::read(store.dir()).unwrap().unwrap();
    let fresh_pin = PublishedState::empty_for(&binding);
    let ReattachOutcome::Attached {
        store: reattached, ..
    } = run(Some(ReattachRebind {
        remote: &binding.remote,
        endpoint: &binding.endpoint,
        ssh_command: binding.ssh_command.as_deref(),
        published_state: Some(fresh_pin.clone()),
        force_uncertain: ForceMode::Safe,
    }))
    .unwrap()
    else {
        panic!("expected Attached");
    };
    assert_eq!(UncertainPush::read(reattached.dir()).unwrap(), Some(marker));
    assert_eq!(
        BoardMeta::read(reattached.dir()).unwrap().published_state,
        Some(fresh_pin)
    );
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

use beadroll_core::board::{BOARD_KIND_DRAFT, DEFAULT_BOARD_PREFIX, DEFAULT_BOARD_REF};
use beadroll_git::{Deadline, ObjectFormat};
use beadroll_store::{BoardStore, PublishedPin, PublishedState, SetDefault, UncertainPush, layout};
use beadroll_sync::{BoardInitRequest, init_board};
use beadroll_test_support::{Json, git, path_text};

use super::{append_local_thread_at, board_settings, make_bare_remote};

#[test]
fn board_config_guards_uncertain_push_noop_ssh_invalid_board_and_broken_ambient_store() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-config-safety");
    let work = root.join("work");
    let home = root.join("home");
    std::fs::create_dir_all(&work).unwrap();
    let remote = make_bare_remote(&root, "cfg-safety.git", ObjectFormat::Sha1);
    let remote_str = path_text(&remote);

    let init = sandbox
        .cmd(["board", "init", "--remote", remote_str, "--alias", "alpha"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    let dir_name = init["dir"].as_str().unwrap().to_owned();
    let tip = init["tip"].as_str().unwrap().to_owned();

    // Clearing an already-unset ssh_command is a no-op and does not bump binding_epoch.
    let noop = sandbox
        .cmd(["board", "config", "--clear-ssh-command"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(noop["board"]["binding_epoch"].as_i64(), Some(1));

    // Plant an active uncertain-push.json and verify `config --ssh-command` refuses safely.
    let settings = board_settings(&home, &work);
    let store = BoardStore::open_alias(settings, "alpha").unwrap();
    let binding = store.read_verified_binding().unwrap();
    let uncertain = UncertainPush {
        binding_epoch: binding.binding_epoch,
        endpoint: binding.endpoint.clone(),
        fetched_tip: Some(beadroll_git::Oid::parse(&tip).unwrap()),
        commit_oid: beadroll_git::Oid::parse(&tip).unwrap(),
        commit_published: PublishedState {
            pin: PublishedPin::from_binding(&binding),
            segments: std::collections::BTreeMap::new(),
        },
    };
    let lock = store.lock_ws(beadroll_git::Deadline::Never, None).unwrap();
    lock.write_uncertain_push(&uncertain).unwrap();
    drop(lock);

    sandbox
        .cmd([
            "board",
            "config",
            "--ssh-command",
            "ssh -F /dev/null",
            "--json",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .run()
        .assert_exit(1)
        .assert_error_code("CONFIG");

    // Once uncertain-push.json is cleared, SSH config update re-pins meta so `sync` succeeds!
    std::fs::remove_file(
        home.join(".boards")
            .join(&dir_name)
            .join(layout::BOARD_UNCERTAIN_PUSH),
    )
    .unwrap();
    let updated = sandbox
        .cmd(["board", "config", "--ssh-command", "ssh -F /dev/null"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(updated["board"]["binding_epoch"].as_i64(), Some(2));

    let synced = sandbox
        .cmd(["board", "sync", "--board", "alpha"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(synced["publication"].as_str(), Some("confirmed"));
}

#[test]
fn board_config_rejects_missing_board_before_commit_and_keeps_machine_handle_independent() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-config-isolation");
    let work = root.join("work");
    let home = root.join("home");
    std::fs::create_dir_all(&work).unwrap();
    let remote = make_bare_remote(&root, "cfg-iso.git", ObjectFormat::Sha1);
    let remote_str = path_text(&remote);

    let init = sandbox
        .cmd(["board", "init", "--remote", remote_str, "--alias", "alpha"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    let dir_name = init["dir"].as_str().unwrap().to_owned();

    // Unset default first, then verify `--board missing --default alpha` does NOT mutate registry.
    sandbox
        .cmd(["board", "config", "--clear-default"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    sandbox
        .cmd([
            "board",
            "config",
            "--board",
            "missing",
            "--default",
            "alpha",
            "--json",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .run()
        .assert_exit(1)
        .assert_error_code("NOT_JOINED");
    let shown = sandbox
        .cmd(["board", "config"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(shown["default"], Json::Null);

    // Corrupt default board binding; machine-level `config --handle` still succeeds cleanly!
    std::fs::write(
        home.join(".boards").join(&dir_name).join("binding.json"),
        b"not json",
    )
    .unwrap();
    let set_handle = sandbox
        .cmd(["board", "config", "--handle", "georg"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .env("BEAD_BOARD", "alpha")
        .expect_json();
    assert_eq!(set_handle["handle"].as_str(), Some("georg"));
    assert_eq!(set_handle["board"], Json::Null);
}

#[test]
fn board_sync_failure_preserves_structured_publication_details() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-sync-fail-details");
    let work = root.join("work");
    let home = root.join("home");
    std::fs::create_dir_all(&work).unwrap();
    let remote = make_bare_remote(&root, "sync-fail.git", ObjectFormat::Sha1);
    let remote_str = path_text(&remote);

    sandbox
        .cmd(["board", "init", "--remote", remote_str, "--alias", "team"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    append_local_thread_at(
        &home,
        &work,
        "team",
        "general",
        "offline msg",
        1_765_000_000_000,
    );

    // Fail push reply so sync fails with Unknown publication and saves uncertain-push.json.
    let failed = sandbox
        .cmd(["board", "sync", "--board", "team", "--json"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .env("BEAD_FAILPOINTS", "push.reply=fail-reply")
        .run();
    failed.assert_exit(1);
    let err_doc = beadroll_test_support::parse_json(&failed.stderr).unwrap();
    assert_eq!(
        err_doc["error"]["details"]["publication"].as_str(),
        Some("unknown"),
        "{err_doc:?}"
    );
    assert_eq!(
        err_doc["error"]["details"]["alias"].as_str(),
        Some("team"),
        "{err_doc:?}"
    );
}

#[test]
fn frozen_format2_uses_refs_beads_board_rejects_draft_join_and_retires_draft_store_cleanly() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-format2-freeze");
    let work = root.join("work");
    let home_a = root.join("home-a");
    let home_b = root.join("home-b");
    std::fs::create_dir_all(&work).unwrap();
    let remote = make_bare_remote(&root, "company-board.git", ObjectFormat::Sha1);
    let remote_str = path_text(&remote);

    // Seed a disposable pre-freeze draft board on refs/beads/board-draft.
    let draft_settings = board_settings(&home_a, &work);
    let draft = init_board(
        draft_settings,
        BoardInitRequest {
            remote: remote_str.to_owned(),
            caller_cwd: work.clone(),
            alias: Some("draft".to_owned()),
            alias_handle: None,
            prefix: DEFAULT_BOARD_PREFIX.to_owned(),
            ref_name: "refs/beads/board-draft".to_owned(),
            kind: BOARD_KIND_DRAFT.to_owned(),
            object_format: Some(ObjectFormat::Sha1),
            ssh_command: None,
            set_default: SetDefault::Keep,
            lock_deadline: Deadline::Never,
        },
    )
    .unwrap();
    let draft_dir = draft.binding.dir_name();

    // New CLI `board init` defaults to refs/beads/board with frozen kind "board" without
    // colliding with the existing pre-freeze draft ref or store.
    let frozen = sandbox
        .cmd(["board", "init", "--remote", remote_str, "--alias", "prod"])
        .cwd(&work)
        .env("BEAD_HOME", &home_a)
        .expect_json();
    assert_eq!(frozen["ref_name"].as_str(), Some("refs/beads/board"));
    assert_eq!(frozen["kind"].as_str(), Some("board"));
    assert_eq!(DEFAULT_BOARD_REF, "refs/beads/board");
    let manifest_raw = git(
        ["cat-file", "blob", "refs/beads/board:manifest.json"],
        Some(&remote),
    );
    let manifest_json = beadroll_test_support::parse_json(&manifest_raw).unwrap();
    assert_eq!(manifest_json["format"].as_i64(), Some(2));
    assert_eq!(manifest_json["kind"].as_str(), Some("board"));
    assert_eq!(manifest_json["prefix"].as_str(), Some("msg"));
    assert_eq!(
        manifest_json["workspace"].as_str(),
        frozen["workspace"].as_str()
    );

    // Joining the disposable pre-freeze draft ref fails cleanly with FORMAT_UNSUPPORTED.
    sandbox
        .cmd([
            "board",
            "join",
            remote_str,
            "--ref",
            "refs/beads/board-draft",
            "--alias",
            "old",
            "--json",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home_b)
        .run()
        .assert_exit(1)
        .assert_error_code("FORMAT_UNSUPPORTED");

    // Joining the same remote with default args attaches the frozen refs/beads/board ref.
    let joined = sandbox
        .cmd(["board", "join", remote_str, "--alias", "prod"])
        .cwd(&work)
        .env("BEAD_HOME", &home_b)
        .expect_json();
    assert_eq!(joined["ref_name"].as_str(), Some("refs/beads/board"));
    assert_eq!(joined["kind"].as_str(), Some("board"));
    assert_eq!(joined["workspace"].as_str(), frozen["workspace"].as_str());

    // Pre-freeze local draft stores remain listable and can be forgotten cleanly without --force.
    let listed = sandbox
        .cmd(["board", "list"])
        .cwd(&work)
        .env("BEAD_HOME", &home_a)
        .expect_json();
    let boards = listed["boards"].as_array().unwrap();
    assert_eq!(boards.len(), 2, "{listed:?}");
    assert!(
        boards.iter().all(|b| b.get("error").is_none()),
        "{listed:?}"
    );

    let retired = sandbox
        .cmd(["board", "leave", "draft", "--forget"])
        .cwd(&work)
        .env("BEAD_HOME", &home_a)
        .expect_json();
    assert_eq!(retired["forgotten"], Json::Bool(true));
    assert!(!home_a.join(".boards").join(&draft_dir).exists());
    assert!(
        home_a
            .join(".boards")
            .join(frozen["dir"].as_str().unwrap())
            .is_dir()
    );
}

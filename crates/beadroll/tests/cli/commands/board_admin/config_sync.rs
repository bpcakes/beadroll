use beadroll_git::ObjectFormat;
use beadroll_store::{BoardStore, PublishedPin, PublishedState, UncertainPush, layout};
use beadroll_test_support::{Json, path_text};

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

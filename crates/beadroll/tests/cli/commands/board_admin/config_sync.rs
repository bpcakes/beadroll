use beadroll_core::board::DEFAULT_BOARD_PREFIX;
use beadroll_git::{Deadline, ObjectFormat};
use beadroll_store::{BoardStore, PublishedPin, PublishedState, SetDefault, UncertainPush, layout};
use beadroll_sync::{BoardInitRequest, init_board};
use beadroll_test_support::{Json, Sandbox, git, json_find, path_text};

use super::super::board_fixture::{BoardCli, pinned_board};
use super::{append_local_thread_at, board_settings, make_bare_remote};
use crate::fixtures::{assert_fallback_ran, refuse_kept_reader};

#[test]
fn board_config_guards_uncertain_push_noop_ssh_invalid_board_and_broken_ambient_store() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-config-safety");
    let work = root.join("work");
    let home = root.join("home");
    let cli = BoardCli::new(&sandbox, &work, &home);
    std::fs::create_dir_all(&work).unwrap();
    let remote = make_bare_remote(&root, "cfg-safety.git", ObjectFormat::Sha1);
    let remote_str = path_text(&remote);

    let init = cli.expect_json(["board", "init", "--remote", remote_str, "--alias", "alpha"]);
    let dir_name = init["dir"].as_str().unwrap().to_owned();
    let tip = init["tip"].as_str().unwrap().to_owned();

    // Clearing an already-unset ssh_command is a no-op and does not bump binding_epoch.
    let noop = cli.expect_json(["board", "config", "--clear-ssh-command"]);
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

    cli.run([
        "board",
        "config",
        "--ssh-command",
        "ssh -F /dev/null",
        "--json",
    ])
    .assert_exit(1)
    .assert_error_code("CONFIG");

    // Once uncertain-push.json is cleared, SSH config update re-pins meta so `sync` succeeds!
    std::fs::remove_file(
        home.join(".boards")
            .join(&dir_name)
            .join(layout::BOARD_UNCERTAIN_PUSH),
    )
    .unwrap();
    let updated = cli.expect_json(["board", "config", "--ssh-command", "ssh -F /dev/null"]);
    assert_eq!(updated["board"]["binding_epoch"].as_i64(), Some(2));

    let synced = cli.expect_json(["board", "sync", "--board", "alpha"]);
    assert_eq!(synced["publication"].as_str(), Some("confirmed"));
}

#[test]
fn board_config_rejects_missing_board_before_commit_and_keeps_machine_handle_independent() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-config-isolation");
    let work = root.join("work");
    let home = root.join("home");
    let cli = BoardCli::new(&sandbox, &work, &home);
    std::fs::create_dir_all(&work).unwrap();
    let remote = make_bare_remote(&root, "cfg-iso.git", ObjectFormat::Sha1);
    let remote_str = path_text(&remote);

    let init = cli.expect_json(["board", "init", "--remote", remote_str, "--alias", "alpha"]);
    let dir_name = init["dir"].as_str().unwrap().to_owned();

    // Unset default first, then verify `--board missing --default alpha` does NOT mutate registry.
    cli.expect_json(["board", "config", "--clear-default"]);
    cli.run([
        "board",
        "config",
        "--board",
        "missing",
        "--default",
        "alpha",
        "--json",
    ])
    .assert_exit(1)
    .assert_error_code("NOT_JOINED");
    let shown = cli.expect_json(["board", "config"]);
    assert_eq!(shown["default"], Json::Null);

    // Corrupt default board binding; machine-level `config --handle` still succeeds cleanly!
    std::fs::write(
        home.join(".boards").join(&dir_name).join("binding.json"),
        b"not json",
    )
    .unwrap();
    let set_handle = cli
        .cmd(["board", "config", "--handle", "georg"])
        .env("BEAD_BOARD", "alpha")
        .expect_json();
    assert_eq!(set_handle["handle"].as_str(), Some("georg"));
    assert_eq!(set_handle["board"], Json::Null);
}

#[test]
fn board_sync_failure_preserves_structured_publication_details() {
    let (sandbox, machine) = crate::fresh_this_build_machine("board");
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
    let failed = pinned_board(
        &machine,
        &work,
        &home,
        ["board", "sync", "--board", "team", "--json"],
    )
    .failpoints("push.reply=fail-reply")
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

fn seed_published_draft_board(
    sandbox: &Sandbox,
    home: &std::path::Path,
    work: &std::path::Path,
    remote: &std::path::Path,
) -> (String, String) {
    let remote_str = path_text(remote);
    let draft = init_board(
        board_settings(home, work),
        BoardInitRequest {
            remote: remote_str.to_owned(),
            caller_cwd: work.to_path_buf(),
            alias: Some("draft".to_owned()),
            alias_handle: None,
            prefix: DEFAULT_BOARD_PREFIX.to_owned(),
            ref_name: "refs/beads/board-draft".to_owned(),
            kind: "board-draft".to_owned(),
            object_format: Some(ObjectFormat::Sha1),
            ssh_command: None,
            set_default: SetDefault::MakeDefaultIfFirst,
            lock_deadline: Deadline::Never,
        },
    )
    .unwrap();
    let draft_post = sandbox
        .cmd([
            "board",
            "post",
            "--board",
            "draft",
            "--as",
            "alice",
            "general",
            "pre-freeze draft thread",
        ])
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json();
    assert_eq!(draft_post["publication"].as_str(), Some("confirmed"));
    let draft_tip = git(["rev-parse", "refs/beads/board-draft"], Some(remote));
    (draft.binding.dir_name(), draft_tip)
}

fn assert_frozen_manifest_and_join(
    sandbox: &Sandbox,
    home_b: &std::path::Path,
    work: &std::path::Path,
    remote: &std::path::Path,
    expected_workspace: &str,
) {
    let cli = BoardCli::new(sandbox, work, home_b);
    let remote_str = path_text(remote);
    let manifest_raw = git(
        ["cat-file", "blob", "refs/beads/board:manifest.json"],
        Some(remote),
    );
    let manifest_json = beadroll_test_support::parse_json(&manifest_raw).unwrap();
    assert_eq!(manifest_json["format"].as_i64(), Some(2));
    assert_eq!(manifest_json["kind"].as_str(), Some("board"));
    assert_eq!(manifest_json["prefix"].as_str(), Some("msg"));
    assert_eq!(
        manifest_json["workspace"].as_str(),
        Some(expected_workspace)
    );

    // Joining the disposable pre-freeze draft ref fails cleanly with FORMAT_UNSUPPORTED.
    cli.run([
        "board",
        "join",
        remote_str,
        "--ref",
        "refs/beads/board-draft",
        "--alias",
        "old",
        "--json",
    ])
    .assert_exit(1)
    .assert_error_code("FORMAT_UNSUPPORTED");

    // Joining the same remote with default args attaches the frozen refs/beads/board ref.
    let joined = cli.expect_json(["board", "join", remote_str, "--alias", "prod"]);
    assert_eq!(joined["ref_name"].as_str(), Some("refs/beads/board"));
    assert_eq!(joined["kind"].as_str(), Some("board"));
    assert_eq!(joined["workspace"].as_str(), Some(expected_workspace));
}

#[test]
fn frozen_format2_uses_refs_beads_board_rejects_draft_join_and_retires_draft_store_cleanly() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-format2-freeze");
    let work = root.join("work");
    let home_a = root.join("home-a");
    let cli = BoardCli::new(&sandbox, &work, &home_a);
    let home_b = root.join("home-b");
    std::fs::create_dir_all(&work).unwrap();
    let remote = make_bare_remote(&root, "company-board.git", ObjectFormat::Sha1);
    let remote_str = path_text(&remote);

    let (draft_dir, draft_tip_before) =
        seed_published_draft_board(&sandbox, &home_a, &work, &remote);

    let draft_doctor = cli.expect_json(["board", "doctor", "--board", "draft"]);
    let binding_check = json_find(&draft_doctor["checks"], "name", "binding");
    assert_eq!(binding_check["status"].as_str(), Some("warn"));
    assert_eq!(
        binding_check["details"]["kind"].as_str(),
        Some("board-draft")
    );
    assert!(
        binding_check["message"]
            .as_str()
            .is_some_and(|m| m.contains("board-draft") && m.contains("refs/beads/board")),
        "{binding_check:?}"
    );

    let frozen = cli.expect_json([
        "board",
        "init",
        "--remote",
        remote_str,
        "--alias",
        "prod",
        "--default",
    ]);
    assert_eq!(frozen["ref_name"].as_str(), Some("refs/beads/board"));
    assert_eq!(frozen["kind"].as_str(), Some("board"));
    assert_eq!(frozen["default"], Json::Bool(true));
    let prod_ws = frozen["workspace"].as_str().unwrap();
    let prod_tip_before = git(["rev-parse", "refs/beads/board"], Some(&remote));
    assert_frozen_manifest_and_join(&sandbox, &home_b, &work, &remote, prod_ws);

    let prod_doctor = cli.expect_json(["board", "doctor", "--board", "prod"]);
    let prod_binding = json_find(&prod_doctor["checks"], "name", "binding");
    assert_eq!(prod_binding["status"].as_str(), Some("ok"));
    assert_eq!(prod_binding["details"]["kind"].as_str(), Some("board"));

    let listed = cli.expect_json(["board", "list"]);
    let boards = listed["boards"].as_array().unwrap();
    assert_eq!(boards.len(), 2, "{listed:?}");
    assert_eq!(listed["default"].as_str(), Some("prod"));
    assert!(
        boards.iter().all(|b| b.get("error").is_none()),
        "{listed:?}"
    );

    let retired = cli.expect_json(["board", "leave", "draft", "--forget"]);
    assert_eq!(retired["forgotten"], Json::Bool(true));
    assert!(!home_a.join(".boards").join(&draft_dir).exists());
    assert!(
        home_a
            .join(".boards")
            .join(frozen["dir"].as_str().unwrap())
            .is_dir()
    );
    assert_eq!(
        git(["rev-parse", "refs/beads/board-draft"], Some(&remote)),
        draft_tip_before
    );
    assert_eq!(
        git(["rev-parse", "refs/beads/board"], Some(&remote)),
        prod_tip_before
    );
}

#[test]
fn board_join_reads_the_manifest_and_event_tree_when_git_refuses_the_batch_reader() {
    let sandbox = crate::sandbox();
    let [writer, peer] = sandbox.machines(["writer", "peer"]);
    let remote = path_text(sandbox.origin());
    let init = writer
        .cmd(["board", "init", "--remote", remote, "--alias", "team"])
        .expect_json();
    let post = writer
        .cmd(["board", "post", "ops", "ready", "--as", "alice"])
        .expect_json();
    assert_eq!(post["publication"].as_str(), Some("confirmed"));

    let log = sandbox.root().join("board-reads");
    let path = refuse_kept_reader(&sandbox, "board", &log);
    let joined = peer
        .cmd(["board", "join", remote, "--alias", "team"])
        .env("PATH", path)
        .expect_json();
    assert_eq!(
        joined["workspace"].as_str().unwrap(),
        init["workspace"].as_str().unwrap()
    );
    let reads = assert_fallback_ran(&log, "board join");
    let events = git(
        ["rev-parse", "refs/beads/board:events"],
        Some(sandbox.origin()),
    );
    let expected = format!("cat-file tree {}", events.trim());
    assert!(reads.lines().any(|line| line == expected), "{reads}");
}

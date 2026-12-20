mod config_sync;
mod config_updates;
mod doctor;
mod multi;

use std::ffi::OsStr;

use beadroll_core::board::{ActorMeta, BoardEvent, BoardOp, encode_board_event};
use beadroll_git::{Deadline, ObjectFormat};
use beadroll_store::{BoardStore, append_board_events_locked, uuid7_at_millis};
use beadroll_test_support::{Json, git, path_text, prepend_path};

use super::board_fixture::{
    BoardCli, detached_settings as board_settings,
    make_bare_remote_with_format as make_bare_remote, make_ps_stub,
};

fn append_local_thread_at(cli: &BoardCli<'_>, alias: &str, channel: &str, body: &str, at_ms: u64) {
    let settings = board_settings(&cli.home, &cli.work);
    let store = BoardStore::open_alias(settings, alias).unwrap();
    let lock = store.lock_ws(Deadline::Never, None).unwrap();
    let replica = lock.binding().replica;
    let event = BoardEvent {
        id: uuid7_at_millis(at_ms),
        replica,
        deps: Vec::new(),
        actor: ActorMeta::named("seeder"),
        op: BoardOp::ThreadOpen {
            channel: channel.to_owned(),
            body: body.to_owned(),
            kind: "fyi".to_owned(),
            awaiting: Vec::new(),
        },
    };
    let line = encode_board_event(&event).unwrap();
    let _ = append_board_events_locked(&lock, &[line]).unwrap();
}

#[test]
fn positional_init_and_flagged_join_use_the_same_remote() {
    let sandbox = crate::sandbox();
    let root = sandbox.root();
    let creator = BoardCli::in_root(&sandbox, &root.join("creator"));
    let reader = BoardCli::in_root(&sandbox, &root.join("reader"));
    let remote = make_bare_remote(root, "team.git", ObjectFormat::Sha1);
    let path = path_text(&remote);
    let init = creator.expect_json(["board", "init", path, "--alias", "team"]);
    let join = reader.expect_json(["board", "join", "--remote", path, "--alias", "ops"]);
    assert_eq!(init["alias"].as_str(), Some("team"));
    assert_eq!(join["alias"].as_str(), Some("ops"));
    assert_eq!(join["workspace"], init["workspace"]);
    assert_eq!(join["tip"], init["tip"]);
    assert_eq!(join["prefix"].as_str(), Some("msg"));
    assert_eq!(join["ref_name"].as_str(), Some("refs/beads/board"));
}

#[test]
fn board_init_join_reattach_list_and_leave_lifecycle() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-admin-lifecycle");
    let work = root.join("work");
    let cli_a = BoardCli::new(&sandbox, &work, root.join("home-a"));
    let cli_b = BoardCli::new(&sandbox, &work, root.join("home-b"));
    std::fs::create_dir_all(&work).unwrap();
    let remote = make_bare_remote(&root, "company-board.git", ObjectFormat::Sha1);
    let remote_str = path_text(&remote);

    cli_a
        .run(["board", "init", "--json"])
        .assert_exit(2)
        .assert_error_code("USAGE");

    let init = cli_a.expect_json([
        "board", "init", "--remote", remote_str, "--alias", "team", "--prefix", "brd", "--handle",
        "alice",
    ]);
    assert_eq!(init["alias"].as_str(), Some("team"));
    assert_eq!(init["prefix"].as_str(), Some("brd"));
    assert_eq!(init["default"], Json::Bool(true));
    assert_eq!(init["object_format"].as_str(), Some("sha1"));

    let joined = cli_b.run(["board", "join", remote_str, "--alias", "team"]);
    joined.assert_ok();
    assert!(
        joined.stdout.contains("Joined board team"),
        "{}",
        joined.stdout
    );

    let left = cli_b.expect_json(["board", "leave", "team"]);
    assert_eq!(left["forgotten"], Json::Bool(false));
    let retained_dir = left["dir"].as_str().unwrap().to_owned();

    let listed = cli_b.expect_json(["board", "list", "--all"]);
    assert_eq!(listed["boards"].as_array().unwrap().len(), 0);
    assert_eq!(
        listed["retained"][0]["dir"].as_str(),
        Some(retained_dir.as_str())
    );

    let reattached = cli_b.expect_json(["board", "join", remote_str, "--alias", "team2"]);
    assert_eq!(reattached["reattached"], Json::Bool(true));
    assert_eq!(reattached["dir"].as_str(), Some(retained_dir.as_str()));

    cli_b
        .run(["board", "leave", "--store", retained_dir.as_str(), "--json"])
        .assert_exit(2)
        .assert_error_code("USAGE");

    cli_b.run(["board", "leave", "team2"]).assert_ok();
    let forgot = cli_b.expect_json([
        "board",
        "leave",
        "--store",
        retained_dir.as_str(),
        "--forget",
    ]);
    assert_eq!(forgot["forgotten"], Json::Bool(true));
    assert!(!cli_b.store_path(&retained_dir).exists());
}

#[test]
fn board_rebind_sync_rekey_sha256_and_unpublished_forget_guard() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-admin-ops");
    let cli = BoardCli::in_root(&sandbox, &root);
    let remote = make_bare_remote(&root, "ops-board.git", ObjectFormat::Sha1);
    let remote_str = path_text(&remote);

    let init = cli.expect_json(["board", "init", "--remote", remote_str, "--alias", "team"]);
    let old_replica = init["replica"].as_str().unwrap().to_owned();

    let mirror = root.join("mirror-board.git");
    let mirror_str = path_text(&mirror);
    git(["clone", "--mirror", remote_str, mirror_str], Some(&root));

    let rebound = cli.expect_json([
        "board",
        "rebind",
        "team",
        mirror_str,
        "--ssh-command",
        "ssh -F /dev/null",
    ]);
    assert_eq!(rebound["binding_epoch"].as_i64(), Some(2));
    assert_eq!(rebound["ssh_command"].as_str(), Some("ssh -F /dev/null"));

    let synced = cli.expect_json(["board", "sync", "--board", "team"]);
    assert_eq!(synced["publication"].as_str(), Some("confirmed"));

    let rekeyed = cli.expect_json(["board", "rekey", "--board", "team"]);
    assert_eq!(rekeyed["old_replica"].as_str(), Some(old_replica.as_str()));
    assert_ne!(rekeyed["new_replica"].as_str(), Some(old_replica.as_str()));
    assert_eq!(rekeyed["completion"].as_str(), Some("complete"));

    let sha256_remote = make_bare_remote(&root, "sha256-board.git", ObjectFormat::Sha256);
    let sha256_str = path_text(&sha256_remote);
    let sha256_init = cli.expect_json([
        "board",
        "init",
        "--remote",
        sha256_str,
        "--alias",
        "s256",
        "--object-format",
        "sha256",
    ]);
    assert_eq!(sha256_init["object_format"].as_str(), Some("sha256"));

    append_local_thread_at(
        &cli,
        "s256",
        "general",
        "local unpublished",
        1_765_000_000_000,
    );
    cli.run(["board", "leave", "s256", "--forget", "--json"])
        .assert_exit(1);
    let forced = cli.expect_json(["board", "leave", "s256", "--forget", "--force"]);
    assert_eq!(forced["forgotten"], Json::Bool(true));
}

#[test]
fn board_config_handle_ignores_bead_board_without_flag_and_ssh_command_is_single_file_atomic() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-config");
    let cli = BoardCli::in_root(&sandbox, &root);
    let remote = make_bare_remote(&root, "cfg-board.git", ObjectFormat::Sha1);
    let remote_str = path_text(&remote);
    let path_env = prepend_path(&make_ps_stub(&root));

    let init = cli.expect_json(["board", "init", "--remote", remote_str, "--alias", "alpha"]);
    assert_eq!(init["default"], Json::Bool(true));

    let cfg_machine = cli
        .cmd(["board", "config", "--handle", "georg"])
        .env("BEAD_BOARD", "alpha")
        .expect_json();
    assert_eq!(cfg_machine["handle"].as_str(), Some("georg"));
    assert_eq!(
        cfg_machine["board"]["handle"],
        Json::Null,
        "{cfg_machine:?}"
    );

    let cfg_board = cli.expect_json([
        "board",
        "config",
        "--board",
        "alpha",
        "--handle",
        "georg-alpha",
    ]);
    assert_eq!(cfg_board["handle"].as_str(), Some("georg"));
    assert_eq!(cfg_board["board"]["handle"].as_str(), Some("georg-alpha"));

    let reg_path = cli.home.join(".boards").join("registry.json");
    let reg_before = std::fs::read(&reg_path).unwrap();
    let cfg_ssh = cli.expect_json(["board", "config", "--ssh-command", "ssh -o BatchMode=yes"]);
    assert_eq!(
        cfg_ssh["board"]["ssh_command"].as_str(),
        Some("ssh -o BatchMode=yes")
    );
    assert_eq!(cfg_ssh["board"]["binding_epoch"].as_i64(), Some(2));
    assert_eq!(std::fs::read(&reg_path).unwrap(), reg_before);

    let cleared = cli.expect_json(["board", "config", "--clear-ssh-command"]);
    assert_eq!(cleared["board"]["ssh_command"], Json::Null);
    assert_eq!(cleared["board"]["binding_epoch"].as_i64(), Some(3));
    assert_eq!(std::fs::read(&reg_path).unwrap(), reg_before);

    verify_whoami_identities(&cli, &path_env);
}

fn verify_whoami_identities(cli: &BoardCli<'_>, path_env: &OsStr) {
    let who_human = cli.human_cmd(path_env, ["board", "whoami"]).expect_json();
    assert_eq!(who_human["handle"].as_str(), Some("georg-alpha"));
    assert_eq!(who_human["ownership"].as_str(), Some("handle"));

    let who_as = cli
        .cmd(["board", "whoami", "--as", "reviewer"])
        .env("PATH", path_env)
        .expect_json();
    assert_eq!(who_as["handle"].as_str(), Some("reviewer"));

    let who_agent = cli
        .cmd(["board", "whoami"])
        .env("BEAD_AGENT", "codex")
        .env("BEAD_THREAD", "sess-42")
        .env("BEAD_PROJECT", "payments")
        .env_remove("BEAD_ACTOR")
        .expect_json();
    assert_eq!(who_agent["handle"].as_str(), Some("codex-payments"));
    assert_eq!(who_agent["ownership"].as_str(), Some("session"));
    assert_eq!(who_agent["agent"].as_str(), Some("codex"));
}

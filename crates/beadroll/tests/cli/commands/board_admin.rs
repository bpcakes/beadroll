mod config_sync;
mod config_updates;
mod doctor;

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use beadroll_core::board::{ActorMeta, BoardEvent, BoardOp, encode_board_event};
use beadroll_git::{Deadline, Env, ObjectFormat};
use beadroll_store::{BoardStore, Settings, append_board_events_locked, uuid7_at_millis};
use beadroll_test_support::{Json, git, path_text};

fn make_bare_remote(root: &Path, name: &str, format: ObjectFormat) -> PathBuf {
    let remote = root.join(name);
    std::fs::create_dir_all(&remote).unwrap();
    match format {
        ObjectFormat::Sha256 => {
            git(["init", "--bare", "--object-format=sha256"], Some(&remote));
        }
        ObjectFormat::Sha1 => {
            git(["init", "--bare"], Some(&remote));
        }
    }
    remote
}

fn make_stub_bin(root: &Path, ssh_log: Option<&Path>) -> PathBuf {
    let bin = root.join("stub-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let ps_path = bin.join("ps");
    std::fs::write(&ps_path, "#!/bin/sh\nprintf '0 /bin/zsh\\n'\n").unwrap();
    std::fs::set_permissions(&ps_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    if let Some(log) = ssh_log {
        let ssh_path = bin.join("ssh");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" > '{}'\nprintf 'hostname resolved.example.test\\nuser git\\nport 2222\\nidentityfile /keys/board_ed25519\\nproxycommand none\\n'\n",
            log.display()
        );
        std::fs::write(&ssh_path, script).unwrap();
        std::fs::set_permissions(&ssh_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

fn prepend_path(bin: &Path) -> String {
    let existing = std::env::var("PATH").unwrap_or_default();
    format!("{}:{existing}", bin.display())
}

fn board_settings(home: &Path, cwd: &Path) -> std::sync::Arc<Settings> {
    let mut vars = std::collections::BTreeMap::new();
    vars.insert("BEAD_HOME".into(), home.as_os_str().to_os_string());
    if let Some(path) = std::env::var_os("PATH") {
        vars.insert("PATH".into(), path);
    }
    let tmp = cwd.join("tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    vars.insert("TMPDIR".into(), tmp.as_os_str().to_os_string());
    let mut settings = Settings::from_process(
        vars,
        Some(cwd.to_path_buf()),
        home.as_os_str().to_os_string(),
        home.to_path_buf(),
        &|_| None,
    )
    .unwrap();
    settings.git = Env::new(settings.git.vars().clone(), Some(cwd.to_path_buf()), tmp).unwrap();
    std::sync::Arc::new(settings.detached().unwrap())
}

fn append_local_thread_at(
    home: &Path,
    cwd: &Path,
    alias: &str,
    channel: &str,
    body: &str,
    at_ms: u64,
) {
    let settings = board_settings(home, cwd);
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
fn board_init_join_reattach_list_and_leave_lifecycle() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-admin-lifecycle");
    let work = root.join("work");
    let home_a = root.join("home-a");
    let home_b = root.join("home-b");
    std::fs::create_dir_all(&work).unwrap();
    let remote = make_bare_remote(&root, "company-board.git", ObjectFormat::Sha1);
    let remote_str = path_text(&remote);

    sandbox
        .cmd(["board", "init", "--json"])
        .cwd(&work)
        .env("BEAD_HOME", &home_a)
        .run()
        .assert_exit(2)
        .assert_error_code("USAGE");

    let init = sandbox
        .cmd([
            "board", "init", "--remote", remote_str, "--alias", "team", "--prefix", "brd",
            "--handle", "alice",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home_a)
        .expect_json();
    assert_eq!(init["alias"].as_str(), Some("team"));
    assert_eq!(init["prefix"].as_str(), Some("brd"));
    assert_eq!(init["default"], Json::Bool(true));
    assert_eq!(init["object_format"].as_str(), Some("sha1"));

    let joined = sandbox
        .cmd(["board", "join", remote_str, "--alias", "team"])
        .cwd(&work)
        .env("BEAD_HOME", &home_b)
        .run();
    joined.assert_ok();
    assert!(
        joined.stdout.contains("Joined board team"),
        "{}",
        joined.stdout
    );

    let left = sandbox
        .cmd(["board", "leave", "team"])
        .cwd(&work)
        .env("BEAD_HOME", &home_b)
        .expect_json();
    assert_eq!(left["forgotten"], Json::Bool(false));
    let retained_dir = left["dir"].as_str().unwrap().to_owned();

    let listed = sandbox
        .cmd(["board", "list", "--all"])
        .cwd(&work)
        .env("BEAD_HOME", &home_b)
        .expect_json();
    assert_eq!(listed["boards"].as_array().unwrap().len(), 0);
    assert_eq!(
        listed["retained"][0]["dir"].as_str(),
        Some(retained_dir.as_str())
    );

    let reattached = sandbox
        .cmd(["board", "join", remote_str, "--alias", "team2"])
        .cwd(&work)
        .env("BEAD_HOME", &home_b)
        .expect_json();
    assert_eq!(reattached["reattached"], Json::Bool(true));
    assert_eq!(reattached["dir"].as_str(), Some(retained_dir.as_str()));

    sandbox
        .cmd(["board", "leave", "--store", retained_dir.as_str(), "--json"])
        .cwd(&work)
        .env("BEAD_HOME", &home_b)
        .run()
        .assert_exit(2)
        .assert_error_code("USAGE");

    sandbox
        .cmd(["board", "leave", "team2"])
        .cwd(&work)
        .env("BEAD_HOME", &home_b)
        .run()
        .assert_ok();
    let forgot = sandbox
        .cmd([
            "board",
            "leave",
            "--store",
            retained_dir.as_str(),
            "--forget",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home_b)
        .expect_json();
    assert_eq!(forgot["forgotten"], Json::Bool(true));
    assert!(!home_b.join(".boards").join(&retained_dir).exists());
}

#[test]
fn board_rebind_sync_rekey_sha256_and_unpublished_forget_guard() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-admin-ops");
    let work = root.join("work");
    let home = root.join("home");
    std::fs::create_dir_all(&work).unwrap();
    let remote = make_bare_remote(&root, "ops-board.git", ObjectFormat::Sha1);
    let remote_str = path_text(&remote);

    let init = sandbox
        .cmd(["board", "init", "--remote", remote_str, "--alias", "team"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    let old_replica = init["replica"].as_str().unwrap().to_owned();

    let mirror = root.join("mirror-board.git");
    let mirror_str = path_text(&mirror);
    git(["clone", "--mirror", remote_str, mirror_str], Some(&root));

    let rebound = sandbox
        .cmd([
            "board",
            "rebind",
            "team",
            mirror_str,
            "--ssh-command",
            "ssh -F /dev/null",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(rebound["binding_epoch"].as_i64(), Some(2));
    assert_eq!(rebound["ssh_command"].as_str(), Some("ssh -F /dev/null"));

    let synced = sandbox
        .cmd(["board", "sync", "--board", "team"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(synced["publication"].as_str(), Some("confirmed"));

    let rekeyed = sandbox
        .cmd(["board", "rekey", "--board", "team"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(rekeyed["old_replica"].as_str(), Some(old_replica.as_str()));
    assert_ne!(rekeyed["new_replica"].as_str(), Some(old_replica.as_str()));
    assert_eq!(rekeyed["completion"].as_str(), Some("complete"));

    let sha256_remote = make_bare_remote(&root, "sha256-board.git", ObjectFormat::Sha256);
    let sha256_str = path_text(&sha256_remote);
    let sha256_init = sandbox
        .cmd([
            "board",
            "init",
            "--remote",
            sha256_str,
            "--alias",
            "s256",
            "--object-format",
            "sha256",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(sha256_init["object_format"].as_str(), Some("sha256"));

    append_local_thread_at(
        &home,
        &work,
        "s256",
        "general",
        "local unpublished",
        1_765_000_000_000,
    );
    sandbox
        .cmd(["board", "leave", "s256", "--forget", "--json"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .run()
        .assert_exit(1);
    let forced = sandbox
        .cmd(["board", "leave", "s256", "--forget", "--force"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(forced["forgotten"], Json::Bool(true));
}

#[test]
fn board_config_handle_ignores_bead_board_without_flag_and_ssh_command_is_single_file_atomic() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-config");
    let work = root.join("work");
    let home = root.join("home");
    std::fs::create_dir_all(&work).unwrap();
    let remote = make_bare_remote(&root, "cfg-board.git", ObjectFormat::Sha1);
    let remote_str = path_text(&remote);
    let path_env = prepend_path(&make_stub_bin(&root, None));

    let init = sandbox
        .cmd(["board", "init", "--remote", remote_str, "--alias", "alpha"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(init["default"], Json::Bool(true));

    let cfg_machine = sandbox
        .cmd(["board", "config", "--handle", "georg"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .env("BEAD_BOARD", "alpha")
        .expect_json();
    assert_eq!(cfg_machine["handle"].as_str(), Some("georg"));
    assert_eq!(
        cfg_machine["board"]["handle"],
        Json::Null,
        "{cfg_machine:?}"
    );

    let cfg_board = sandbox
        .cmd([
            "board",
            "config",
            "--board",
            "alpha",
            "--handle",
            "georg-alpha",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(cfg_board["handle"].as_str(), Some("georg"));
    assert_eq!(cfg_board["board"]["handle"].as_str(), Some("georg-alpha"));

    let reg_path = home.join(".boards").join("registry.json");
    let reg_before = std::fs::read(&reg_path).unwrap();
    let cfg_ssh = sandbox
        .cmd(["board", "config", "--ssh-command", "ssh -o BatchMode=yes"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(
        cfg_ssh["board"]["ssh_command"].as_str(),
        Some("ssh -o BatchMode=yes")
    );
    assert_eq!(cfg_ssh["board"]["binding_epoch"].as_i64(), Some(2));
    assert_eq!(std::fs::read(&reg_path).unwrap(), reg_before);

    let cleared = sandbox
        .cmd(["board", "config", "--clear-ssh-command"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(cleared["board"]["ssh_command"], Json::Null);
    assert_eq!(cleared["board"]["binding_epoch"].as_i64(), Some(3));
    assert_eq!(std::fs::read(&reg_path).unwrap(), reg_before);

    verify_whoami_identities(&work, &home, &path_env);
}

fn verify_whoami_identities(work: &Path, home: &Path, path_env: &str) {
    let sandbox = crate::sandbox();
    let who_human = sandbox
        .cmd(["board", "whoami"])
        .cwd(work)
        .env("BEAD_HOME", home)
        .env("PATH", path_env)
        .env_remove("BEAD_AGENT")
        .env_remove("BEAD_THREAD")
        .env_remove("BEAD_ACTOR")
        .env_remove("CLAUDECODE")
        .env_remove("CODEX_THREAD_ID")
        .env_remove("ANTIGRAVITY_AGENT")
        .expect_json();
    assert_eq!(who_human["handle"].as_str(), Some("georg-alpha"));
    assert_eq!(who_human["ownership"].as_str(), Some("handle"));

    let who_as = sandbox
        .cmd(["board", "whoami", "--as", "reviewer"])
        .cwd(work)
        .env("BEAD_HOME", home)
        .env("PATH", path_env)
        .expect_json();
    assert_eq!(who_as["handle"].as_str(), Some("reviewer"));

    let who_agent = sandbox
        .cmd(["board", "whoami"])
        .cwd(work)
        .env("BEAD_HOME", home)
        .env("BEAD_AGENT", "codex")
        .env("BEAD_THREAD", "sess-42")
        .env("BEAD_PROJECT", "payments")
        .env_remove("BEAD_ACTOR")
        .expect_json();
    assert_eq!(who_agent["handle"].as_str(), Some("codex-payments"));
    assert_eq!(who_agent["ownership"].as_str(), Some("session"));
    assert_eq!(who_agent["agent"].as_str(), Some("codex"));
}

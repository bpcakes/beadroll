use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use beadroll_git::ObjectFormat;
use beadroll_store::BoardRegistry;
use beadroll_test_support::{Json, Sandbox, git, json_find, path_text};

use super::{
    append_local_thread_at, board_settings, make_bare_remote, make_stub_bin, prepend_path,
};

fn setup_doctor_fixture(
    sandbox: &Sandbox,
    root: &Path,
    endpoint: &str,
) -> (PathBuf, PathBuf, PathBuf, String) {
    let checkout = root.join("checkout");
    let home = root.join("home");
    std::fs::create_dir_all(&checkout).unwrap();
    git(["init", "-b", "main"], Some(&checkout));
    git(
        [
            "config",
            "--local",
            "core.sshCommand",
            "ssh -i /checkout/key",
        ],
        Some(&checkout),
    );
    git(
        [
            "config",
            "--local",
            "url.https://ghp_secret_token_999@github.com/org/.insteadOf",
            "https://github.com/org/",
        ],
        Some(&checkout),
    );

    let remote = make_bare_remote(root, "doc-board.git", ObjectFormat::Sha1);
    let ssh_log = root.join("ssh-args.log");
    let stub_bin = make_stub_bin(root, Some(&ssh_log));
    let ssh_path = stub_bin.join("ssh");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" > '{}'\nprintf 'hostname resolved.example.test\\nuser git\\nport 2222\\nidentityfile /keys/board_ed25519\\nproxycommand /bin/proxy --token SECRET_PROXY_888\\n'\n",
        ssh_log.display()
    );
    std::fs::write(&ssh_path, script).unwrap();
    std::fs::set_permissions(&ssh_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path_env = prepend_path(&stub_bin);

    let remote_text = path_text(&remote);
    let init = sandbox
        .cmd(["board", "init", "--remote", remote_text, "--alias", "ops"])
        .cwd(&checkout)
        .env("BEAD_HOME", &home)
        .expect_json();
    let dir_name = init["dir"].as_str().unwrap().to_owned();

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    append_local_thread_at(
        &home,
        &checkout,
        "ops",
        "general",
        "from the future",
        now_ms + 2 * 60 * 60 * 1_000,
    );
    std::fs::write(
        home.join(".boards")
            .join(&dir_name)
            .join("000001.jsonl.fork-123"),
        b"",
    )
    .unwrap();

    let binding_path = home.join(".boards").join(&dir_name).join("binding.json");
    let binding_text = std::fs::read_to_string(&binding_path).unwrap();
    let old_ep = format!("\"endpoint\": \"{remote_text}\"");
    assert!(binding_text.contains(&old_ep), "{binding_text}");
    std::fs::write(
        &binding_path,
        binding_text.replace(&old_ep, &format!(r#""endpoint": "{endpoint}""#)),
    )
    .unwrap();
    let _ = BoardRegistry::read_and_cleanup(&board_settings(&home, &checkout)).unwrap();
    (checkout, home, ssh_log, path_env)
}

#[test]
fn board_doctor_checks_future_stamps_artifacts_ssh_g_and_scrubs_checkout_credentials() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-doctor");
    let (checkout, home, ssh_log, path_env) =
        setup_doctor_fixture(&sandbox, &root, "git@board.example.test:org/board.git");

    let run = sandbox
        .cmd(["board", "doctor", "--board", "ops", "--json"])
        .cwd(&checkout)
        .env("BEAD_HOME", &home)
        .env("PATH", &path_env)
        .run();
    run.assert_ok();
    assert!(
        !run.stdout.contains("ghp_secret_token_999"),
        "{}",
        run.stdout
    );
    assert!(!run.stdout.contains("SECRET_PROXY_888"), "{}", run.stdout);
    let doc = beadroll_test_support::parse_json(&run.stdout).unwrap();

    assert_eq!(doc["healthy"], Json::Bool(true), "{doc:?}");
    let checks = &doc["checks"];
    let future = json_find(checks, "name", "future_stamps");
    assert_eq!(future["status"].as_str(), Some("warn"), "{future:?}");
    assert_eq!(future["details"]["count"].as_i64(), Some(1), "{future:?}");

    let artifacts = json_find(checks, "name", "artifacts");
    assert_eq!(artifacts["status"].as_str(), Some("warn"), "{artifacts:?}");

    let ssh = json_find(checks, "name", "ssh");
    assert_eq!(ssh["status"].as_str(), Some("ok"), "{ssh:?}");
    assert_eq!(
        ssh["details"]["hostname"].as_str(),
        Some("resolved.example.test")
    );
    assert_eq!(ssh["details"]["port"].as_str(), Some("2222"));
    assert_eq!(ssh["details"]["has_proxy_command"], Json::Bool(true));
    assert_eq!(
        std::fs::read_to_string(&ssh_log).unwrap().trim(),
        "-G -- board.example.test"
    );

    let checkout_cfg = json_find(checks, "name", "checkout_config");
    assert_eq!(
        checkout_cfg["status"].as_str(),
        Some("warn"),
        "{checkout_cfg:?}"
    );
    assert_eq!(
        checkout_cfg["details"]["ssh_command_differs"],
        Json::Bool(true)
    );
    assert_eq!(
        checkout_cfg["details"]["url_rewrite_differences"].as_i64(),
        Some(1)
    );

    let human = sandbox
        .cmd(["board", "doctor", "--board", "ops"])
        .cwd(&checkout)
        .env("BEAD_HOME", &home)
        .env("PATH", &path_env)
        .run();
    human.assert_ok();
    assert!(
        human.stdout.contains("Board doctor: ops"),
        "{}",
        human.stdout
    );
    assert!(human.stdout.contains("future_stamps"), "{}", human.stdout);
    assert!(!human.stdout.contains("ghp_secret_token_999"));
    assert!(!human.stdout.contains("SECRET_PROXY_888"));
}

#[test]
fn board_doctor_handles_ipv6_scp_includeif_and_flooding_ssh_probe() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-doctor-edge");
    let checkout = root.join("work-repo");
    let home = root.join("home");
    std::fs::create_dir_all(&checkout).unwrap();
    git(["init", "-b", "main"], Some(&checkout));

    let inc_cfg = root.join("work.gitconfig");
    std::fs::write(&inc_cfg, "[core]\n\tsshCommand = ssh -i /work/key\n").unwrap();
    let global_cfg = root.join("global.gitconfig");
    let checkout_canon = std::fs::canonicalize(&checkout).unwrap();
    std::fs::write(
        &global_cfg,
        format!(
            "[includeIf \"gitdir:{}/\"]\n\tpath = {}\n",
            checkout_canon.display(),
            inc_cfg.display()
        ),
    )
    .unwrap();

    let remote = make_bare_remote(&root, "ipv6-board.git", ObjectFormat::Sha1);
    let remote_text = path_text(&remote);
    let init = sandbox
        .cmd(["board", "init", "--remote", remote_text, "--alias", "v6"])
        .cwd(&checkout)
        .env("BEAD_HOME", &home)
        .expect_json();
    let dir_name = init["dir"].as_str().unwrap().to_owned();

    // Rewrite binding endpoint to bracketed IPv6 SCP.
    let binding_path = home.join(".boards").join(&dir_name).join("binding.json");
    let binding_text = std::fs::read_to_string(&binding_path).unwrap();
    let old_ep = format!("\"endpoint\": \"{remote_text}\"");
    std::fs::write(
        &binding_path,
        binding_text.replace(&old_ep, "\"endpoint\": \"git@[::1]:org/board.git\""),
    )
    .unwrap();

    // Stub `ssh` writes >128 KiB to both stdout and stderr to ensure zero pipe deadlock.
    let ssh_log = root.join("ssh-v6.log");
    let stub_bin = make_stub_bin(&root, Some(&ssh_log));
    let ssh_path = stub_bin.join("ssh");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" > '{}'\nprintf 'hostname ::1\\nuser git\\nport 22\\n'\nhead -c 131072 /dev/zero | tr '\\0' 'x'\nhead -c 131072 /dev/zero | tr '\\0' 'e' >&2\n",
        ssh_log.display()
    );
    std::fs::write(&ssh_path, script).unwrap();
    std::fs::set_permissions(&ssh_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path_env = prepend_path(&stub_bin);

    let doc = sandbox
        .cmd(["board", "doctor", "--board", "v6"])
        .cwd(&checkout)
        .env("BEAD_HOME", &home)
        .env("PATH", &path_env)
        .env("GIT_CONFIG_GLOBAL", &global_cfg)
        .expect_json();
    let checks = &doc["checks"];
    assert_eq!(
        json_find(checks, "name", "ssh")["status"].as_str(),
        Some("ok")
    );
    assert_eq!(
        std::fs::read_to_string(&ssh_log).unwrap().trim(),
        "-G -- ::1"
    );
    let checkout_cfg = json_find(checks, "name", "checkout_config");
    assert_eq!(
        checkout_cfg["status"].as_str(),
        Some("warn"),
        "{checkout_cfg:?}"
    );
    assert_eq!(
        checkout_cfg["details"]["ssh_command_differs"],
        Json::Bool(true)
    );
}

#[test]
fn doctor_skips_ssh_when_a_binding_has_an_invalid_port() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-doctor-invalid-port");
    let (checkout, home, ssh_log, path) = setup_doctor_fixture(
        &sandbox,
        &root,
        "ssh://git@board.example.test:invalid/org/board.git",
    );
    let doc = sandbox
        .cmd(["board", "doctor", "--board", "ops"])
        .cwd(&checkout)
        .env("BEAD_HOME", &home)
        .env("PATH", &path)
        .expect_json();
    let ssh = json_find(&doc["checks"], "name", "ssh");
    assert_eq!(ssh["status"].as_str(), Some("error"), "{ssh:?}");
    assert!(!ssh_log.exists());
}

use beadroll_git::ObjectFormat;
use beadroll_store::BoardRegistry;
use beadroll_test_support::{Json, git, json_find, path_text};

use super::{
    append_local_thread_at, board_settings, make_bare_remote, make_stub_bin, prepend_path,
};

fn setup_doctor_fixture(
    root: &std::path::Path,
) -> (
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
    String,
) {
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

    let remote = make_bare_remote(root, "doc-board.git", ObjectFormat::Sha1);
    let ssh_log = root.join("ssh-args.log");
    let stub_bin = make_stub_bin(root, Some(&ssh_log));
    let path_env = prepend_path(&stub_bin);

    let remote_text = path_text(&remote);
    let init = crate::sandbox()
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
        binding_text.replace(
            &old_ep,
            "\"endpoint\": \"git@board.example.test:org/board.git\"",
        ),
    )
    .unwrap();
    let _ = BoardRegistry::read_and_cleanup(&board_settings(&home, &checkout)).unwrap();
    (checkout, home, ssh_log, path_env)
}

#[test]
fn board_doctor_checks_future_stamps_artifacts_ssh_g_and_checkout_config() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-doctor");
    let (checkout, home, ssh_log, path_env) = setup_doctor_fixture(&root);

    let doc = sandbox
        .cmd(["board", "doctor", "--board", "ops"])
        .cwd(&checkout)
        .env("BEAD_HOME", &home)
        .env("PATH", &path_env)
        .expect_json();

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
}

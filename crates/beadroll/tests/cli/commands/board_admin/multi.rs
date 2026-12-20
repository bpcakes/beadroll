use beadroll_store::layout;
use beadroll_test_support::{Json, parse_json};

use super::super::board_fixture::remote_ref_oid;
use super::BoardCli;

#[test]
fn all_board_sync_publishes_to_each_remote_and_reports_partial_failure() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("all-sync");
    let cli = BoardCli::in_root(&sandbox, &root);
    for sub in ["sync", "doctor"] {
        cli.run(["board", sub, "--all-boards", "--json"])
            .assert_exit(1)
            .assert_error_code("NOT_JOINED");
        cli.run(["board", sub, "--board", "ops", "--all-boards", "--json"])
            .assert_exit(2)
            .assert_error_code("USAGE");
    }

    let team = cli.init_named_board(&root, "team", "team", "msg");
    let ops = cli.init_named_board(&root, "ops", "ops", "msg");
    let post = |alias: &str| {
        cli.expect_json([
            "board",
            "post",
            "general",
            "hi",
            "--board",
            alias,
            "--offline",
            "--as",
            "ada",
        ]);
    };
    let old_team = remote_ref_oid(&team);
    let old_ops = remote_ref_oid(&ops);
    post("ops");
    post("team");
    let doc = cli
        .cmd(["board", "sync", "--all-boards"])
        .env("BEAD_BOARD", "missing")
        .expect_json();
    assert_eq!(doc["boards"].as_array().unwrap().len(), 2);
    for (index, alias) in ["ops", "team"].iter().enumerate() {
        let board = &doc["boards"][index];
        assert_eq!(board["alias"].as_str(), Some(*alias));
        assert_eq!(board["publication"].as_str(), Some("confirmed"));
        assert_eq!(board["pushed"].as_i64(), Some(1));
    }
    assert_ne!(old_team, remote_ref_oid(&team));
    assert_ne!(old_ops, remote_ref_oid(&ops));

    post("team");
    let before = remote_ref_oid(&team);
    std::fs::rename(ops, root.join("offline.git")).unwrap();
    let failed = cli.run(["board", "sync", "--all-boards", "--json"]);
    failed.assert_exit(1);
    assert!(failed.stdout.is_empty(), "{}", failed.stdout);
    let error = parse_json(&failed.stderr).unwrap();
    let details = &error["error"]["details"];
    assert_eq!(
        details["failed"][0]["alias"].as_str(),
        Some("ops"),
        "{error:?}"
    );
    assert_eq!(
        details["failed"][0]["details"]["publication"].as_str(),
        Some("unconfirmed")
    );
    assert_eq!(details["boards"][0]["alias"].as_str(), Some("team"));
    assert_ne!(before, remote_ref_oid(&team));
    let human = cli.run(["board", "sync", "--all-boards"]);
    human.assert_exit(1);
    for text in ["ops", "team"] {
        assert!(human.stderr.contains(text), "{}", human.stderr);
    }

    let dir = cli.store_path(&cli.board_dir_name("team"));
    std::fs::write(dir.join(layout::BOARD_BINDING), b"{").unwrap();
    let multiple = cli.run(["board", "sync", "--all-boards", "--json"]);
    multiple.assert_exit(1);
    let doc = parse_json(&multiple.stderr).unwrap();
    assert_eq!(doc["error"]["retryable"], Json::Bool(false), "{doc:?}");
    assert_eq!(
        doc["error"]["details"]["failed"].as_array().unwrap().len(),
        2
    );
}

#[test]
fn doctor_returns_a_completed_report_with_individual_and_overall_health() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("all-doctor");
    let cli = BoardCli::in_root(&sandbox, &root);
    cli.init_named_board(&root, "team", "team", "msg");
    cli.init_named_board(&root, "ops", "ops", "msg");
    let healthy = cli.run(["board", "doctor", "--board", "team"]);
    healthy.assert_ok();
    assert!(
        healthy.stdout.contains("Healthy: 0 errors"),
        "{}",
        healthy.stdout
    );
    assert!(healthy.stdout.contains(".000Z"), "{}", healthy.stdout);
    assert!(!healthy.stdout.contains("(s)"), "{}", healthy.stdout);
    let store = cli.store_path(&cli.board_dir_name("ops"));
    std::fs::write(store.join(layout::META), b"{").unwrap();
    let bad = cli.run(["board", "doctor", "--board", "ops"]);
    bad.assert_ok();
    assert!(bad.stdout.contains("Unhealthy: 1 error,"), "{}", bad.stdout);
    let corrupted = cli.expect_json(["board", "doctor", "--board", "ops"]);
    assert_eq!(corrupted["healthy"], Json::Bool(false));
    assert_eq!(corrupted["summary"]["error"].as_i64(), Some(1));
    let all = cli.expect_json(["board", "doctor", "--all-boards"]);
    assert_eq!(all["healthy"], Json::Bool(false));
    assert_eq!(all["summary"]["error"].as_i64(), Some(1));
    assert_eq!(all["boards"][0], corrupted);
    assert_eq!(all["boards"][1]["healthy"], Json::Bool(true));
    let human = cli.run(["board", "doctor", "--all-boards"]);
    human.assert_ok();
    assert!(
        human
            .stdout
            .lines()
            .last()
            .unwrap()
            .contains("Unhealthy: 1 error,"),
        "{}",
        human.stdout
    );
    let help = cli.run(["board", "doctor", "--help"]);
    help.assert_ok();
    assert!(
        help.stdout.contains("exit 0") && help.stdout.contains("healthy"),
        "{}",
        help.stdout
    );
    std::fs::write(store.join(layout::BOARD_BINDING), b"{").unwrap();
    let damaged = cli.expect_json(["board", "doctor", "--all-boards"]);
    assert_eq!(damaged["healthy"], Json::Bool(false));
    assert_eq!(damaged["boards"][0]["alias"].as_str(), Some("ops"));
    assert_eq!(
        damaged["boards"][0]["checks"][0]["status"].as_str(),
        Some("error")
    );
    assert_eq!(damaged["boards"][1]["healthy"], Json::Bool(true));
}

#[test]
fn leaving_the_default_reports_the_change_without_selecting_another_board() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("leave-default");
    let cli = BoardCli::in_root(&sandbox, &root);
    let team = cli.init_named_board(&root, "team", "team", "msg");
    cli.init_named_board(&root, "ops", "ops", "msg");
    let human = cli.run(["board", "leave", "team", "--color", "always"]);
    human.assert_ok();
    assert!(
        human.stdout.contains("bead board config --default ops"),
        "{}",
        human.stdout
    );
    assert!(!human.stdout.contains("\x1b[2m"), "{}", human.stdout);
    let list = cli.expect_json(["board", "list"]);
    assert_eq!(list["default"], Json::Null);
    cli.expect_json(["board", "join", team.to_str().unwrap(), "--alias", "team"]);
    cli.expect_json(["board", "config", "--default", "team"]);
    let left = cli.expect_json(["board", "leave", "team", "--forget"]);
    assert_eq!(left["default_cleared"], Json::Bool(true));
    assert_eq!(left["remaining"][0].as_str(), Some("ops"));
    let non_default = cli.expect_json(["board", "leave", "ops"]);
    assert_eq!(non_default["default_cleared"], Json::Bool(false));
}

#[test]
fn mixed_handle_and_ssh_config_requires_explicit_board_before_any_changes() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("config-scope");
    let cli = BoardCli::in_root(&sandbox, &root);
    cli.init_named_board(&root, "ops", "ops", "msg");
    let before = cli.expect_json(["board", "config"]);
    for args in [
        &["--handle", "ada", "--ssh-command", "ssh -v"][..],
        &["--clear-handle", "--clear-ssh-command"],
    ] {
        let rejected = cli
            .cmd(
                ["board", "config", "--json"]
                    .into_iter()
                    .chain(args.iter().copied()),
            )
            .env("BEAD_BOARD", "ops")
            .run();
        rejected.assert_exit(2).assert_error_code("USAGE");
        assert!(rejected.stderr.contains("--board"), "{}", rejected.stderr);
        assert_eq!(cli.expect_json(["board", "config"]), before);
    }
    let changed = cli
        .cmd([
            "board",
            "config",
            "--board",
            "ops",
            "--handle",
            "ada",
            "--ssh-command",
            "ssh -v",
        ])
        .env("BEAD_BOARD", "missing")
        .expect_json();
    assert_eq!(changed["handle"], Json::Null);
    assert_eq!(changed["board"]["handle"].as_str(), Some("ada"));
    assert_eq!(changed["board"]["ssh_command"].as_str(), Some("ssh -v"));
}

#[test]
fn list_aligns_aliases_and_keeps_actions_and_sync_totals_readable() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-list");
    let cli = BoardCli::in_root(&sandbox, &root);
    let empty = cli.run(["board", "list", "--color", "always"]);
    empty.assert_ok();
    assert!(empty.stdout.contains("bead board init") && !empty.stdout.contains("\x1b[2m"));
    cli.init_named_board(&root, "ops", "ops", "msg");
    cli.init_named_board(&root, "company", "company", "msg");
    let list = cli.run(["board", "list"]);
    list.assert_ok();
    let offsets = list
        .stdout
        .lines()
        .map(|line| line.find('/').unwrap())
        .collect::<Vec<_>>();
    assert_eq!(offsets.len(), 2);
    assert_eq!(offsets[0], offsets[1], "{}", list.stdout);
    let sync = cli.run(["board", "sync", "--color", "always"]);
    sync.assert_ok();
    assert!(
        sync.stdout.contains("pushed 0 events") && !sync.stdout.contains("\x1b[2m"),
        "{}",
        sync.stdout
    );
}

use std::time::Duration;

use beadroll_store::layout;
use beadroll_test_support::{
    Gate, Json, ProcessGroup, Spawned, git_on_path, json_find, parse_json, shell_quoted,
};
use rustix::process::Signal;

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
fn all_board_sync_redacts_git_warnings_in_success_and_partial_results() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("all-sync-warning");
    let cli = BoardCli::in_root(&sandbox, &root);
    cli.init_named_board(&root, "ops", "ops", "msg");
    cli.init_named_board(&root, "team", "team", "msg");
    let path = sandbox.git_shim(
        "failed-maintenance",
        format!(
            r#"#!/bin/sh
for arg in "$@"; do
  if [ "$arg" = repack ]; then
    echo 'fatal: https://user:PRIVATE@example.invalid/repo.git?token=PRIVATE' >&2
    exit 1
  fi
done
exec {} "$@"
"#,
            shell_quoted(git_on_path()),
        ),
    );
    let sync = |extra: &[&str]| {
        cli.expect_json([
            "board",
            "post",
            "general",
            "hi",
            "--board",
            "ops",
            "--offline",
            "--as",
            "ada",
        ]);
        let run = cli
            .cmd(
                ["board", "sync", "--all-boards"]
                    .into_iter()
                    .chain(extra.iter().copied()),
            )
            .env("BEAD_REPACK_LOOSE", "1")
            .env("PATH", &path)
            .run();
        assert!(!run.stdout.contains("PRIVATE"), "{run:?}");
        assert!(!run.stderr.contains("PRIVATE"), "{run:?}");
        assert!(
            run.stderr.contains("https://example.invalid/repo.git"),
            "{run:?}"
        );
        run
    };
    let success = sync(&["--json"]).assert_json();
    let warnings = &success["boards"][0]["warnings"];
    assert!(
        warnings[0]
            .as_str()
            .unwrap()
            .contains("https://example.invalid/repo.git")
    );
    assert!(
        success["warnings"][0]
            .as_str()
            .unwrap()
            .starts_with("ops: ")
    );
    sync(&[]).assert_ok();

    let team = cli.store_path(&cli.board_dir_name("team"));
    std::fs::write(team.join(layout::BOARD_BINDING), b"{").unwrap();
    let partial = sync(&["--json"]);
    partial.assert_exit(1);
    let doc = parse_json(&partial.stderr).unwrap();
    assert_eq!(&doc["error"]["details"]["boards"][0]["warnings"], warnings);
}

#[test]
fn all_board_commands_honor_signals_while_opening_a_damaged_last_board() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("interrupt-all");
    let cli = BoardCli::in_root(&sandbox, &root);
    cli.init_named_board(&root, "ops", "ops", "msg");
    cli.init_named_board(&root, "team", "team", "msg");
    let team = cli.store_path(&cli.board_dir_name("team"));
    std::fs::write(team.join(layout::BOARD_BINDING), b"{").unwrap();
    let machine = crate::this_build(&sandbox, "interrupt");
    let limit = Duration::from_secs(10);
    for (sub, signal) in [("sync", Signal::INT), ("doctor", Signal::TERM)] {
        let gate = Gate::new(&sandbox, sub);
        let command = cli
            .pinned(&machine, ["board", sub, "--all-boards", "--json"])
            .failpoints(&gate.at("board.before-open@nth(2)"))
            .command();
        let mut child = Spawned::start(command, ProcessGroup::Inherited);
        child.wait_for(&gate.ready(), limit);
        child.signal(signal).unwrap();
        gate.open();
        let run = child.communicate(limit);
        run.assert_exit(130);
        assert!(run.stdout.is_empty(), "{run:?}");
        assert!(!run.stderr.contains("incomplete"), "{run:?}");
    }
}

#[test]
fn all_board_doctor_points_recovery_at_the_board_missing_metadata() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("recover-metadata");
    let cli = BoardCli::in_root(&sandbox, &root);
    cli.init_named_board(&root, "team", "team", "msg");
    cli.init_named_board(&root, "ops", "ops", "msg");
    let meta = cli
        .store_path(&cli.board_dir_name("ops"))
        .join(layout::META);
    std::fs::remove_file(&meta).unwrap();
    let report = cli.expect_json(["board", "doctor", "--all-boards"]);
    let ops = json_find(&report["boards"], "alias", "ops");
    let check = json_find(&ops["checks"], "name", "meta");
    assert!(
        check["message"]
            .as_str()
            .unwrap()
            .contains("bead board sync --board ops")
    );
    cli.run(["board", "sync", "--board", "ops"]).assert_ok();
    assert!(meta.is_file());
}

#[test]
fn a_board_that_is_not_the_default_is_named_in_what_to_run_next() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("name-the-board");
    let cli = BoardCli::in_root(&sandbox, &root);
    cli.init_named_board(&root, "team", "team", "msg");
    cli.init_named_board(&root, "ops", "ops", "msg");
    let next = "run `bead board sync --board ops`";
    cli.run([
        "board",
        "post",
        "general",
        "Waiting",
        "--board",
        "ops",
        "--as",
        "alice",
        "--offline",
    ])
    .assert_ok();
    let unpublished = cli.run(["board", "leave", "ops", "--forget"]);
    unpublished.assert_exit(1);
    assert!(unpublished.stderr.contains(next), "{unpublished:?}");

    let machine = crate::this_build(&sandbox, "name-the-board");
    let unanswered = cli
        .pinned(&machine, ["board", "sync", "--board", "ops"])
        .failpoints("push.reply=fail-reply")
        .run();
    unanswered.assert_exit(1);
    assert!(
        unanswered.stderr.contains(&format!(
            "the push did not complete; nothing was lost, {next}"
        )),
        "{unanswered:?}"
    );
    let uncertain = cli.run(["board", "leave", "ops", "--forget"]);
    uncertain.assert_exit(1);
    assert!(
        uncertain.stderr.contains("uncertain-push.json") && uncertain.stderr.contains(next),
        "{uncertain:?}"
    );
    cli.run(["board", "sync", "--board", "ops"]).assert_ok();
    cli.run(["board", "leave", "ops", "--forget"]).assert_ok();
}

#[test]
fn doctor_reports_ssh_pins_without_exposing_private_arguments() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("doctor-ssh");
    let cli = BoardCli::in_root(&sandbox, &root);
    cli.init_named_board(&root, "ops", "ops", "msg");
    cli.init_named_board(&root, "team", "team", "msg");
    let ssh = "ssh -o 'ProxyCommand=proxy --token PRIVATE'";
    cli.expect_json(["board", "config", "--board", "ops", "--ssh-command", ssh]);
    let config = cli.expect_json(["board", "config", "--board", "ops"]);
    assert_eq!(config["board"]["ssh_command"].as_str(), Some(ssh));
    let single = cli.expect_json(["board", "doctor", "--board", "ops"]);
    let all = cli.expect_json(["board", "doctor", "--all-boards"]);
    assert_eq!(single, all["boards"][0]);
    assert!(!format!("{all:?}").contains("PRIVATE"));
    let pinned = &json_find(&single["checks"], "name", "binding")["details"];
    assert_eq!(pinned["ssh_command"].as_str(), Some("<redacted>"));
    assert_eq!(pinned["ssh_command_pinned"], Json::Bool(true));
    let plain = &json_find(&all["boards"][1]["checks"], "name", "binding")["details"];
    assert_eq!(plain["ssh_command"], Json::Null);
    assert_eq!(plain["ssh_command_pinned"], Json::Bool(false));
    let human = cli.run(["board", "doctor", "--all-boards"]);
    human.assert_ok();
    assert!(!human.stdout.contains("PRIVATE") && !human.stderr.contains("PRIVATE"));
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

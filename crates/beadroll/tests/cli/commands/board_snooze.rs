mod lifecycle;
mod returns;

use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};

use beadroll_git::Deadline;
use beadroll_store::{BoardStore, layout};
use beadroll_test_support::{Json, Sandbox, compact_json, json_find, parse_json, path_text};

use super::board_fixture::{BoardCli, detached_settings, make_ps_stub, remote_ref_oid};
use super::board_hook::cursor_entries;

const BODY: &str = "Private reminder test payload";
const PENDING: [&str; 5] = ["board", "pending", "--as", "bob", "--local"];

fn pending_board(sandbox: &Sandbox) -> (BoardCli<'_>, String) {
    let cli = BoardCli::in_root(sandbox, sandbox.root());
    cli.init_named_board(sandbox.root(), "board", "team", "msg");
    let id = ask(&cli, "team", "bob,carol");
    (cli, id)
}

fn ask(cli: &BoardCli<'_>, alias: &str, handles: &str) -> String {
    cli.expect_json([
        "board",
        "post",
        "general",
        BODY,
        "--board",
        alias,
        "--as",
        "alice",
        "--ask",
        handles,
        "--offline",
    ])["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn snooze(cli: &BoardCli<'_>, id: &str) -> Json {
    cli.expect_json(["board", "snooze", id, "--as", "bob", "--for", "1h30m"])
}

fn check_counts(cli: &BoardCli<'_>, active: i64, snoozed: i64) {
    let pending = cli.expect_json(PENDING);
    assert_eq!(pending["count"].as_i64(), Some(active), "{pending:?}");
    assert_eq!(pending["snoozed"].as_i64(), Some(snoozed), "{pending:?}");
    let hidden = cli.expect_json(PENDING.into_iter().chain(["--snoozed"]));
    assert_eq!(hidden["count"].as_i64(), Some(snoozed), "{hidden:?}");
}

#[test]
fn snooze_and_defer_share_a_required_action_and_duration_parser() {
    let sandbox = crate::sandbox();
    let (cli, id) = pending_board(&sandbox);
    for args in [
        &[][..],
        &["--clear", "--for", "1h"],
        &["--for", "--clear"],
        &["--for", "2h", "--for", "3h"],
    ] {
        cli.cmd(
            ["board", "snooze", &id, "--as", "bob"]
                .into_iter()
                .chain(args.iter().copied()),
        )
        .run_json()
        .assert_exit(2)
        .assert_error_code("USAGE");
    }
    for value in ["0", "0s", "noon", "10000000d"] {
        cli.cmd(["board", "defer", &id, "--as", "bob", "--for", value])
            .run_json()
            .assert_exit(1)
            .assert_error_code("VALIDATION");
    }
    cli.cmd(["board", "snooze", &id, "--as", "dana", "--for", "1h"])
        .run_json()
        .assert_exit(1)
        .assert_error_code("VALIDATION");
    cli.cmd([
        "board",
        "snooze",
        "msg-zzzzzzz",
        "--as",
        "bob",
        "--for",
        "1h",
    ])
    .run_json()
    .assert_exit(1)
    .assert_error_code("THREAD_NOT_FOUND");
    let schema = cli.expect_json(["schema", "board"]);
    let subcommands = &schema["commands"][0]["subcommands"];
    let command = json_find(subcommands, "name", "snooze");
    assert_eq!(command["aliases"][0].as_str(), Some("defer"));
    assert_eq!(
        command["required_groups"][0].as_str(),
        Some("snooze_action")
    );
    let pending = json_find(subcommands, "name", "pending");
    let fields = pending["project_target"]["fields"].as_array().unwrap();
    assert!(fields.contains(&Json::from("snoozed_until")));
    assert!(fields.contains(&Json::from("snoozed_until_ms")));
    let help = cli.run(["board", "defer", "--help"]);
    assert!(
        help.assert_ok()
            .stdout
            .contains("<THREAD_ID> <--for <DURATION>|--clear>")
    );
    check_counts(&cli, 1, 0);
}

fn assert_snoozed_queue(cli: &BoardCli<'_>, saved: &Json) {
    let queue = cli.run(PENDING);
    assert!(queue.assert_ok().stdout.contains("--snoozed"));
    assert!(!queue.stdout.contains(BODY));
    let hidden = cli.expect_json([
        "board",
        "queue",
        "--snoozed",
        "--actor",
        "bob",
        "--local",
        "--fields",
        "uid,snoozed_until,snoozed_until_ms",
    ]);
    let item = &hidden["items"][0];
    assert_eq!(item.as_object().unwrap().len(), 3);
    for key in ["uid", "snoozed_until", "snoozed_until_ms"] {
        assert_eq!(item[key], saved[key]);
    }
    let display = cli.run(PENDING.into_iter().chain(["--snoozed"]));
    assert!(
        display
            .assert_ok()
            .stdout
            .contains(saved["snoozed_until"].as_str().unwrap())
    );
}

#[test]
fn local_reminders_preserve_requests_inbox_hook_wait_journal_and_remote() {
    let sandbox = crate::sandbox();
    let (cli, id) = pending_board(&sandbox);
    let list = cli.expect_json(["board", "list"]);
    let team = &list["boards"][0];
    let dir = cli.store_path(team["dir"].as_str().unwrap());
    let segment = dir
        .join(layout::EVENTS)
        .join(team["replica"].as_str().unwrap())
        .join("000001.jsonl");
    let before = fs::read(&segment).unwrap();
    let remote = sandbox.root().join("board.git");
    let tip = remote_ref_oid(&remote);
    let read = ["board", "read", &id, "--as", "bob", "--local"];
    let thread = cli.expect_json(read);
    let inbox = ["board", "inbox", "--as", "bob", "--local", "--peek"];
    let unread = cli.expect_json(inbox);
    let saved = snooze(&cli, &id);
    assert_eq!(saved["changed"], Json::Bool(true));
    assert_eq!(saved["uid"], thread["thread"]["uid"]);
    let file = dir.join(layout::BOARD_SNOOZES);
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let records = fs::read_to_string(&file).unwrap();
    for absent in [BODY, "bob", "alice"] {
        assert!(!records.contains(absent));
    }
    check_counts(&cli, 0, 1);
    let record = &parse_json(&records).unwrap()["records"][0];
    assert_eq!(
        record["until_ms"].as_i64().unwrap() - record["since_ms"].as_i64().unwrap(),
        5_400_000
    );
    assert_snoozed_queue(&cli, &saved);
    assert_eq!(cli.expect_json(read), thread);
    assert_eq!(cli.expect_json(inbox), unread);
    let hook = cli.run(["board", "hook", "codex", "--actor", "bob"]);
    assert!(hook.assert_ok().stdout.contains(&id), "{hook:?}");
    assert!(!hook.stdout.contains(BODY));
    let waited = cli.expect_json([
        "board",
        "wait",
        "--inbox",
        "--local",
        "--as",
        "bob",
        "--timeout",
        "3s",
    ]);
    assert_eq!(waited["events"][0]["thread_id"].as_str(), Some(id.as_str()));
    assert!(cursor_entries(&dir).is_empty());
    let clear = [
        "board",
        "defer",
        saved["uid"].as_str().unwrap(),
        "--clear",
        "--as",
        "bob",
    ];
    assert_eq!(cli.expect_json(clear)["changed"], Json::Bool(true));
    assert_eq!(cli.expect_json(clear)["changed"], Json::Bool(false));
    check_counts(&cli, 1, 0);
    assert_eq!(fs::read(segment).unwrap(), before);
    assert_eq!(remote_ref_oid(&remote), tip);
    assert!(cursor_entries(&dir).is_empty());
}

#[test]
fn changed_requests_and_escalations_wake_but_plain_comments_do_not() {
    let sandbox = crate::sandbox();
    let (cli, id) = pending_board(&sandbox);
    snooze(&cli, &id);
    cli.expect_json([
        "board",
        "reply",
        &id,
        "More context",
        "--keep-awaiting",
        "--as",
        "alice",
        "--offline",
    ]);
    check_counts(&cli, 0, 1);
    cli.expect_json(["board", "ask", &id, "bob", "--as", "dana", "--offline"]);
    check_counts(&cli, 1, 0);
    snooze(&cli, &id);
    cli.expect_json(["board", "escalate", &id, "--as", "alice", "--offline"]);
    check_counts(&cli, 1, 0);
    snooze(&cli, &id);
    let hidden = cli.expect_json(PENDING.into_iter().chain(["--snoozed", "--kind", "fyi"]));
    assert_eq!(hidden["snoozed"].as_i64(), Some(0));
    let retract = ["board", "retract", &id, "--as", "alice", "--offline"];
    cli.expect_json(retract);
    check_counts(&cli, 0, 0);
    cli.expect_json(retract.into_iter().chain(["--undo"]));
    check_counts(&cli, 1, 0);
    snooze(&cli, &id);
    cli.expect_json(["board", "resolve", &id, "--as", "alice", "--offline"]);
    check_counts(&cli, 0, 0);
    cli.cmd(["board", "snooze", &id, "--as", "bob", "--for", "1d"])
        .run_json()
        .assert_exit(1)
        .assert_error_code("VALIDATION");
}

#[test]
fn session_ownership_and_explicit_shared_handles_have_independent_snoozes() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    cli.init_named_board(sandbox.root(), "board", "team", "msg");
    let id = ask(&cli, "team", "codex-demo");
    let session = |thread: &str, args: &[&str]| {
        cli.cmd(args)
            .env_remove("BEAD_ACTOR")
            .env("BEAD_AGENT", "codex")
            .env("BEAD_PROJECT", "demo")
            .env("BEAD_THREAD", thread)
            .expect_json()
    };
    session("first", &["board", "defer", &id, "--for", "1d"]);
    let query = ["board", "pending", "--local"];
    assert_eq!(session("first", &query)["count"].as_i64(), Some(0));
    assert_eq!(session("second", &query)["count"].as_i64(), Some(1));
    let shared = ["board", "pending", "--local", "--as", "codex-demo"];
    assert_eq!(session("first", &shared)["count"].as_i64(), Some(1));
    session(
        "first",
        &["board", "snooze", &id, "--for", "1h", "--as", "codex-demo"],
    );
    assert_eq!(session("second", &shared)["count"].as_i64(), Some(0));
    assert_eq!(session("second", &query)["count"].as_i64(), Some(1));
}

#[test]
fn pending_counts_are_private_to_the_caller_and_store_generation() {
    let sandbox = crate::sandbox();
    let (cli, id) = pending_board(&sandbox);
    snooze(&cli, &id);
    let carol = ["board", "pending", "--as", "carol", "--local"];
    assert_eq!(cli.expect_json(carol)["count"].as_i64(), Some(1));
    cli.expect_json(["board", "snooze", &id, "--as", "carol", "--for", "30m"]);
    cli.expect_json(["board", "snooze", &id, "--as", "bob", "--clear"]);
    assert_eq!(cli.expect_json(carol)["snoozed"].as_i64(), Some(1));
    check_counts(&cli, 1, 0);
    snooze(&cli, &id);
    cli.init_named_board(sandbox.root(), "second", "ops", "msg");
    ask(&cli, "ops", "bob");
    let all = cli.expect_json(PENDING.into_iter().chain(["--all-boards"]));
    assert_eq!(all["items"][0]["board"].as_str(), Some("ops"));
    assert_eq!(all["snoozed"].as_i64(), Some(1));
    assert_eq!(all["count"].as_i64(), Some(1));
    let hidden = cli.expect_json(PENDING.into_iter().chain(["--all-boards", "--snoozed"]));
    assert_eq!(hidden["items"][0]["board"].as_str(), Some("team"));
    cli.expect_json(["board", "sync", "--board", "team"]);
    let left = cli.expect_json(["board", "leave", "team", "--forget"]);
    let remote = sandbox.root().join("board.git");
    let joined = cli.expect_json([
        "board",
        "join",
        path_text(&remote),
        "--alias",
        "team",
        "--default",
    ]);
    assert_ne!(left["dir"], joined["dir"]);
    check_counts(&cli, 1, 0);
}

#[test]
fn retained_rejoin_preserves_the_original_handles_reminder_across_handle_changes() {
    let sandbox = crate::sandbox();
    let (cli, id) = pending_board(&sandbox);
    let path = make_ps_stub(sandbox.root());
    let configured = || {
        cli.human_cmd(path.as_os_str(), ["board", "pending", "--local"])
            .expect_json()
    };
    cli.expect_json(["board", "config", "--board", "team", "--handle", "bob"]);
    snooze(&cli, &id);
    assert_eq!(configured()["snoozed"].as_i64(), Some(1));
    cli.expect_json(["board", "config", "--board", "team", "--handle", "carol"]);
    assert_eq!(configured()["count"].as_i64(), Some(1));
    cli.expect_json(["board", "sync"]);
    let left = cli.expect_json(["board", "leave", "team"]);
    let remote = sandbox.root().join("board.git");
    let joined = cli.expect_json([
        "board",
        "join",
        path_text(&remote),
        "--alias",
        "team",
        "--default",
        "--handle",
        "bob",
    ]);
    assert_eq!(left["dir"], joined["dir"]);
    assert_eq!(configured()["snoozed"].as_i64(), Some(1));
    check_counts(&cli, 0, 1);
}

#[test]
fn both_prime_views_count_reminders_without_leaking_journal_text_or_blocking_global_prime() {
    let (sandbox, machine) = crate::tracker("snooze-prime");
    let cli = BoardCli::new(&sandbox, machine.checkout(), machine.home());
    cli.init_named_board(sandbox.root(), "board", "team", "msg");
    let id = ask(&cli, "team", "bob");
    snooze(&cli, &id);
    let board_prime = cli.expect_json(["board", "prime", "--as", "bob", "--local"]);
    let store = BoardStore::open_alias(detached_settings(&cli.home, &cli.work), "team").unwrap();
    let _lock = store.lock_ws(Deadline::Never, None).unwrap();
    let prime = machine
        .cmd(["prime"])
        .env("BEAD_ACTOR", "bob")
        .expect_json();
    for counts in [&board_prime["counts"], &prime["boards"][0]] {
        assert_eq!(counts["pending"].as_i64(), Some(0), "{counts:?}");
        assert_eq!(counts["snoozed"].as_i64(), Some(1));
        assert_eq!(counts["unread"].as_i64(), Some(1));
    }
    for doc in [&prime, &board_prime] {
        assert!(!compact_json(doc).contains(BODY));
    }
    fs::write(store.dir().join(layout::BOARD_SNOOZES), BODY).unwrap();
    let bad = machine
        .cmd(["prime"])
        .env("BEAD_ACTOR", "bob")
        .expect_json();
    let counts = &bad["boards"][0];
    assert_eq!(counts["pending"].as_i64(), Some(1));
    assert_eq!(counts["snoozes_unavailable"], Json::Bool(true));
    assert!(!compact_json(&bad).contains(BODY));
    let human = machine.cmd(["prime"]).env("BEAD_ACTOR", "bob").run();
    assert!(human.assert_ok().stdout.contains("snoozes unavailable"));
    assert!(!human.stdout.contains(BODY));
}

#[test]
fn corrupt_or_symlinked_reminders_warn_reveal_all_work_and_refuse_overwrite() {
    let sandbox = crate::sandbox();
    let (cli, id) = pending_board(&sandbox);
    snooze(&cli, &id);
    let path = cli
        .store_path(&cli.board_dir_name("team"))
        .join(layout::BOARD_SNOOZES);
    let target = sandbox.root().join("good");
    fs::rename(&path, &target).unwrap();
    let original = fs::read(&target).unwrap();
    symlink(&target, &path).unwrap();
    let pending = cli.cmd(PENDING).run_json();
    assert_eq!(pending.assert_json()["count"].as_i64(), Some(1));
    assert!(pending.stderr.contains("snoozes.json"));
    assert_eq!(
        pending.assert_json()["snoozes_unavailable"],
        Json::Bool(true)
    );
    cli.cmd(["board", "snooze", &id, "--as", "bob", "--clear"])
        .run_json()
        .assert_exit(1);
    assert_eq!(fs::read(target).unwrap(), original);
    fs::remove_file(&path).unwrap();
    fs::write(&path, "SECRET_CORRUPT_BYTES").unwrap();
    let prime = cli
        .cmd(["board", "prime", "--as", "bob", "--local"])
        .run_json();
    let counts = &prime.assert_json()["counts"];
    assert_eq!(counts["pending"].as_i64(), Some(1));
    assert_eq!(counts["snoozes_unavailable"], Json::Bool(true));
    assert!(prime.stderr.contains("snoozes.json"));
    assert!(!prime.stderr.contains("SECRET_CORRUPT_BYTES"));
    let hidden = cli.run(PENDING.into_iter().chain(["--snoozed"]));
    assert!(hidden.assert_ok().stdout.contains(&id));
    assert!(hidden.stderr.contains("snoozes.json"));
    cli.cmd(["board", "snooze", &id, "--for", "1d", "--as", "bob"])
        .run_json()
        .assert_exit(1)
        .assert_error_code("CONFIG");
    assert_eq!(fs::read_to_string(path).unwrap(), "SECRET_CORRUPT_BYTES");
}

use std::time::Duration;

use beadroll_store::layout;
use beadroll_test_support::{Machine, parse_json, prepend_path};
use rustix::process::Signal;

use super::super::board_fixture::{BoardCli, interrupt_board_during_git, make_ps_stub};
use super::init_board_env;

pub(super) fn assert_publication_warning(
    run: &beadroll_test_support::Run,
    expected_publication: &str,
    expected_code: &str,
) {
    let expected_sync_cmd = "bead board sync --board ops";
    run.assert_ok();
    let doc = parse_json(&run.stdout).unwrap();
    assert_eq!(
        doc["publication"].as_str(),
        Some(expected_publication),
        "{doc:?}"
    );
    let warn_doc = parse_json(&run.stderr).unwrap();
    assert_eq!(
        warn_doc["warning"]["code"].as_str(),
        Some(expected_code),
        "{warn_doc:?}"
    );
    let warn_msg = warn_doc["warning"]["message"].as_str().unwrap();
    assert!(
        warn_msg.contains(expected_sync_cmd),
        "warning must name {expected_sync_cmd}: {warn_doc:?}"
    );
    assert!(!warn_msg.contains("run `bead board sync`"), "{warn_msg}");
    if expected_publication == "unknown" {
        assert!(
            warn_msg.contains(&format!(
                "run `{expected_sync_cmd}` again once the cause is fixed"
            )),
            "{warn_msg}"
        );
    }
}

#[test]
fn board_mutations_exit_zero_with_explicit_publication_and_json_stderr_warnings() {
    let (sandbox, machine) = crate::fresh_this_build_machine("board");
    let root = sandbox.root().join("board-durable-exit0");
    let cli = init_board_env(&sandbox, &root, "pub-board", "ops");

    // 1. Confirmed online write: exit 0, publication="confirmed", empty stderr.
    let confirmed = cli.run([
        "board",
        "post",
        "general",
        "online ok",
        "--as",
        "alice",
        "--json",
    ]);
    confirmed.assert_ok();
    assert!(
        confirmed.stderr.trim().is_empty(),
        "stderr={}",
        confirmed.stderr
    );
    let doc = parse_json(&confirmed.stdout).unwrap();
    assert_eq!(doc["publication"].as_str(), Some("confirmed"));

    // 2. `--offline` write: exit 0, publication="unconfirmed", valid JSON stderr warning.
    let offline = cli.run([
        "board",
        "post",
        "general",
        "offline post",
        "--offline",
        "--as",
        "alice",
        "--json",
    ]);
    assert_publication_warning(&offline, "unconfirmed", "UNPUBLISHED");

    // 3. Online write falling back on unreachable pre-write pull: exit 0, publication="unconfirmed".
    let unreachable = cli
        .pinned(
            &machine,
            [
                "board",
                "post",
                "general",
                "pull failed",
                "--as",
                "alice",
                "--json",
            ],
        )
        .failpoints("fetch.result=error(REMOTE_UNREACHABLE)")
        .run();
    assert_publication_warning(&unreachable, "unconfirmed", "REMOTE_UNREACHABLE");

    // 4. Online write with lost push reply (`push.reply=fail-reply`): exit 0, publication="unknown",
    //    uncertain-push.json retained, valid JSON stderr warning.
    let unknown = cli
        .pinned(
            &machine,
            [
                "board",
                "post",
                "general",
                "lost reply",
                "--as",
                "alice",
                "--json",
            ],
        )
        .failpoints("push.reply=fail-reply")
        .run();
    assert_publication_warning(&unknown, "unknown", "REMOTE_UNREACHABLE");

    let list = cli.expect_json(["board", "list"]);
    let dir = list["boards"][0]["dir"].as_str().unwrap();
    assert!(
        cli.store_path(dir)
            .join(layout::BOARD_UNCERTAIN_PUSH)
            .exists(),
        "uncertain-push.json must be retained on unknown publication"
    );

    // Follow-up sync reconciles and publishes cleanly.
    let synced = cli.expect_json(["board", "sync", "--board", "ops"]);
    assert_eq!(synced["publication"].as_str(), Some("confirmed"));

    verify_combined_warning_and_offline_noop(&cli, &machine);
}

fn verify_combined_warning_and_offline_noop(cli: &BoardCli<'_>, machine: &Machine) {
    // 5. Combined post-append cache failure + `--offline`: stderr remains ONE valid JSON
    //    document, and `id` falls back cleanly to the unambiguous full UUID.
    let combined = cli
        .pinned(
            machine,
            [
                "board",
                "post",
                "general",
                "cache fail offline",
                "--offline",
                "--as",
                "alice",
                "--json",
            ],
        )
        .failpoints("board.after-append=error(IO)")
        .run();
    assert_publication_warning(&combined, "unconfirmed", "IO");
    let combined_doc = parse_json(&combined.stdout).unwrap();
    let combined_uid = combined_doc["uid"].as_str().unwrap();
    assert_eq!(
        combined_doc["id"].as_str(),
        Some(combined_uid),
        "cache-refresh failure must fall back to full UUID, not unverified prefix: {combined_doc:?}"
    );
    let combined_warn = parse_json(&combined.stderr).unwrap();
    assert!(
        combined_warn["warning"]["message"]
            .as_str()
            .unwrap()
            .contains("cache refresh"),
        "{combined_warn:?}"
    );

    // 6. Offline NoOp with prior unpublished writes emits accurate non-saving warning wording.
    let noop_offline = cli.run([
        "board",
        "reopen",
        combined_uid,
        "--offline",
        "--as",
        "alice",
        "--json",
    ]);
    assert_publication_warning(&noop_offline, "unconfirmed", "UNPUBLISHED");
    let noop_warn = parse_json(&noop_offline.stderr).unwrap();
    let noop_msg = noop_warn["warning"]["message"].as_str().unwrap();
    assert!(
        noop_msg.contains("no change written"),
        "expected NoOp warning wording, got {noop_msg:?}"
    );
}

#[test]
fn headless_writes_explain_why_the_configured_human_handle_cannot_be_used() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("headless-write");
    let cli = init_board_env(&sandbox, &root, "headless", "ops");
    cli.expect_json(["board", "config", "--handle", "alice"]);
    let path = prepend_path(&make_ps_stub(&root));
    let args = ["board", "post", "general", "hello", "--offline"];
    let human = cli.human_cmd(&path, args).run();
    human.assert_exit(1);
    let json = cli
        .human_cmd(&path, args.into_iter().chain(["--json"]))
        .run();
    json.assert_exit(1).assert_error_code("CONFIG");
    let error = parse_json(&json.stderr).unwrap();
    let hint = error["error"]["hint"].as_str().unwrap();
    for text in ["terminal", "--as HANDLE", "BEAD_ACTOR=HANDLE"] {
        assert!(hint.contains(text), "{hint}");
    }
    assert!(human.stderr.contains(hint), "{}", human.stderr);
    assert!(!hint.contains(".beadroll.json"), "{hint}");
    let list = cli.expect_json(["board", "read", "--local", "--all"]);
    assert_eq!(list["total"].as_i64(), Some(0));
}

#[test]
fn board_write_cancelled_after_push_started_exits_zero_with_unknown_publication() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-cancel-after-push");
    let cli = init_board_env(&sandbox, &root, "cancel-board", "ops");

    let cmd = cli.cmd([
        "board",
        "post",
        "general",
        "cancel mid push",
        "--as",
        "alice",
        "--json",
    ]);
    let output =
        interrupt_board_during_git(&sandbox, cmd, "push", Signal::TERM, Duration::from_secs(10));
    let doc = output.assert_json();
    assert_eq!(doc["publication"].as_str(), Some("unknown"), "{doc:?}");
    assert_eq!(
        doc["id"].as_str(),
        doc["uid"].as_str(),
        "failed exchange must fall back to unambiguous full UUID: {doc:?}"
    );
    let tid = doc["id"].as_str().unwrap();
    let warn = parse_json(&output.stderr).unwrap();
    assert!(
        warn["warning"]["message"]
            .as_str()
            .unwrap()
            .contains("bead board sync --board ops"),
        "{warn:?}"
    );

    // Durable locally even after cancel-mid-push, and reconciles cleanly via sync.
    let read = cli.expect_json(["board", "read", tid, "--local"]);
    assert_eq!(
        read["thread"]["messages"][0]["body"].as_str(),
        Some("cancel mid push")
    );
    let synced = cli.expect_json(["board", "sync", "--board", "ops"]);
    assert_eq!(synced["publication"].as_str(), Some("confirmed"));
}

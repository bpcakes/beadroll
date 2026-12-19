use std::path::Path;
use std::time::Duration;

use beadroll_core::board::{BoardCaller, DEFAULT_BOARD_REF};
use beadroll_store::{cursor_file_name, layout};
use beadroll_test_support::{
    Gate, Json, Open, ProcessGroup, git, parse_json, path_text, shell_quoted,
};
use rustix::process::Signal;

use super::super::board_fixture::pinned_board;
use super::{StreamChild, board_dir, fake_git_exec_dir, init_board, join_board, post_msg};

fn init_peer_board(
    root: &Path,
    work: &Path,
    home: &Path,
    alias: &str,
    prefix: &str,
) -> std::path::PathBuf {
    let remote = root.join(format!("{alias}.git"));
    std::fs::create_dir_all(&remote).unwrap();
    git(["init", "--bare"], Some(&remote));
    crate::sandbox()
        .cmd([
            "board",
            "init",
            "--remote",
            path_text(&remote),
            "--alias",
            alias,
            "--prefix",
            prefix,
        ])
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json();
    remote
}

fn clear_meta(work: &Path, home: &Path, alias: &str) {
    let dir = board_dir(work, home, alias);
    let meta = home.join(".boards").join(&dir).join("meta.json");
    if meta.exists() {
        std::fs::remove_file(&meta).unwrap();
    }
}

#[test]
fn board_wait_all_boards_delivers_healthy_board_under_short_timeout_when_peer_stalls() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-short-timeout-stalled");
    let alpha = init_board(&root, "stalled-alpha", "alp");
    let beta_remote = init_peer_board(&root, &alpha.work, &alpha.home, "healthy-beta", "bet");

    let work2 = root.join("work2");
    let home2 = root.join("home2");
    join_board(&beta_remote, &work2, &home2, "healthy-beta");
    post_msg(
        &work2,
        &home2,
        "healthy-beta",
        "ops",
        "urgent under short timeout @georg",
        "bob",
    );

    clear_meta(&alpha.work, &alpha.home, "stalled-alpha");
    clear_meta(&alpha.work, &alpha.home, "healthy-beta");

    let fake_exec = root.join("git-exec");
    fake_git_exec_dir(
        &fake_exec,
        "case \"$*\" in *stalled-alpha.git*) sleep 30 ;; esac",
    );

    // Total timeout is 4s; parallel polling + clamped per-board budget must deliver healthy-beta!
    let batch = sandbox
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--all-boards",
            "--timeout",
            "4s",
            "--interval",
            "15s",
            "--as",
            "georg",
        ])
        .cwd(&alpha.work)
        .env("BEAD_HOME", &alpha.home)
        .env("GIT_EXEC_PATH", &fake_exec)
        .expect_json();
    let bodies: Vec<&str> = batch["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["body"].as_str())
        .collect();
    assert!(
        bodies.contains(&"urgent under short timeout @georg"),
        "healthy board must deliver before short deadline despite stalled peer: {batch:?}"
    );
}

#[test]
fn board_wait_all_boards_isolates_manifest_missing_and_corrupt_shared_cursor() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-non-transient-isolation");
    let alpha = init_board(&root, "broken-alpha", "alp");
    init_peer_board(&root, &alpha.work, &alpha.home, "healthy-beta", "bet");

    post_msg(
        &alpha.work,
        &alpha.home,
        "broken-alpha",
        "eng",
        "stale-alpha @georg",
        "alice",
    );
    post_msg(
        &alpha.work,
        &alpha.home,
        "healthy-beta",
        "ops",
        "good-beta @georg",
        "bob",
    );

    // Delete the remote board ref on broken-alpha -> ManifestMissing (non-transient!).
    git(["update-ref", "-d", DEFAULT_BOARD_REF], Some(&alpha.remote));
    clear_meta(&alpha.work, &alpha.home, "broken-alpha");

    let cursor_path = root.join("isolated-cursor.json");
    let batch = sandbox
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--all-boards",
            "--cursor-file",
            path_text(&cursor_path),
            "--timeout",
            "5s",
            "--as",
            "georg",
        ])
        .cwd(&alpha.work)
        .env("BEAD_HOME", &alpha.home)
        .expect_json();
    let boards: Vec<&str> = batch["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["board"].as_str())
        .collect();
    assert_eq!(
        boards,
        vec!["healthy-beta"],
        "ManifestMissing board must NOT emit stale local events: {batch:?}"
    );
    assert!(
        batch["skipped"].as_array().is_some_and(|arr| arr
            .iter()
            .any(|s| s["board"].as_str() == Some("broken-alpha"))),
        "ManifestMissing board should be reported in skipped: {batch:?}"
    );
}

#[test]
fn board_wait_all_boards_skips_corrupt_shared_cursor_and_recovers_when_repaired() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-corrupt-cursor-recovery");
    let alpha = init_board(&root, "alpha", "alp");
    init_peer_board(&root, &alpha.work, &alpha.home, "beta", "bet");

    post_msg(
        &alpha.work,
        &alpha.home,
        "alpha",
        "eng",
        "alpha ok @georg",
        "alice",
    );
    post_msg(
        &alpha.work,
        &alpha.home,
        "beta",
        "ops",
        "beta recovered @georg",
        "bob",
    );

    // Corrupt georg's shared inbox cursor inside beta so beta fails at startup.
    let beta_dir = board_dir(&alpha.work, &alpha.home, "beta");
    let caller = BoardCaller::by_handle("georg").unwrap();
    let cursors = alpha
        .home
        .join(".boards")
        .join(&beta_dir)
        .join(layout::BOARD_CURSORS);
    std::fs::create_dir_all(&cursors).unwrap();
    let corrupt_cursor = cursors.join(cursor_file_name(&caller));
    std::fs::write(&corrupt_cursor, b"{not valid json").unwrap();

    let cmd = sandbox
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--all-boards",
            "--local",
            "--stream",
            "--interval",
            "50ms",
            "--timeout",
            "30s",
            "--as",
            "georg",
        ])
        .cwd(&alpha.work)
        .env("BEAD_HOME", &alpha.home)
        .command();
    let child = StreamChild::spawn(cmd);

    // Alpha delivers immediately while beta is skipped at startup.
    let first = child.next_json(Duration::from_secs(15));
    assert_eq!(first["board"].as_str(), Some("alpha"), "{first:?}");

    // Repair beta's corrupt shared cursor while `wait` is running -> beta must recover & stream!
    std::fs::remove_file(&corrupt_cursor).unwrap();
    let recovered = child.next_matching(Duration::from_secs(15), |e| {
        e["board"].as_str() == Some("beta") && e["body"].as_str() == Some("beta recovered @georg")
    });
    assert_eq!(recovered["type"].as_str(), Some("message"));

    child.send_signal(Signal::INT);
    let (status, stderr) = child.wait_exit(Duration::from_secs(5));
    assert_eq!(status.code(), Some(130));
    assert!(
        stderr.contains("beta"),
        "startup skip warning for beta must appear on stderr: {stderr:?}"
    );
}

#[test]
fn board_wait_single_batch_emits_warnings_on_stderr_even_when_timing_out() {
    let (sandbox, machine) = crate::fresh_this_build_machine("watch");
    let root = sandbox.root().join("board-wait-timeout-warnings");
    let env = init_board(&root, "alpha", "alp");
    clear_meta(&env.work, &env.home, "alpha");
    let run = pinned_board(
        &machine,
        &env.work,
        &env.home,
        [
            "board",
            "wait",
            "--inbox",
            "--board",
            "alpha",
            "--interval",
            "100ms",
            "--timeout",
            "1500ms",
            "--as",
            "georg",
        ],
    )
    .failpoints("fetch.result@always=error(REMOTE_UNREACHABLE)")
    .run_json();
    assert_eq!(run.returncode(), 1, "{run:?}");
    let stderr_docs: Vec<Json> = run
        .stderr
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| parse_json(l).unwrap_or_else(|e| panic!("bad stderr JSON {l:?}: {e}")))
        .collect();
    assert!(
        stderr_docs
            .iter()
            .any(|d| d["warning"]["code"].as_str() == Some("REMOTE_UNREACHABLE")),
        "single-batch timeout must emit warning JSON on stderr: {stderr_docs:?}"
    );
    assert!(
        stderr_docs
            .iter()
            .any(|d| d["error"]["code"].as_str() == Some("TIMEOUT")),
        "single-batch timeout must emit TIMEOUT error on stderr: {stderr_docs:?}"
    );
}

#[test]
fn board_wait_concurrent_watchers_share_one_fetch_under_transport_lock() {
    let (sandbox, machine) = crate::fresh_this_build_machine("watch");
    let root = sandbox.root().join("board-wait-shared-fetch");
    let env = init_board(&root, "alpha", "alp");
    post_msg(
        &env.work,
        &env.home,
        "alpha",
        "eng",
        "hello @georg",
        "alice",
    );
    clear_meta(&env.work, &env.home, "alpha");

    let fetch_log = root.join("fetch-count.log");
    let release = Open(root.join("fetch-release"));
    let gate = Gate::new(&sandbox, "second-watcher");
    let fake_exec = root.join("git-exec-shared");
    // Hold Watcher 1 inside upload-pack (holding transport.lock) until Watcher 2 has passed the
    // unlocked pre-check and is ready to enter pull_board_if_last_sync_stale.
    fake_git_exec_dir(
        &fake_exec,
        &format!(
            "echo fetch >> {}\n{}",
            shell_quoted(&fetch_log),
            release.shell_wait(),
        ),
    );
    let command = || {
        pinned_board(
            &machine,
            &env.work,
            &env.home,
            [
                "board",
                "wait",
                "--inbox",
                "--board",
                "alpha",
                "--interval",
                "10m",
                "--timeout",
                "10s",
                "--as",
                "georg",
                "--json",
            ],
        )
        .env("GIT_EXEC_PATH", &fake_exec)
    };
    let mut first = command().spawn(ProcessGroup::Inherited);
    first.wait_for(&fetch_log, Duration::from_secs(5));
    let (second, ()) = gate.run_at("wait.before-transport-pull", command(), || drop(release));
    let first = first.communicate(Duration::from_secs(10));

    let count = std::fs::read_to_string(&fetch_log)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .count();
    assert_eq!(
        count, 1,
        "concurrent watchers must re-check last_sync under transport.lock and share one fetch"
    );
    let doc1 = first.assert_json();
    let doc2 = second.assert_json();
    assert_eq!(doc1["count"].as_i64(), Some(1));
    assert_eq!(doc2["count"].as_i64(), Some(1));
}

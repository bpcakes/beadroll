use std::time::Duration;

use beadroll_test_support::{Json, git, parse_json, path_text, shell_quoted, within};
use rustix::process::Signal;

use super::{
    StreamChild, board_dir, fake_git_exec_dir, init_board, join_board, pid_alive, post_msg,
    wait_pid_log_nonempty,
};

#[test]
fn board_wait_all_boards_isolates_stalled_and_unreachable_boards() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-all-boards-isolation");
    let alpha = init_board(&root, "stalled-alpha", "alp");
    let beta_remote = root.join("healthy-beta.git");
    std::fs::create_dir_all(&beta_remote).unwrap();
    git(["init", "--bare"], Some(&beta_remote));
    sandbox
        .cmd([
            "board",
            "init",
            "--remote",
            path_text(&beta_remote),
            "--alias",
            "healthy-beta",
            "--prefix",
            "bet",
        ])
        .cwd(&alpha.work)
        .env("BEAD_HOME", &alpha.home)
        .expect_json();

    // Join healthy-beta from a second home so posts arrive via remote fetch.
    let work2 = root.join("work2");
    let home2 = root.join("home2");
    join_board(&beta_remote, &work2, &home2, "healthy-beta");

    // Clear `meta.json` on both boards so `wait` pulls both immediately.
    for alias in ["stalled-alpha", "healthy-beta"] {
        let dir = board_dir(&alpha.work, &alpha.home, alias);
        let meta = alpha.home.join(".boards").join(&dir).join("meta.json");
        if meta.exists() {
            std::fs::remove_file(&meta).unwrap();
        }
    }

    // Intercept `git-upload-pack` so ONLY `stalled-alpha.git` hangs 30s while `healthy-beta.git` runs immediately.
    let stalled_log = root.join("stalled-pids");
    std::fs::write(&stalled_log, "").unwrap();
    let fake_exec = root.join("git-exec");
    fake_git_exec_dir(
        &fake_exec,
        &format!(
            "case \"$*\" in *stalled-alpha.git*) echo $$ >> {}; sleep 30 ;; esac",
            shell_quoted(&stalled_log)
        ),
    );

    let cmd = sandbox
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--all-boards",
            "--stream",
            "--interval",
            "100ms",
            "--timeout",
            "15s",
            "--as",
            "georg",
        ])
        .cwd(&alpha.work)
        .env("BEAD_HOME", &alpha.home)
        .env("GIT_EXEC_PATH", &fake_exec)
        .command();
    let child = StreamChild::spawn(cmd);

    // Post on healthy-beta from home2; even while stalled-alpha hangs, healthy-beta must stream promptly!
    post_msg(
        &work2,
        &home2,
        "healthy-beta",
        "ops",
        "beta still healthy @georg",
        "bob",
    );
    let ev = child.next_matching(Duration::from_secs(10), |e| {
        e["board"].as_str() == Some("healthy-beta")
            && e["body"].as_str() == Some("beta still healthy @georg")
    });
    assert_eq!(ev["type"].as_str(), Some("message"));

    let stalled_pids = wait_pid_log_nonempty(&stalled_log, Duration::from_secs(5));
    child.send_signal(Signal::INT);
    let (status, stderr) = child.wait_exit(Duration::from_secs(5));
    assert_eq!(status.code(), Some(130));
    assert!(
        stderr.contains("stalled-alpha"),
        "stderr should warn about stalled board: {stderr:?}"
    );
    within(Duration::from_secs(10), || {
        !stalled_pids.iter().any(|p| pid_alive(*p))
    });
}

#[test]
fn board_wait_aborts_with_not_joined_when_store_is_forgotten_during_poll() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-forgotten");
    let env = init_board(&root, "alpha", "alp");
    post_msg(
        &env.work,
        &env.home,
        "alpha",
        "eng",
        "ready @georg",
        "alice",
    );

    let cmd = sandbox
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--board",
            "alpha",
            "--local",
            "--stream",
            "--interval",
            "50ms",
            "--timeout",
            "10s",
            "--as",
            "georg",
            "--json",
        ])
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .command();
    let child = StreamChild::spawn(cmd);

    // Wait for initial event so we know `wait` is actively polling.
    let first = child.next_json(Duration::from_secs(5));
    assert_eq!(first["body"].as_str(), Some("ready @georg"));

    // Forget the board store while `wait` is running!
    sandbox
        .cmd(["board", "leave", "alpha", "--forget"])
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .expect_json();

    let (status, stderr) = child.wait_exit(Duration::from_secs(5));
    assert_eq!(status.code(), Some(1), "stderr={stderr}");
    let err_doc: Json = parse_json(stderr.trim())
        .unwrap_or_else(|e| panic!("expected JSON error on stderr ({e}): {stderr:?}"));
    assert_eq!(
        err_doc["error"]["code"].as_str(),
        Some("NOT_JOINED"),
        "{err_doc:?}"
    );
}

#[test]
fn board_wait_refreshes_the_new_remote_immediately_after_rebind() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-rebind");
    let env = init_board(&root, "alpha", "alp");
    post_msg(&env.work, &env.home, "alpha", "eng", "existing", "alice");
    let mirror = root.join("mirror.git");
    git(
        [
            "clone",
            "--mirror",
            path_text(&env.remote),
            path_text(&mirror),
        ],
        Some(&root),
    );
    let author_home = root.join("author");
    join_board(&mirror, &env.work, &author_home, "beta");
    let new = post_msg(&env.work, &author_home, "beta", "eng", "new", "bob");
    assert_eq!(new["publication"].as_str(), Some("confirmed"));

    let dir = board_dir(&env.work, &env.home, "alpha");
    let attempt = env.home.join(".boards").join(dir).join("hook-pull-attempt");
    std::fs::write(&attempt, "1").unwrap();
    let run = |args: &[&str]| sandbox.cmd(args).cwd(&env.work).env("BEAD_HOME", &env.home);
    run(&["board", "rebind", "alpha", path_text(&mirror)]).expect_json();
    let waited = run(&[
        "board",
        "wait",
        "--inbox",
        "--board",
        "alpha",
        "--as",
        "georg",
        "--interval",
        "10m",
        "--timeout",
        "5s",
    ])
    .expect_json();
    let events = waited["events"].as_array().unwrap();
    assert!(events.iter().any(|e| e["id"] == new["id"]), "{waited:?}");
    assert!(!attempt.exists(), "old hook backoff survived rebind");
}

#[test]
fn board_wait_sync_throttle_skips_fresh_pulls_and_ignores_future_last_sync() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-throttle");
    let env = init_board(&root, "alpha", "alp");
    post_msg(
        &env.work,
        &env.home,
        "alpha",
        "eng",
        "unread @georg",
        "alice",
    );

    let fetch_log = root.join("fetch-log");
    std::fs::write(&fetch_log, "").unwrap();
    let fake_exec = root.join("git-exec-throttle");
    fake_git_exec_dir(
        &fake_exec,
        &format!("echo fetch >> {}", shell_quoted(&fetch_log)),
    );

    // Fresh `last_sync` within `--interval 10m` must throttle the remote pull -> 0 fetches.
    let fresh = sandbox
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--board",
            "alpha",
            "--interval",
            "10m",
            "--timeout",
            "5s",
            "--as",
            "georg",
        ])
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .env("GIT_EXEC_PATH", &fake_exec)
        .expect_json();
    assert_eq!(fresh["stale"], Json::Bool(false), "{fresh:?}");
    assert!(
        std::fs::read_to_string(&fetch_log)
            .unwrap()
            .trim()
            .is_empty(),
        "fresh last_sync must skip remote pull"
    );

    // Rewrite `meta.json` with a future `last_sync` (clock jumped backward): MUST NOT throttle!
    let dir = board_dir(&env.work, &env.home, "alpha");
    let meta_path = env.home.join(".boards").join(&dir).join("meta.json");
    let before_text = std::fs::read_to_string(&meta_path).unwrap();
    let meta: Json = parse_json(&before_text).unwrap();
    let old_ts = meta["last_sync"].as_str().unwrap();
    let future_text = before_text.replace(old_ts, "2099-01-01T00:00:00Z");
    std::fs::write(&meta_path, future_text).unwrap();

    let backward = sandbox
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--board",
            "alpha",
            "--interval",
            "10m",
            "--timeout",
            "5s",
            "--as",
            "georg",
        ])
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .env("GIT_EXEC_PATH", &fake_exec)
        .expect_json();
    assert_eq!(backward["stale"], Json::Bool(false), "{backward:?}");
    assert!(
        !std::fs::read_to_string(&fetch_log)
            .unwrap()
            .trim()
            .is_empty(),
        "future last_sync must not throttle remote pull"
    );
}

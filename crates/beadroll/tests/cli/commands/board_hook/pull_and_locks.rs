use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use beadroll_core::board::DEFAULT_BOARD_REF;
use beadroll_git::Deadline;
use beadroll_store::{
    BoardStore, ColdReplayPolicy, board_projection_path, layout,
    load_board_snapshot_readonly_with_policy,
};
use beadroll_test_support::{executable, git, git_on_path, shell_quoted};

use super::{
    backdate_last_sync, cursor_entries, detached_settings, init_board, init_git_checkout,
    join_board, make_bare_remote, store_dir_for,
};

fn prepend_path(dir: &Path) -> String {
    let existing = std::env::var("PATH").unwrap_or_default();
    format!("{}:{existing}", dir.display())
}

fn remote_ref_oid(remote: &Path) -> String {
    git(["rev-parse", DEFAULT_BOARD_REF], Some(remote))
        .trim()
        .to_owned()
}

#[test]
fn board_hook_skips_fetch_when_transport_or_ws_lock_is_held_and_reads_cache_without_hanging() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("hook-held-locks");
    let work = root.join("repo");
    let home = root.join("home");
    init_git_checkout(&work, "https://example.com/org/repo.git");
    let remote = make_bare_remote(&root, "locks.git");
    init_board(&sandbox, &work, &home, &remote, "team");

    let posted = sandbox
        .cmd([
            "board",
            "post",
            "repo/alerts",
            "Cached notice target",
            "--kind",
            "approval",
            "--ask",
            "claude-repo",
            "--as",
            "alice",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    let tid = posted["id"].as_str().unwrap().to_owned();
    let store_dir = store_dir_for(&home, "team");
    backdate_last_sync(&store_dir);

    let settings = detached_settings(&home, &work);
    let store = BoardStore::open_alias(Arc::clone(&settings), "team").unwrap();
    let fetch_marker = root.join("fetch-invoked");
    let bin = root.join("bin-mark-fetch");
    std::fs::create_dir_all(&bin).unwrap();
    let real_git = shell_quoted(git_on_path());
    let marker_q = shell_quoted(&fetch_marker);
    executable(
        bin.join("git"),
        format!(
            "#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"fetch\" ]; then printf hit >> {marker_q}; fi\ndone\nexec {real_git} \"$@\"\n"
        ),
    );

    // 1. Held transport.lock: hook skips pull immediately (never invokes git fetch) and reads cache.
    let transport_lock = store.lock_transport(Deadline::Never, None).unwrap();
    let started = Instant::now();
    let run = sandbox
        .cmd(["board", "hook", "claude", "--timeout", "1s"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .env("PATH", prepend_path(&bin))
        .run();
    let elapsed = started.elapsed();
    run.assert_ok();
    assert!(
        elapsed < Duration::from_secs(3),
        "held transport.lock stalled hook for {elapsed:?}"
    );
    assert!(run.stdout.contains(&tid), "{:?}", run.stdout);
    assert!(run.stderr.is_empty());
    assert!(
        !fetch_marker.exists(),
        "held transport.lock must skip git fetch"
    );
    drop(transport_lock);

    // 2. Held ws.lock: hook skips pull immediately (never invokes git fetch) and reads cache.
    let ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
    let started = Instant::now();
    let run = sandbox
        .cmd(["board", "hook", "claude", "--timeout", "1s"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .env("PATH", prepend_path(&bin))
        .run();
    let elapsed = started.elapsed();
    run.assert_ok();
    assert!(
        elapsed < Duration::from_secs(3),
        "held ws.lock stalled hook for {elapsed:?}"
    );
    assert!(run.stdout.contains(&tid), "{:?}", run.stdout);
    assert!(run.stderr.is_empty());
    assert!(!fetch_marker.exists(), "held ws.lock must skip git fetch");
    drop(ws_lock);
}

#[test]
fn board_hook_refreshes_stale_projection_cache_after_pull_only_without_pushing_or_writing_cursors()
{
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("hook-cache-refresh");
    let work_a = root.join("work-a");
    let work_b = root.join("work-b");
    let home_a = root.join("home-a");
    let home_b = root.join("home-b");
    init_git_checkout(&work_a, "https://example.com/org/app.git");
    init_git_checkout(&work_b, "https://example.com/org/app.git");
    let remote = make_bare_remote(&root, "refresh.git");

    init_board(&sandbox, &work_a, &home_a, &remote, "team");
    sandbox
        .cmd([
            "board",
            "post",
            "app/general",
            "First thread before join",
            "--as",
            "alice",
        ])
        .cwd(&work_a)
        .env("BEAD_HOME", &home_a)
        .expect_json();

    // Machine B joins and populates board-projection cache via a read command.
    join_board(&sandbox, &work_b, &home_b, &remote, "team");
    let store_b_dir = store_dir_for(&home_b, "team");
    let cache_path = store_b_dir.join(layout::BOARD_PROJECTION);
    // Warm cache with a local board pull/read so cache exists before thread 2 arrives.
    sandbox
        .cmd(["board", "sync", "--board", "team"])
        .cwd(&work_b)
        .env("BEAD_HOME", &home_b)
        .expect_json();
    let cache_before = std::fs::read(&cache_path).expect("warm cache before remote post");

    // Machine A posts a second thread while Machine B's cache only knows thread 1.
    let second = sandbox
        .cmd([
            "board",
            "post",
            "app/urgent",
            "Second thread after join",
            "--kind",
            "blocker",
            "--ask",
            "claude-app",
            "--as",
            "alice",
        ])
        .cwd(&work_a)
        .env("BEAD_HOME", &home_a)
        .expect_json();
    let second_tid = second["id"].as_str().unwrap().to_owned();
    let tip_before = remote_ref_oid(&remote);

    // Backdate Machine B's last_sync so hook runs PullOnly instead of throttling.
    backdate_last_sync(&store_b_dir);

    let run = sandbox
        .cmd(["board", "hook", "claude"])
        .cwd(&work_b)
        .env("BEAD_HOME", &home_b)
        .run();
    run.assert_ok();
    assert!(run.stderr.is_empty(), "{}", run.stderr);
    assert!(
        run.stdout.contains(&second_tid),
        "hook must pull and surface newly pushed thread {second_tid}: {}",
        run.stdout
    );

    // Cache file on disk must have been refreshed under ws.lock during PullOnly.
    let cache_after = std::fs::read(&cache_path).expect("refreshed cache after pull");
    assert_ne!(
        cache_before, cache_after,
        "board-projection cache must refresh when PullOnly merges segments"
    );

    // Verify refreshed cache is warm for the current build without needing cold replay.
    let mut settings_b = (*detached_settings(&home_b, &work_b)).clone();
    let exe_meta = std::fs::metadata(sandbox.bead()).unwrap();
    use std::os::unix::fs::MetadataExt as _;
    settings_b.build = Some(format!(
        "{} {}:{} {} {}.{:09}",
        env!("CARGO_PKG_VERSION"),
        exe_meta.dev(),
        exe_meta.ino(),
        exe_meta.len(),
        exe_meta.mtime(),
        exe_meta.mtime_nsec()
    ));
    let store_b = BoardStore::open_alias(Arc::new(settings_b), "team").unwrap();
    let (binding, proj) =
        load_board_snapshot_readonly_with_policy(&store_b, ColdReplayPolicy::CacheOnly)
            .unwrap()
            .expect("cache-only read must hit the refreshed board-projection");
    let found = proj
        .threads()
        .keys()
        .filter_map(|&uid| proj.thread_short_id(&binding.prefix, uid))
        .any(|id| id == second_tid);
    assert!(found, "refreshed cache must include {second_tid}");

    assert_eq!(
        remote_ref_oid(&remote),
        tip_before,
        "hook PullOnly must never push to the remote"
    );
    assert!(
        cursor_entries(&store_b_dir).is_empty(),
        "hook must never write files into cursors/"
    );
}

#[test]
fn board_hook_throttles_fresh_last_sync_and_skips_cold_replay_when_budget_is_tight() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("hook-throttle-and-budget");
    let work = root.join("repo");
    let home = root.join("home");
    init_git_checkout(&work, "https://example.com/org/repo.git");
    let remote = make_bare_remote(&root, "throttle.git");
    init_board(&sandbox, &work, &home, &remote, "team");

    let posted = sandbox
        .cmd([
            "board",
            "post",
            "repo/eng",
            "Local cached thread",
            "--kind",
            "approval",
            "--ask",
            "claude-repo",
            "--as",
            "alice",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    let tid = posted["id"].as_str().unwrap().to_owned();

    // Fresh last_sync: even with a git shim that stalls on `fetch`, hook skips fetch and succeeds.
    let bin = root.join("bin-stall-fetch");
    std::fs::create_dir_all(&bin).unwrap();
    let real_git = shell_quoted(git_on_path());
    executable(
        bin.join("git"),
        format!(
            "#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"fetch\" ]; then exec sleep 30; fi\ndone\nexec {real_git} \"$@\"\n"
        ),
    );
    let started = Instant::now();
    let fresh = sandbox
        .cmd(["board", "hook", "claude", "--timeout", "1s"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .env("PATH", prepend_path(&bin))
        .run();
    fresh.assert_ok();
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(fresh.stdout.contains(&tid), "{:?}", fresh.stdout);

    // Warm cache with tight timeout (< 250ms): cache-only read still hits and emits notice.
    let tight_warm = sandbox
        .cmd(["board", "hook", "claude", "--timeout", "150ms"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .env("BEAD_PROJECT", "repo")
        .run();
    tight_warm.assert_ok();
    assert!(tight_warm.stdout.contains(&tid), "{:?}", tight_warm.stdout);
    assert!(tight_warm.stderr.is_empty());

    // Delete board-projection cache and pass a tight timeout (< 250ms): cold replay must be skipped.
    let store_dir = store_dir_for(&home, "team");
    let cache = board_projection_path(
        &BoardStore::open_alias(detached_settings(&home, &work), "team").unwrap(),
    );
    if cache.exists() {
        std::fs::remove_file(&cache).unwrap();
    }
    let tight_cold = sandbox
        .cmd(["board", "hook", "claude", "--timeout", "100ms"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .env("BEAD_PROJECT", "repo")
        .run();
    tight_cold.assert_ok();
    assert!(
        tight_cold.stdout.is_empty(),
        "tight budget with missing cache must skip cold replay: {:?}",
        tight_cold.stdout
    );
    assert!(tight_cold.stderr.is_empty());
    assert!(
        cursor_entries(&store_dir).is_empty(),
        "hook must never write files into cursors/"
    );
}

#[test]
fn board_hook_enforces_deadline_against_stalled_git_fetch_and_stalled_cat_file() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("hook-stalled-git");
    let work = root.join("repo");
    let home = root.join("home");
    init_git_checkout(&work, "https://example.com/org/repo.git");
    let remote = make_bare_remote(&root, "stalled.git");
    init_board(&sandbox, &work, &home, &remote, "team");
    let posted = sandbox
        .cmd([
            "board",
            "post",
            "repo/ops",
            "Thread before stall",
            "--ask",
            "claude-repo",
            "--as",
            "alice",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    let tid = posted["id"].as_str().unwrap().to_owned();
    let store_dir = store_dir_for(&home, "team");
    let real_git = shell_quoted(git_on_path());

    for (label, match_cmd) in [("fetch", "fetch"), ("cat-file", "cat-file")] {
        backdate_last_sync(&store_dir);
        let marker = root.join(format!("stall-hit-{label}"));
        let marker_q = shell_quoted(&marker);
        let bin = root.join(format!("bin-{label}"));
        std::fs::create_dir_all(&bin).unwrap();
        executable(
            bin.join("git"),
            format!(
                "#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"{match_cmd}\" ]; then printf x >> {marker_q}; exec sleep 30; fi\ndone\nexec {real_git} \"$@\"\n"
            ),
        );
        let started = Instant::now();
        let run = sandbox
            .cmd(["board", "hook", "claude", "--timeout", "1500ms"])
            .cwd(&work)
            .env("BEAD_HOME", &home)
            .env("BEAD_PROJECT", "repo")
            .env("PATH", prepend_path(&bin))
            .run();
        let elapsed = started.elapsed();
        assert_eq!(run.returncode(), 0, "{label}: {run:?}");
        assert!(run.stderr.is_empty(), "{label}: {}", run.stderr);
        assert!(
            marker.exists(),
            "stalled {label} shim was never reached by hook"
        );
        assert!(
            run.stdout.contains(&tid),
            "stalled {label} must still print cached fallback notice {tid}: {:?}",
            run.stdout
        );
        assert!(
            elapsed < Duration::from_secs(4),
            "stalled {label} exceeded bounded hook deadline: {elapsed:?}"
        );

        // Immediate follow-up prompt must throttle via hook-pull-attempt without hitting the stall again.
        let hits_before = std::fs::read_to_string(&marker).unwrap().len();
        let follow_started = Instant::now();
        let follow = sandbox
            .cmd(["board", "hook", "claude", "--timeout", "1500ms"])
            .cwd(&work)
            .env("BEAD_HOME", &home)
            .env("BEAD_PROJECT", "repo")
            .env("PATH", prepend_path(&bin))
            .run();
        follow.assert_ok();
        assert!(follow.stderr.is_empty());
        assert!(follow.stdout.contains(&tid), "{:?}", follow.stdout);
        let hits_after = std::fs::read_to_string(&marker).unwrap().len();
        assert_eq!(
            hits_after, hits_before,
            "second prompt after failed {label} must throttle instead of re-stalling"
        );
        assert!(
            follow_started.elapsed() < Duration::from_secs(2),
            "throttled follow-up after {label} took {:?}",
            follow_started.elapsed()
        );
    }
}

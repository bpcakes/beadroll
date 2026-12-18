use beadroll_core::board::DEFAULT_BOARD_REF;
use beadroll_test_support::{Json, git, path_text};

use super::{make_bare_remote, make_ps_stub, prepend_path, run_human_cmd};

#[test]
fn board_prime_redacts_remote_text_on_hard_errors_and_unreachable_fallback() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-prime-redacted-errors");
    let work = root.join("work");
    let home = root.join("home");
    std::fs::create_dir_all(&work).unwrap();
    let path_env = prepend_path(&make_ps_stub(&root));

    let remote_sentinel = "hostile-remote-sentinel-4411";
    let remote = make_bare_remote(&root, &format!("{remote_sentinel}.git"));
    let remote_str = path_text(&remote);

    sandbox
        .cmd([
            "board", "init", "--remote", remote_str, "--alias", "team", "--handle", "georg",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();

    // 1. Delete the remote ref so PullOnly hits hard ManifestMissing (not a fallback warning).
    git(["update-ref", "-d", DEFAULT_BOARD_REF], Some(&remote));
    for args in [&["board", "prime"][..], &["board", "prime", "--json"][..]] {
        let failed = run_human_cmd(&work, &home, &path_env, args);
        failed.assert_exit(1);
        assert!(
            !failed.stdout.contains(remote_sentinel) && !failed.stderr.contains(remote_sentinel),
            "prime leaked remote sentinel on hard error: stdout={} stderr={}",
            failed.stdout,
            failed.stderr
        );
        assert!(
            !failed.stderr.contains(DEFAULT_BOARD_REF),
            "prime leaked remote ref on hard error: {}",
            failed.stderr
        );
    }

    // 2. Simulate RemoteUnreachable so PullOnly falls back to local cache with a redacted warning.
    let fallback = sandbox
        .cmd(["board", "prime", "--json"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .env("PATH", &path_env)
        .env("BEAD_FAILPOINTS", "fetch.result=error(REMOTE_UNREACHABLE)")
        .env_remove("BEAD_AGENT")
        .env_remove("BEAD_THREAD")
        .env_remove("BEAD_ACTOR")
        .env_remove("CLAUDECODE")
        .env_remove("CODEX_THREAD_ID")
        .env_remove("ANTIGRAVITY_AGENT")
        .run();
    fallback.assert_ok();
    assert!(
        !fallback.stdout.contains(remote_sentinel) && !fallback.stderr.contains(remote_sentinel),
        "prime leaked remote sentinel on fallback: stdout={} stderr={}",
        fallback.stdout,
        fallback.stderr
    );
    let doc = beadroll_test_support::parse_json(&fallback.stdout).unwrap();
    assert_eq!(doc["stale"], Json::Bool(true));
}

#[test]
fn board_read_annotates_stale_not_found_and_validates_limit_and_kind() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-read-edges");
    let work = root.join("work");
    let home = root.join("home");
    std::fs::create_dir_all(&work).unwrap();
    let remote = make_bare_remote(&root, "read-edges.git");
    let remote_str = path_text(&remote);

    sandbox
        .cmd(["board", "init", "--remote", remote_str, "--alias", "team"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();

    // Negative and overflowing `--limit` produce distinct VALIDATION errors; empty `--kind` fails.
    let neg = sandbox
        .cmd(["board", "read", "--local", "--limit", "-1", "--json"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .run();
    neg.assert_exit(1).assert_error_code("VALIDATION");
    assert!(neg.stderr.contains("negative"), "{}", neg.stderr);

    let big = sandbox
        .cmd([
            "board",
            "read",
            "--local",
            "--limit",
            "9223372036854775808000",
            "--json",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .run();
    big.assert_exit(1).assert_error_code("VALIDATION");
    assert!(big.stderr.contains("too large"), "{}", big.stderr);

    sandbox
        .cmd(["board", "read", "--local", "--kind", "", "--json"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .run()
        .assert_exit(1)
        .assert_error_code("VALIDATION");
    sandbox
        .cmd(["board", "read", "--local", "--kind", "fyi,", "--json"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .run()
        .assert_exit(1)
        .assert_error_code("VALIDATION");

    // Simulate RemoteUnreachable so online read falls back to stale cache and annotates THREAD_NOT_FOUND.
    let not_found = sandbox
        .cmd(["board", "read", "msg-zzzzzzz", "--json"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .env("BEAD_FAILPOINTS", "fetch.result=error(REMOTE_UNREACHABLE)")
        .run();
    not_found
        .assert_exit(1)
        .assert_error_code("THREAD_NOT_FOUND");
    let err_doc = beadroll_test_support::parse_json(&not_found.stderr).unwrap();
    assert_eq!(
        err_doc["error"]["details"]["stale"],
        Json::Bool(true),
        "{err_doc:?}"
    );
}

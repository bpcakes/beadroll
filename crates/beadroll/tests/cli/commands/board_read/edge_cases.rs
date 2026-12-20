use beadroll_core::board::DEFAULT_BOARD_REF;
use beadroll_test_support::{Json, git, path_text};

use super::super::board_fixture::BoardCli;
use super::{make_bare_remote, make_ps_stub, prepend_path};

#[test]
fn board_prime_redacts_remote_text_on_hard_errors_and_unreachable_fallback() {
    let (sandbox, machine) = crate::fresh_this_build_machine("board");
    let root = sandbox.root().join("board-prime-redacted-errors");
    let cli = BoardCli::in_root(&sandbox, &root);
    let path_env = prepend_path(&make_ps_stub(&root));

    let remote_sentinel = "hostile-remote-sentinel-4411";
    let remote = make_bare_remote(&root, &format!("{remote_sentinel}.git"));
    let remote_str = path_text(&remote);

    cli.expect_json([
        "board", "init", "--remote", remote_str, "--alias", "team", "--handle", "georg",
    ]);

    // 1. Delete the remote ref so PullOnly hits hard ManifestMissing (not a fallback warning).
    git(["update-ref", "-d", DEFAULT_BOARD_REF], Some(&remote));
    for args in [&["board", "prime"][..], &["board", "prime", "--json"][..]] {
        let failed = cli.human_cmd(&path_env, args).run();
        failed.assert_exit(1);
        for action in [
            "bead board doctor --board team",
            "bead board sync --board team",
        ] {
            assert_eq!(
                failed.stderr.matches(action).count(),
                1,
                "{}",
                failed.stderr
            );
        }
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
    let fallback = cli
        .pinned(&machine, ["board", "prime", "--json"])
        .env("PATH", &path_env)
        .failpoints("fetch.result=error(REMOTE_UNREACHABLE)")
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
fn read_and_wait_hints_keep_the_selected_board_and_local_mode() {
    let (sandbox, machine) = crate::fresh_this_build_machine("hint-scope");
    let root = sandbox.root().join("hint-scope");
    let cli = BoardCli::in_root(&sandbox, &root);
    cli.init_named_board(&root, "team", "team", "msg");
    cli.init_named_board(&root, "ops", "ops", "msg");
    // A recent sync would let wait skip the failing fetch.
    let ops = cli.store_path(&cli.board_dir_name("ops"));
    std::fs::remove_file(ops.join(beadroll_store::layout::META)).unwrap();
    for sub in ["read", "wait"] {
        for target in [&["msg-zzzzzzz"][..], &["--thread", "msg-zzzzzzz"]] {
            let args = ["board", sub, "--board", "ops", "--as", "bob"];
            let command = || args.into_iter().chain(target.iter().copied());
            let local = cli.cmd(command().chain(["--local"])).run_json();
            local.assert_exit(1).assert_error_code("THREAD_NOT_FOUND");
            let doc = beadroll_test_support::parse_json(&local.stderr).unwrap();
            let hint = doc["error"]["hint"].as_str().unwrap();
            for name in ["channels", "read"] {
                assert!(
                    hint.contains(&format!("bead board {name} --board ops --local")),
                    "{hint}"
                );
            }
            let stale = cli
                .pinned(&machine, command().chain(["--json"]))
                .failpoints("fetch.result=error(REMOTE_UNREACHABLE)")
                .run();
            stale.assert_exit(1);
            let doc =
                beadroll_test_support::parse_json(stale.stderr.lines().last().unwrap()).unwrap();
            assert_eq!(doc["error"]["code"].as_str(), Some("THREAD_NOT_FOUND"));
            assert!(
                doc["error"]["hint"]
                    .as_str()
                    .unwrap()
                    .contains("bead board sync --board ops"),
                "{doc:?}"
            );
        }
    }

    let post = cli.expect_json([
        "board",
        "post",
        "ops",
        "msg",
        "--board",
        "ops",
        "--offline",
        "--as",
        "alice",
    ]);
    let thread = post["id"].as_str().unwrap();
    let missing = cli
        .cmd([
            "board",
            "wait",
            "--local",
            "--board",
            "ops",
            "--thread",
            thread,
            "--after",
            "m-zzzzzzzz",
            "--as",
            "bob",
        ])
        .run_json();
    missing
        .assert_exit(1)
        .assert_error_code("MESSAGE_NOT_FOUND");
    let doc = beadroll_test_support::parse_json(&missing.stderr).unwrap();
    assert!(
        doc["error"]["hint"].as_str().unwrap().contains(&format!(
            "bead board read --board ops --local --thread {thread}"
        )),
        "{doc:?}"
    );
}

#[test]
fn board_read_annotates_stale_not_found_and_validates_limit_and_kind() {
    let (sandbox, machine) = crate::fresh_this_build_machine("board");
    let root = sandbox.root().join("board-read-edges");
    let cli = BoardCli::in_root(&sandbox, &root);
    let remote = make_bare_remote(&root, "read-edges.git");
    let remote_str = path_text(&remote);

    cli.expect_json(["board", "init", "--remote", remote_str, "--alias", "team"]);

    // Negative and overflowing `--limit` produce distinct VALIDATION errors; empty `--kind` fails.
    let neg = cli.run(["board", "read", "--local", "--limit", "-1", "--json"]);
    neg.assert_exit(1).assert_error_code("VALIDATION");
    assert!(neg.stderr.contains("negative"), "{}", neg.stderr);

    let big = cli.run([
        "board",
        "read",
        "--local",
        "--limit",
        "9223372036854775808000",
        "--json",
    ]);
    big.assert_exit(1).assert_error_code("VALIDATION");
    assert!(big.stderr.contains("too large"), "{}", big.stderr);

    cli.run(["board", "read", "--local", "--kind", "", "--json"])
        .assert_exit(1)
        .assert_error_code("VALIDATION");
    cli.run(["board", "read", "--local", "--kind", "fyi,", "--json"])
        .assert_exit(1)
        .assert_error_code("VALIDATION");

    // Simulate RemoteUnreachable so online read falls back to stale cache and annotates THREAD_NOT_FOUND.
    let not_found = cli
        .pinned(&machine, ["board", "read", "msg-zzzzzzz", "--json"])
        .failpoints("fetch.result=error(REMOTE_UNREACHABLE)")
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
    let human = cli
        .pinned(&machine, ["board", "read", "msg-zzzzzzz"])
        .failpoints("fetch.result=error(REMOTE_UNREACHABLE)")
        .run();
    human.assert_exit(1);
    let hint = err_doc["error"]["hint"].as_str().unwrap();
    assert!(human.stderr.contains(hint), "{}", human.stderr);
    assert!(
        !human.stderr.contains("bead board channels"),
        "{}",
        human.stderr
    );
}

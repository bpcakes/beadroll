use super::init_team_board_in_repo;

#[test]
fn board_hook_defaults_to_mine_scope_and_all_flag_includes_shared_chatter() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("hook-mine-default");
    let (cli, _) = init_team_board_in_repo(&sandbox, &root, "mine.git");

    let elsewhere = cli.expect_json([
        "board",
        "post",
        "random",
        "Elsewhere chatter",
        "--as",
        "alice",
    ]);
    let elsewhere_tid = elsewhere["id"].as_str().unwrap().to_owned();
    let proj_post = cli.expect_json([
        "board",
        "post",
        "repo/general",
        "Project channel chatter",
        "--as",
        "bob",
    ]);
    let proj_tid = proj_post["id"].as_str().unwrap().to_owned();

    // Default hook scope (--mine) stays silent when only Elsewhere / ProjectChannel threads exist.
    for argv in [
        &["board", "hook", "claude"][..],
        &["board", "hook", "claude", "--mine"],
    ] {
        let silent = cli.run(argv);
        silent.assert_ok();
        assert!(silent.stdout.is_empty(), "{argv:?}: {:?}", silent.stdout);
        assert!(silent.stderr.is_empty());
    }

    // Conflicting --mine --all exits 0 silently per hook parse contract.
    let conflict = cli.run(["board", "hook", "claude", "--mine", "--all"]);
    conflict.assert_ok();
    assert!(conflict.stdout.is_empty() && conflict.stderr.is_empty());

    // Opt-in --all / -a surfaces ProjectChannel and Elsewhere threads without --mine in the hint.
    for flag in ["--all", "-a"] {
        let all_run = cli.run(["board", "hook", "claude", flag]);
        all_run.assert_ok();
        assert!(
            all_run.stdout.contains(&proj_tid)
                && all_run.stdout.contains(&elsewhere_tid)
                && all_run
                    .stdout
                    .contains("(run `bead board inbox --board team`)"),
            "{flag}: {:?}",
            all_run.stdout
        );
    }

    // Once mentioned, default hook emits a 1-item notice recommending `--mine`.
    let mention = cli.expect_json([
        "board",
        "post",
        "random",
        "Ping @claude-repo",
        "--as",
        "alice",
    ]);
    let mention_tid = mention["id"].as_str().unwrap();
    let mine_run = cli.run(["board", "hook", "claude"]);
    mine_run.assert_ok();
    assert!(
        mine_run.stdout.contains(mention_tid)
            && !mine_run.stdout.contains(&proj_tid)
            && !mine_run.stdout.contains(&elsewhere_tid)
            && mine_run
                .stdout
                .contains("(run `bead board inbox --board team --mine`)"),
        "{:?}",
        mine_run.stdout
    );
}

#[test]
fn board_hook_explicit_actor_preserves_resolved_as_handle_in_inbox_hint() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("hook-explicit-actor-hint");
    let (cli, _) = init_team_board_in_repo(&sandbox, &root, "explicit.git");

    let explicit_ping =
        cli.expect_json(["board", "post", "random", "Ping @georg", "--as", "alice"]);
    let explicit_tid = explicit_ping["id"].as_str().unwrap();
    let actor_hook = cli.run(["--actor", "georg", "board", "hook", "codex"]);
    actor_hook.assert_ok();
    assert!(
        actor_hook.stdout.contains(explicit_tid)
            && actor_hook
                .stdout
                .contains("(run `bead board inbox --board team --mine --as georg`)"),
        "{:?}",
        actor_hook.stdout
    );
    let env_hook = cli
        .cmd(["board", "hook", "codex"])
        .env("BEAD_ACTOR", "Georg")
        .run();
    env_hook.assert_ok();
    assert!(
        env_hook
            .stdout
            .contains("(run `bead board inbox --board team --mine --as georg`)"),
        "{:?}",
        env_hook.stdout
    );
    let drained = cli.expect_json([
        "board", "inbox", "--board", "team", "--mine", "--as", "georg",
    ]);
    assert_eq!(drained["delivered"].as_i64(), Some(1));
    let cleared_hook = cli.run(["--actor", "georg", "board", "hook", "codex"]);
    cleared_hook.assert_ok();
    assert!(cleared_hook.stdout.is_empty(), "{:?}", cleared_hook.stdout);
}

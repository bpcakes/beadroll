use std::fs::{File, OpenOptions};
use std::io::Read as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::process::Stdio;
use std::time::{Duration, Instant};

use beadroll_core::board::DEFAULT_BOARD_REF;
use beadroll_test_support::{
    Json, executable, git, git_on_path, json_find, parse_json, prepend_path, shell_quoted,
};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};

use super::super::board_fixture::{BoardCli, interrupt_board_during_git};
use super::io_bounds::{run_hook_with_stdio, setup_hook_board};
use super::{
    backdate_last_sync, init_board, init_git_checkout, init_team_board_in_repo, make_bare_remote,
    store_dir_for,
};
use crate::commands::fixtures::make_pty_pair;

#[test]
fn board_hook_matches_inbox_and_whoami_identity_under_bead_agent_and_bead_thread() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("hook-identity-parity");
    let (cli, _) = init_team_board_in_repo(&sandbox, &root, "parity.git");

    // Post as BEAD_AGENT=custombot with no BEAD_THREAD (sessionless Handle ownership).
    cli.cmd([
        "board",
        "post",
        "repo/eng",
        "Own post without BEAD_THREAD",
        "--kind",
        "approval",
        "--ask",
        "custombot-repo",
    ])
    .env("BEAD_AGENT", "custombot")
    .expect_json();

    // Even with harness env var AND stdin session_id present, BEAD_AGENT without BEAD_THREAD must
    // stay sessionless and never self-notify.
    let self_run = cli
        .cmd(["board", "hook", "claude"])
        .env("BEAD_AGENT", "custombot")
        .env("CLAUDE_CODE_SESSION_ID", "sess-42")
        .stdin(b"{\"session_id\":\"sess-42\"}\n".to_vec())
        .run();
    self_run.assert_ok();
    assert!(
        self_run.stdout.is_empty(),
        "BEAD_AGENT without BEAD_THREAD must not self-notify: {:?}",
        self_run.stdout
    );
    assert!(self_run.stderr.is_empty());

    // Explicit padded BEAD_THREAD must share the exact cursor key that `inbox` advances.
    let other_post = cli.expect_json([
        "board",
        "post",
        "repo/eng",
        "Mention for padded thread",
        "--kind",
        "question",
        "--ask",
        "claude-repo",
        "--as",
        "alice",
    ]);
    let tid = other_post["id"].as_str().unwrap().to_owned();

    let before_inbox = cli
        .cmd(["board", "hook", "claude"])
        .env("BEAD_THREAD", " padded ")
        .run();
    before_inbox.assert_ok();
    assert!(
        before_inbox.stdout.contains(&tid),
        "{:?}",
        before_inbox.stdout
    );

    cli.cmd(["board", "inbox"])
        .env("BEAD_AGENT", "claude")
        .env("BEAD_THREAD", " padded ")
        .expect_json();

    let after_inbox = cli
        .cmd(["board", "hook", "claude"])
        .env("BEAD_THREAD", " padded ")
        .run();
    after_inbox.assert_ok();
    assert!(
        after_inbox.stdout.is_empty(),
        "hook must agree with inbox cursor key for padded BEAD_THREAD: {:?}",
        after_inbox.stdout
    );
}

#[test]
fn board_hook_returns_silently_on_hard_sync_error_without_emitting_stale_notice() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("hook-hard-sync-error");
    let (cli, remote) = init_team_board_in_repo(&sandbox, &root, "deleted-ref.git");

    cli.expect_json([
        "board",
        "post",
        "repo/ops",
        "Cached item before remote ref vanishes",
        "--kind",
        "approval",
        "--ask",
        "claude-repo",
        "--as",
        "alice",
    ]);
    let store_dir = store_dir_for(&cli.home, "team");
    backdate_last_sync(&store_dir);

    // Delete the bound remote ref so PullOnly returns ManifestMissing (a hard binding error).
    git(["update-ref", "-d", DEFAULT_BOARD_REF], Some(&remote));

    for attempt in 1..=2 {
        let run = cli.run(["board", "hook", "claude"]);
        run.assert_ok();
        assert!(run.stderr.is_empty(), "attempt {attempt}: {:?}", run.stderr);
        assert!(
            run.stdout.is_empty(),
            "attempt {attempt}: hard sync error (ManifestMissing) must not emit stale cached notice: {:?}",
            run.stdout
        );
    }
}

#[test]
fn board_hook_supports_native_antigravity_and_cursor_json_protocols() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("hook-native-protocols");
    let work = root.join("myrepo");
    let hook_dir = root.join("gemini-config");
    let home = root.join("home");
    let cli = BoardCli::new(&sandbox, &hook_dir, &home);
    std::fs::create_dir_all(&hook_dir).unwrap();
    init_git_checkout(&work, "https://example.com/org/myrepo.git");
    let remote = make_bare_remote(&root, "protocols.git");
    let project = BoardCli::new(&sandbox, &work, &home);
    init_board(&project, &remote, "team");

    let posted = project.expect_json([
        "board",
        "post",
        "myrepo/decisions",
        "Native protocol secret body",
        "--kind",
        "approval",
        "--ask",
        "antigravity-myrepo",
        "--ask",
        "cursor-myrepo",
        "--as",
        "alice",
    ]);
    let tid = posted["id"].as_str().unwrap().to_owned();

    // Antigravity PreInvocation runs with cwd = hooks.json dir and passes workspace `cwd` in stdin.
    let agy_payload = format!(
        "{{\"conversationId\":\"conv-99\",\"invocationNum\":0,\"cwd\":\"{}\"}}\n",
        work.display()
    );
    let agy_run = cli
        .cmd(["board", "hook", "antigravity"])
        .stdin(agy_payload.into_bytes())
        .run();
    agy_run.assert_ok();
    assert!(agy_run.stderr.is_empty());
    assert!(agy_run.stdout.len() <= 512, "{}", agy_run.stdout);
    let agy_doc = parse_json(&agy_run.stdout).expect("antigravity output must be valid JSON");
    let agy_msg = agy_doc["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .expect("antigravity injectSteps systemMessage");
    assert!(
        agy_msg.contains(&tid) && agy_msg.contains("[awaiting_you]"),
        "antigravity stdin cwd must resolve antigravity-myrepo identity: {agy_msg}"
    );
    assert!(!agy_msg.contains("Native protocol secret body"));

    // Antigravity PreInvocation with invocationNum > 0 is debounced silently.
    let agy_skip = format!(
        "{{\"conversationId\":\"conv-99\",\"invocationNum\":2,\"cwd\":\"{}\"}}\n",
        work.display()
    );
    let skip_run = cli
        .cmd(["board", "hook", "antigravity"])
        .stdin(agy_skip.into_bytes())
        .run();
    skip_run.assert_ok();
    assert!(skip_run.stdout.is_empty() && skip_run.stderr.is_empty());

    // Cursor sessionStart accepts `conversation_id` + `workspace_roots` even with BEAD_AGENT set.
    let cursor_payload = format!(
        "{{\"conversation_id\":\"cur-7\",\"workspace_roots\":[\"{}\"]}}\n",
        work.display()
    );
    let cursor_run = cli
        .cmd(["board", "hook", "cursor"])
        .env("BEAD_AGENT", "cursor")
        .stdin(cursor_payload.into_bytes())
        .run();
    cursor_run.assert_ok();
    assert!(cursor_run.stderr.is_empty());
    assert!(cursor_run.stdout.len() <= 512, "{}", cursor_run.stdout);
    let cursor_doc = parse_json(&cursor_run.stdout).expect("cursor output must be valid JSON");
    let cursor_msg = cursor_doc["additional_context"]
        .as_str()
        .expect("cursor additional_context");
    assert!(
        cursor_msg.contains(&tid) && cursor_msg.contains("[awaiting_you]"),
        "cursor stdin workspace_roots must resolve cursor-myrepo even with BEAD_AGENT: {cursor_msg}"
    );
    assert!(!cursor_msg.contains("Native protocol secret body"));
}

#[test]
fn board_hook_exits_zero_silently_on_sigint_during_stalled_fetch() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("hook-sigint");
    let (cli, _) = init_team_board_in_repo(&sandbox, &root, "sigint.git");
    backdate_last_sync(&store_dir_for(&cli.home, "team"));

    let cmd = cli
        .cmd(["board", "hook", "claude", "--timeout", "6s"])
        .env("BEAD_PROJECT", "repo");
    let started = Instant::now();
    let run = interrupt_board_during_git(
        &sandbox,
        cmd,
        "fetch",
        rustix::process::Signal::INT,
        Duration::from_secs(3),
    );
    run.assert_ok();
    assert!(started.elapsed() < Duration::from_secs(4));
    assert!(run.stdout.is_empty() && run.stderr.is_empty(), "{run:?}");
}

#[test]
fn bead_prime_keeps_boards_available_when_project_probe_times_out_and_matches_nested_harness() {
    let (sandbox, machine) = crate::tracker("prime-resilience");
    let home = machine.home();
    let work = machine.checkout();
    let cli = BoardCli::new(&sandbox, work, home);
    let remote = make_bare_remote(sandbox.root(), "resilient.git");
    init_board(&cli, &remote, "alpha");

    // Stub `ps` reporting `claude` while both CODEX_THREAD_ID and CLAUDECODE are set (without BEAD_AGENT).
    let ps_bin = sandbox.root().join("bin-ps");
    std::fs::create_dir_all(&ps_bin).unwrap();
    executable(
        ps_bin.join("ps"),
        "#!/bin/sh\nprintf '0 /usr/local/bin/claude\\n'\n",
    );
    let who = cli
        .cmd(["board", "whoami", "--board", "alpha"])
        .env("CODEX_THREAD_ID", "codex-sess-1")
        .env("CLAUDECODE", "1")
        .env("CLAUDE_CODE_SESSION_ID", "claude-sess-1")
        .env("PATH", prepend_path(&ps_bin))
        .expect_json();
    let claude_handle = who["handle"].as_str().unwrap().to_owned();
    assert!(
        claude_handle.starts_with("claude-"),
        "whoami must detect claude via nearest_harness: {who:?}"
    );

    cli.expect_json([
        "board",
        "post",
        "general",
        "Waiting on claude inside nested codex env",
        "--board",
        "alpha",
        "--kind",
        "approval",
        "--ask",
        &claude_handle,
        "--as",
        "alice",
    ]);

    let nested_prime = cli
        .cmd(["prime"])
        .env("CODEX_THREAD_ID", "codex-sess-1")
        .env("CLAUDECODE", "1")
        .env("CLAUDE_CODE_SESSION_ID", "claude-sess-1")
        .env("PATH", prepend_path(&ps_bin))
        .expect_json();
    let alpha = json_find(&nested_prime["boards"], "alias", "alpha");
    assert_eq!(alpha["available"], Json::Bool(true), "{nested_prime:?}");
    assert_eq!(
        alpha["pending"].as_i64(),
        Some(1),
        "bead prime must use nearest_harness under nested env vars: {nested_prime:?}"
    );
    assert_eq!(alpha["unread"].as_i64(), Some(1), "{nested_prime:?}");

    // Stalled `git config --get-regexp` in current_project must time out after 2s without marking alpha unavailable.
    let slow_marker = sandbox.root().join("slow-config-hit");
    let real_git = shell_quoted(git_on_path());
    let slow_marker_q = shell_quoted(&slow_marker);
    let slow_path = sandbox.git_shim(
        "bin-slow-config",
        format!(
            "#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"--get-regexp\" ]; then printf x > {slow_marker_q}; exec sleep 10; fi\ndone\nexec {real_git} \"$@\"\n"
        ),
    );
    let after_timeout = cli
        .cmd(["prime"])
        .env("BEAD_ACTOR", &claude_handle)
        .env("PATH", slow_path)
        .expect_json();
    assert!(
        slow_marker.exists(),
        "stalled git config shim was never reached during current_project"
    );
    let alpha_after = json_find(&after_timeout["boards"], "alias", "alpha");
    assert_eq!(
        alpha_after["available"],
        Json::Bool(true),
        "expired project deadline must not fail derive_board_actor: {after_timeout:?}"
    );
    assert_eq!(
        alpha_after["pending"].as_i64(),
        Some(1),
        "{after_timeout:?}"
    );
}

#[test]
fn board_hook_delivers_complete_notice_to_drained_pty_and_preexisting_nonblock_pipe() {
    let sandbox = crate::sandbox();
    let (cli, tid) = setup_hook_board(&sandbox, "hook-drained-pty-and-nb");

    // Positive control: a drained PTY receives the complete notice line.
    let (drained_master, drained_path) = make_pty_pair();
    let drained_slave = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(&drained_path)
        .unwrap();
    let mut master_reader = File::from(drained_master);
    let reader_thread = std::thread::spawn(move || {
        let mut buf = [0u8; 1024];
        let mut acc = Vec::new();
        while let Ok(n) = master_reader.read(&mut buf) {
            if n == 0 {
                break;
            }
            acc.extend_from_slice(&buf[..n]);
            if acc.contains(&b'\n') {
                break;
            }
        }
        acc
    });
    let (code, _, err, _) = run_hook_with_stdio(
        &cli,
        &["board", "hook", "claude", "--timeout", "1s"],
        Stdio::null(),
        Stdio::from(drained_slave),
        Duration::from_secs(4),
    );
    let drained_out = reader_thread.join().unwrap();
    assert_eq!(code, 0);
    assert!(err.is_empty(), "{err:?}");
    assert!(
        String::from_utf8_lossy(&drained_out).contains(&tid),
        "drained PTY control must receive notice {tid}: {:?}",
        String::from_utf8_lossy(&drained_out)
    );

    // Pre-existing O_NONBLOCK stdout pipe receives the full notice intact.
    let (nb_r, nb_w) = rustix::pipe::pipe().unwrap();
    let orig_nb = fcntl_getfl(&nb_w).unwrap();
    fcntl_setfl(&nb_w, orig_nb | OFlags::NONBLOCK).unwrap();
    let (code, _, err, _) = run_hook_with_stdio(
        &cli,
        &["board", "hook", "claude", "--timeout", "1s"],
        Stdio::null(),
        Stdio::from(nb_w),
        Duration::from_secs(4),
    );
    let mut nb_text = String::new();
    File::from(nb_r).read_to_string(&mut nb_text).unwrap();
    assert_eq!(code, 0);
    assert!(err.is_empty(), "{err:?}");
    assert!(
        nb_text.contains(&tid) && nb_text.ends_with('\n'),
        "{nb_text:?}"
    );
}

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

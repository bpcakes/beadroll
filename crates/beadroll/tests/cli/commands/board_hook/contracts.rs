use std::fs::{File, OpenOptions};
use std::io::Read as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use beadroll_core::board::DEFAULT_BOARD_REF;
use beadroll_test_support::{
    Json, executable, exited_within, git, git_on_path, json_find, parse_json, shell_quoted,
    wait_until,
};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};

use super::io_bounds::{run_hook_with_stdio, setup_hook_board};
use super::{backdate_last_sync, init_board, init_git_checkout, make_bare_remote, store_dir_for};
use crate::commands::fixtures::make_pty_pair;

fn prepend_path(dir: &Path) -> String {
    let existing = std::env::var("PATH").unwrap_or_default();
    format!("{}:{existing}", dir.display())
}

#[test]
fn board_hook_matches_inbox_and_whoami_identity_under_bead_agent_and_bead_thread() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("hook-identity-parity");
    let work = root.join("repo");
    let home = root.join("home");
    init_git_checkout(&work, "https://example.com/org/repo.git");
    let remote = make_bare_remote(&root, "parity.git");
    init_board(&sandbox, &work, &home, &remote, "team");

    // Post as BEAD_AGENT=custombot with no BEAD_THREAD (sessionless Handle ownership).
    sandbox
        .cmd([
            "board",
            "post",
            "repo/eng",
            "Own post without BEAD_THREAD",
            "--kind",
            "approval",
            "--ask",
            "custombot-repo",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .env("BEAD_AGENT", "custombot")
        .expect_json();

    // Even with harness env var AND stdin session_id present, BEAD_AGENT without BEAD_THREAD must
    // stay sessionless and never self-notify.
    let self_run = sandbox
        .cmd(["board", "hook", "claude"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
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
    let other_post = sandbox
        .cmd([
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
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    let tid = other_post["id"].as_str().unwrap().to_owned();

    let before_inbox = sandbox
        .cmd(["board", "hook", "claude"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .env("BEAD_THREAD", " padded ")
        .run();
    before_inbox.assert_ok();
    assert!(
        before_inbox.stdout.contains(&tid),
        "{:?}",
        before_inbox.stdout
    );

    sandbox
        .cmd(["board", "inbox"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .env("BEAD_AGENT", "claude")
        .env("BEAD_THREAD", " padded ")
        .expect_json();

    let after_inbox = sandbox
        .cmd(["board", "hook", "claude"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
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
    let work = root.join("repo");
    let home = root.join("home");
    init_git_checkout(&work, "https://example.com/org/repo.git");
    let remote = make_bare_remote(&root, "deleted-ref.git");
    init_board(&sandbox, &work, &home, &remote, "team");

    sandbox
        .cmd([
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
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    let store_dir = store_dir_for(&home, "team");
    backdate_last_sync(&store_dir);

    // Delete the bound remote ref so PullOnly returns ManifestMissing (a hard binding error).
    git(["update-ref", "-d", DEFAULT_BOARD_REF], Some(&remote));

    for attempt in 1..=2 {
        let run = sandbox
            .cmd(["board", "hook", "claude"])
            .cwd(&work)
            .env("BEAD_HOME", &home)
            .run();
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
    std::fs::create_dir_all(&hook_dir).unwrap();
    init_git_checkout(&work, "https://example.com/org/myrepo.git");
    let remote = make_bare_remote(&root, "protocols.git");
    init_board(&sandbox, &work, &home, &remote, "team");

    let posted = sandbox
        .cmd([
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
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    let tid = posted["id"].as_str().unwrap().to_owned();

    // Antigravity PreInvocation runs with cwd = hooks.json dir and passes workspace `cwd` in stdin.
    let agy_payload = format!(
        "{{\"conversationId\":\"conv-99\",\"invocationNum\":0,\"cwd\":\"{}\"}}\n",
        work.display()
    );
    let agy_run = sandbox
        .cmd(["board", "hook", "antigravity"])
        .cwd(&hook_dir)
        .env("BEAD_HOME", &home)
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
    let skip_run = sandbox
        .cmd(["board", "hook", "antigravity"])
        .cwd(&hook_dir)
        .env("BEAD_HOME", &home)
        .stdin(agy_skip.into_bytes())
        .run();
    skip_run.assert_ok();
    assert!(skip_run.stdout.is_empty() && skip_run.stderr.is_empty());

    // Cursor sessionStart accepts `conversation_id` + `workspace_roots` even with BEAD_AGENT set.
    let cursor_payload = format!(
        "{{\"conversation_id\":\"cur-7\",\"workspace_roots\":[\"{}\"]}}\n",
        work.display()
    );
    let cursor_run = sandbox
        .cmd(["board", "hook", "cursor"])
        .cwd(&hook_dir)
        .env("BEAD_HOME", &home)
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
    let work = root.join("repo");
    let home = root.join("home");
    init_git_checkout(&work, "https://example.com/org/repo.git");
    let remote = make_bare_remote(&root, "sigint.git");
    init_board(&sandbox, &work, &home, &remote, "team");
    backdate_last_sync(&store_dir_for(&home, "team"));

    let marker = root.join("fetch-started");
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let real_git = shell_quoted(git_on_path());
    let marker_q = shell_quoted(&marker);
    executable(
        bin.join("git"),
        format!(
            "#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"fetch\" ]; then printf x > {marker_q}; exec sleep 30; fi\ndone\nexec {real_git} \"$@\"\n"
        ),
    );

    let mut cmd = sandbox
        .cmd(["board", "hook", "claude", "--timeout", "6s"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .env("BEAD_PROJECT", "repo")
        .env("PATH", prepend_path(&bin))
        .command();
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let started = Instant::now();
    let mut child = cmd.spawn().unwrap();
    wait_until("fetch stall marker", Duration::from_secs(3), || {
        marker.exists()
    });
    let pid = i32::try_from(child.id()).unwrap();
    let _ = rustix::process::kill_process(
        rustix::process::Pid::from_raw(pid).unwrap(),
        rustix::process::Signal::INT,
    );
    let status = exited_within(&mut child, Duration::from_secs(3)).unwrap_or_else(|| {
        let _ = child.kill();
        let _ = child.wait();
        panic!("hook did not exit promptly after SIGINT");
    });
    assert_eq!(status.code(), Some(0), "hook must exit 0 on SIGINT");
    assert!(started.elapsed() < Duration::from_secs(4));
    let mut sig_out = Vec::new();
    let mut sig_err = Vec::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_end(&mut sig_out);
    }
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_end(&mut sig_err);
    }
    assert!(sig_out.is_empty() && sig_err.is_empty());
}

#[test]
fn bead_prime_keeps_boards_available_when_project_probe_times_out_and_matches_nested_harness() {
    let (sandbox, machine) = crate::tracker("prime-resilience");
    let home = machine.home();
    let work = machine.checkout();
    let remote = make_bare_remote(sandbox.root(), "resilient.git");
    init_board(&sandbox, work, home, &remote, "alpha");

    // Stub `ps` reporting `claude` while both CODEX_THREAD_ID and CLAUDECODE are set (without BEAD_AGENT).
    let ps_bin = sandbox.root().join("bin-ps");
    std::fs::create_dir_all(&ps_bin).unwrap();
    executable(
        ps_bin.join("ps"),
        "#!/bin/sh\nprintf '0 /usr/local/bin/claude\\n'\n",
    );
    let who = sandbox
        .cmd(["board", "whoami", "--board", "alpha"])
        .cwd(work)
        .env("BEAD_HOME", home)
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

    sandbox
        .cmd([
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
        ])
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json();

    let nested_prime = sandbox
        .cmd(["prime"])
        .cwd(work)
        .env("BEAD_HOME", home)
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
    let slow_bin = sandbox.root().join("bin-slow-config");
    let slow_marker = sandbox.root().join("slow-config-hit");
    std::fs::create_dir_all(&slow_bin).unwrap();
    let real_git = shell_quoted(git_on_path());
    let slow_marker_q = shell_quoted(&slow_marker);
    executable(
        slow_bin.join("git"),
        format!(
            "#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"--get-regexp\" ]; then printf x > {slow_marker_q}; exec sleep 10; fi\ndone\nexec {real_git} \"$@\"\n"
        ),
    );
    let after_timeout = sandbox
        .cmd(["prime"])
        .cwd(work)
        .env("BEAD_HOME", home)
        .env("BEAD_ACTOR", &claude_handle)
        .env("PATH", prepend_path(&slow_bin))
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
    let (work, home, tid) = setup_hook_board(&sandbox, "hook-drained-pty-and-nb");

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
        &sandbox,
        &work,
        &home,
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
        &sandbox,
        &work,
        &home,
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

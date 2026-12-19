use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use beadroll_test_support::{Run, Sandbox, executable, json, parse_json, prepend_path};

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| {
            candidate
                .metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

fn info_with_sessions(
    sandbox: &Sandbox,
    root: &Path,
    path: &OsStr,
    sessions: &[(&str, &str)],
) -> Run {
    let mut command = sandbox
        .cmd(["info", "--json"])
        .cwd(root)
        .env("BEAD_HOME", root.join("home"))
        .env("BEAD_WORKSPACE", "audit-identity")
        .env("PATH", path);
    for &(key, value) in sessions {
        command = command.env(key, value);
    }
    command.run()
}

fn nested_info(sandbox: &Sandbox, root: &Path, path: &OsStr) -> Run {
    info_with_sessions(
        sandbox,
        root,
        path,
        &[
            ("CLAUDE_CODE_SESSION_ID", "claude"),
            ("CODEX_THREAD_ID", "codex"),
            ("CURSOR_CONVERSATION_ID", "cursor"),
            ("ANTIGRAVITY_CONVERSATION_ID", "antigravity"),
        ],
    )
}

#[test]
fn nearest_harness_mocked_process_tree() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("identity-nearest");
    let fake = root.join("bin");
    std::fs::create_dir_all(&fake).unwrap();
    let path = prepend_path(&fake);
    for (proc, want) in [
        ("/opt/bin/claude --worker", "claude"),
        ("/opt/bin/codex --worker", "codex"),
        ("node /opt/claude/cli.js", "claude"),
        ("/opt/bin/cursor-agent --worker", "cursor"),
        ("/Applications/Cursor.app/Contents/MacOS/Cursor", "cursor"),
        ("/opt/bin/agy", "antigravity"),
    ] {
        let ps = fake.join("ps");
        executable(&ps, format!("#!/bin/sh\nprintf '%s\\n' '1 {proc}'\n"));
        let p = nested_info(&sandbox, &root, &path);
        assert_eq!(p.returncode(), 0, "{proc}: {}", p.stderr);
        assert_eq!(
            parse_json(&p.stdout).unwrap()["actor"],
            json!({"agent": want, "thread": want}),
            "{proc}"
        );
    }
}

#[test]
fn cursor_session_is_detected_from_environment() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("identity-cursor");
    std::fs::create_dir_all(&root).unwrap();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let p = info_with_sessions(
        &sandbox,
        &root,
        &path,
        &[
            ("CURSOR_AGENT", "1"),
            ("CURSOR_CONVERSATION_ID", "agent-1234"),
        ],
    );
    assert_eq!(
        p.assert_json()["actor"],
        json!({"agent": "cursor", "thread": "agent-1234"})
    );
}

#[test]
fn agy_at_pid_1_of_its_sandbox_is_the_nearest_harness() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("identity-pid-1");
    let fake = root.join("bin");
    std::fs::create_dir_all(&fake).unwrap();
    executable(
        fake.join("ps"),
        "#!/bin/sh\ncase \"$4\" in\n1) printf '%s\\n' '0 /opt/bin/agy' ;;\n\
         *) printf '%s\\n' '1 /bin/bash -c bead' ;;\nesac\n",
    );
    let p = nested_info(&sandbox, &root, &prepend_path(&fake));
    assert_eq!(
        p.assert_json()["actor"],
        json!({"agent": "antigravity", "thread": "antigravity"})
    );
}

#[test]
fn antigravity_session_is_detected_from_environment() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("identity-antigravity");
    std::fs::create_dir_all(&root).unwrap();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let parent = [
        ("ANTIGRAVITY_AGENT", "1"),
        ("ANTIGRAVITY_CONVERSATION_ID", "parent-1234"),
        (
            "ANTIGRAVITY_SOURCE_METADATA",
            r#"{"rootConversationId": "parent-1234"}"#,
        ),
    ];
    let subagent = [
        ("ANTIGRAVITY_AGENT", "1"),
        ("ANTIGRAVITY_CONVERSATION_ID", "subagent-5678"),
        (
            "ANTIGRAVITY_SOURCE_METADATA",
            r#"{"rootConversationId": "parent-1234"}"#,
        ),
    ];
    for sessions in [&parent, &subagent] {
        let p = info_with_sessions(&sandbox, &root, &path, sessions);
        assert_eq!(
            p.assert_json()["actor"],
            json!({"agent": "antigravity", "thread": "parent-1234"})
        );
    }
}

#[test]
fn missing_ps_does_not_crash_nested_actor_detection() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("identity-nops");
    let bin_dir = root.join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let git = which("git").expect("git on the test's PATH");
    std::os::unix::fs::symlink(git, bin_dir.join("git")).unwrap();
    let p = nested_info(&sandbox, &root, bin_dir.as_os_str());
    assert_eq!(
        p.returncode(),
        0,
        "missing ps aborts nested identity: {}",
        p.stderr
    );
    assert_eq!(
        parse_json(&p.stdout).unwrap()["actor"],
        json!({"agent": "codex", "thread": "codex"})
    );
}

#[test]
fn nested_harness_lookup_uses_the_caller_directory_without_leaking_session_variables() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("identity-probe");
    let fake = root.join("bin");
    std::fs::create_dir_all(&fake).unwrap();
    executable(
        fake.join("ps"),
        r#"#!/bin/sh
[ -f bin/ps ] && [ -z "$CODEX_THREAD_ID$CLAUDE_CODE_SESSION_ID" ] || exit 1
printf '0 /usr/local/bin/claude\n'
"#,
    );
    let run = nested_info(&sandbox, &root, &prepend_path(&fake));
    assert_eq!(
        run.assert_json()["actor"],
        json!({"agent": "claude", "thread": "claude"})
    );
}

#[test]
fn nested_harness_lookup_can_pass_a_parent_with_a_long_command_line() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("identity-long-parent");
    let fake = root.join("bin");
    std::fs::create_dir_all(&fake).unwrap();
    executable(
        fake.join("ps"),
        r#"#!/bin/sh
case "$4" in
    1) printf '0 /usr/local/bin/claude\n' ;;
    *) printf '1 /bin/sh %18000s\n' x ;;
esac
"#,
    );
    let run = nested_info(&sandbox, &root, &prepend_path(&fake));
    assert_eq!(
        run.assert_json()["actor"],
        json!({"agent": "claude", "thread": "claude"})
    );
}

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use beadroll_test_support::{Machine, code, executable, git, parse_json, shell_quoted};

use super::{Env, git_env, has_ref, scratch_git_config, sh};

#[test]
fn git_ssh_command_in_the_environment_is_honoured() {
    let sandbox = crate::sandbox();
    let bin = sandbox.root().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let log = sandbox.root().join("transport.log");
    std::fs::write(&log, "").unwrap();
    let scripts = [
        (
            "ssh",
            format!(
                "#!/bin/sh\necho \"plain-ssh $*\" >> {}\necho 'plain ssh: blocked in this \
                 test' >&2\nexit 255\n",
                shell_quoted(&log)
            ),
        ),
        (
            "refusing-ssh",
            format!(
                "#!/bin/sh\necho \"core-sshcommand $*\" >> {}\necho 'core.sshCommand: blocked \
                 in this test' >&2\nexit 255\n",
                shell_quoted(&log)
            ),
        ),
        (
            "user-ssh-wrapper",
            format!(
                "#!/bin/sh\necho \"user-ssh-wrapper $*\" >> {}\nfor last; do :; done\nexec sh -c \
                 \"$last\"\n",
                shell_quoted(&log)
            ),
        ),
    ];
    for (name, script) in scripts {
        let file = bin.join(name);
        executable(&file, script);
    }
    let refusing = bin.join("refusing-ssh");
    let genv = scratch_git_config(
        &sandbox,
        &format!("[core]\n\tsshCommand = {}\n", refusing.display()),
    );
    let mut a = Machine::new(&sandbox, "a");
    let url = format!("ssh://fakehost{}", sandbox.origin().display());
    sh(
        &["remote", "set-url", "origin", &url],
        Some(a.checkout()),
        &git_env(&genv),
    );
    let mut path = bin.clone().into_os_string();
    path.push(":");
    path.push(std::env::var_os("PATH").expect("the test's PATH"));
    a.extra.extend(genv);
    a.extra.insert("PATH".into(), path);
    a.extra.insert(
        "GIT_SSH_COMMAND".into(),
        bin.join("user-ssh-wrapper").into_os_string(),
    );
    let user_fetch = Command::new("git")
        .args(["fetch", "-q", "origin"])
        .current_dir(a.checkout())
        .env_clear()
        .envs(a.env(None, "codex"))
        .stdin(Stdio::null())
        .output()
        .expect("git starts");
    assert!(
        user_fetch.status.success(),
        "{}",
        String::from_utf8_lossy(&user_fetch.stderr)
    );
    std::fs::write(&log, "").unwrap();
    a.bead(["init"]);
    a.bead(["create", "one"]);
    let sync = a.run(["sync", "--json"]);
    assert_eq!(sync.returncode(), 0, "{}", sync.stderr);
    let logged = std::fs::read_to_string(&log).unwrap();
    let lines: Vec<&str> = logged.lines().collect();
    let others: Vec<&&str> = lines
        .iter()
        .filter(|line| !line.starts_with("user-ssh-wrapper "))
        .collect();
    assert!(others.is_empty(), "{lines:?}");
    assert!(
        lines.iter().any(|line| line.contains("git-upload-pack")),
        "{lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.contains("git-receive-pack")),
        "{lines:?}"
    );
    assert!(has_ref(sandbox.origin(), "refs/beads/journal"));
}

#[test]
fn global_push_instead_of_is_honoured() {
    let sandbox = crate::sandbox();
    let ro = sandbox.root().join("ro.git");
    let origin = sandbox.origin().display().to_string();
    git(
        [
            "clone",
            "-q",
            "--mirror",
            &origin,
            &ro.display().to_string(),
        ],
        None,
    );
    let hook = ro.join("hooks").join("pre-receive");
    executable(&hook, "#!/bin/sh\necho 'read-only mirror' >&2\nexit 1\n");
    let mut a = Machine::new(&sandbox, "a");
    let config = format!("[url \"{origin}\"]\n\tpushInsteadOf = {}\n", ro.display());
    a.extra.extend(scratch_git_config(&sandbox, &config));
    git(
        ["remote", "set-url", "origin", &ro.display().to_string()],
        Some(a.checkout()),
    );
    a.bead(["init", "--offline"]);
    a.bead(["create", "x", "--offline"]);
    let started = Instant::now();
    let sync = a.run(["sync", "--json"]);
    let elapsed = started.elapsed();
    assert_eq!(code(&sync), "CONFIG", "{}", sync.stderr);
    assert!(sync.stderr.contains("pushInsteadOf"), "{}", sync.stderr);
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    assert!(!has_ref(sandbox.origin(), "refs/beads/journal"));
    assert!(!has_ref(&ro, "refs/beads/journal"));
}

fn fetch_rc(dir: &Path, env: &Env) -> i32 {
    let status = Command::new("git")
        .args(["fetch", "-q", "origin"])
        .current_dir(dir)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("git starts");
    status.code().expect("git exited")
}

fn workspace(machine: &Machine, dir: &Path) -> String {
    let run = machine.cmd(["info", "--json"]).cwd(dir).run();
    assert_eq!(run.returncode(), 0, "{}", run.stderr);
    let info = parse_json(&run.stdout).expect("info prints JSON");
    info["workspace"].as_str().expect("a workspace").to_owned()
}

#[test]
fn relative_origin_resolves_like_git() {
    let sandbox = crate::sandbox();
    let genv = scratch_git_config(&sandbox, "");
    let env = git_env(&genv);
    let mut a = Machine::new(&sandbox, "a");
    a.extra.extend(genv);
    let co = a.checkout().to_path_buf();
    sh(
        &["remote", "set-url", "origin", "../origin.git"],
        Some(&co),
        &env,
    );
    std::fs::create_dir_all(co.join("src").join("origin.git")).unwrap();
    std::fs::create_dir(sandbox.root().join("wts")).unwrap();
    let feature = sandbox.root().join("wts").join("feature");
    let shown = feature.display().to_string();
    sh(
        &["worktree", "add", "-q", &shown, "-b", "feature"],
        Some(&co),
        &env,
    );
    std::fs::create_dir(feature.join("deep")).unwrap();
    let top = workspace(&a, &co);
    assert_eq!(fetch_rc(&co, &env), 0);
    assert_eq!(fetch_rc(&co.join("src"), &env), 0);
    assert_eq!(workspace(&a, &co.join("src")), top);
    for place in [feature.clone(), feature.join("deep")] {
        assert_eq!(fetch_rc(&place, &env), 128, "{}", place.display());
        assert_ne!(workspace(&a, &place), top, "{}", place.display());
    }
}

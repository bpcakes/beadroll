use std::ffi::OsString;
use std::process::Command;
use std::time::Duration;

use beadroll_git::{Env, Error, KillScope};
use beadroll_test_support::{Open, REMOTE_SETTLES, isolated_git_env, wait_until, within};

fn alive(pid: i32) -> bool {
    rustix::process::Pid::from_raw(pid)
        .is_some_and(|pid| rustix::process::test_kill_process(pid).is_ok())
}

fn open_descriptors() -> usize {
    std::fs::read_dir("/dev/fd").unwrap().count()
}

fn zombies() -> Vec<String> {
    let ps = Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,stat="])
        .output()
        .unwrap();
    let me = std::process::id().to_string();
    String::from_utf8_lossy(&ps.stdout)
        .lines()
        .filter(|row| {
            let fields: Vec<&str> = row.split_whitespace().collect();
            fields.len() >= 3 && fields[1] == me && fields[2].contains('Z')
        })
        .map(str::to_owned)
        .collect()
}

#[test]
fn timeouts_leak_nothing_and_reap_as_documented() {
    if !std::path::Path::new("/dev/fd").is_dir() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let log = root.join("helper-pids");
    let release = Open(root.join("release"));
    let env = Env::new(isolated_git_env(), None, std::env::temp_dir()).unwrap();
    let args: Vec<OsString> = vec![
        "-C".into(),
        root.into_os_string(),
        "-c".into(),
        format!(
            r#"alias.stall=!f() {{ echo $$ >> "$1"; {}; }}; f"#,
            release.shell_wait()
        )
        .into(),
        "stall".into(),
        log.clone().into_os_string(),
    ];
    let mut survivors = Vec::new();
    for scope in [KillScope::ProcessGroup, KillScope::Client] {
        std::fs::write(&log, "").unwrap();
        let before = open_descriptors();
        for expected in 1..=3 {
            let mut started = false;
            let error = env
                .git(&args)
                .timeout(Duration::from_millis(200))
                .reap(scope)
                .run_on_start(|| {
                    started = within(REMOTE_SETTLES, || {
                        std::fs::read_to_string(&log)
                            .is_ok_and(|log| log.lines().count() == expected)
                    });
                })
                .expect_err("the alias outlives its time");
            assert!(
                started,
                "{scope:?}: helper #{expected} did not report its PID before timeout ({error:?})"
            );
            assert!(matches!(error, Error::Timeout { .. }), "{error:?}");
            assert_eq!(error.to_string(), "git -C gave no answer within 0.2s");
        }
        within(Duration::from_secs(10), || {
            open_descriptors() == before && zombies().is_empty()
        });
        assert_eq!(open_descriptors(), before, "{scope:?}");
        assert_eq!(zombies(), Vec::<String>::new(), "{scope:?}");
        let started_helpers: Vec<i32> = std::fs::read_to_string(&log)
            .unwrap()
            .split_whitespace()
            .map(|pid| pid.parse().unwrap())
            .collect();
        assert_eq!(
            started_helpers.len(),
            3,
            "{scope:?}: some helpers never started"
        );
        let left: Vec<i32> = started_helpers
            .into_iter()
            .filter(|pid| alive(*pid))
            .collect();
        assert_eq!(
            !left.is_empty(),
            scope == KillScope::Client,
            "{scope:?}: {left:?}"
        );
        survivors.extend(left);
    }
    drop(release);
    wait_until("the released helpers to exit", REMOTE_SETTLES, || {
        survivors.iter().all(|&pid| !alive(pid))
    });
}

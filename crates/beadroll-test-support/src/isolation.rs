use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::{UNDER_TEST, git, scrubbed_env};

pub fn local_transport_env(root: &Path, more: &[(&str, &str)]) -> BTreeMap<OsString, OsString> {
    let home = root.join("git-home");
    std::fs::create_dir_all(&home).unwrap();
    let config = home.join("gitconfig");
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&config)
        .unwrap();
    let unwanted = [
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "no_proxy",
        "ssh_askpass",
    ];
    let mut env = scrubbed_env();
    env.retain(|key, _| !unwanted.contains(&key.to_string_lossy().to_lowercase().as_str()));
    env.insert("HOME".into(), home.clone().into());
    env.insert("XDG_CONFIG_HOME".into(), home.into());
    env.insert("GIT_CONFIG_GLOBAL".into(), config.into());
    env.insert("GIT_CONFIG_NOSYSTEM".into(), "1".into());
    for (key, value) in [
        ("GIT_TERMINAL_PROMPT", "0"),
        ("NO_PROXY", "*"),
        ("no_proxy", "*"),
    ]
    .iter()
    .chain(more)
    {
        env.insert(key.into(), value.into());
    }
    env
}

pub fn assert_git_isolation(tests: &[&str]) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let checkout = root.join("victim");
    std::fs::create_dir(&checkout).unwrap();
    git(["init", "-q", "-b", "main"], Some(&checkout));
    git(
        [
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "victim",
        ],
        Some(&checkout),
    );
    std::fs::write(checkout.join("staged-work"), "not a fixture commit\n").unwrap();
    git(["add", "staged-work"], Some(&checkout));
    let git_dir = checkout.join(".git");
    let before = snapshot(&root);
    let test_binary = std::env::current_exe().unwrap();
    let mut environment = scrubbed_env();
    if let Some(selected) = std::env::var_os(UNDER_TEST) {
        environment.insert(UNDER_TEST.into(), selected);
    }
    for (routing, variables) in [
        (
            "repository",
            vec![
                ("GIT_DIR", git_dir.clone()),
                ("GIT_WORK_TREE", checkout),
                ("GIT_COMMON_DIR", git_dir.clone()),
                ("GIT_INDEX_FILE", git_dir.join("index")),
            ],
        ),
        (
            "objects",
            vec![("GIT_OBJECT_DIRECTORY", git_dir.join("objects"))],
        ),
    ] {
        for test in tests {
            let output = Command::new(&test_binary)
                .args(["--exact", test, "--nocapture"])
                .env_clear()
                .envs(&environment)
                .env("BEAD_HOME", root.join("home"))
                .envs(variables.iter().cloned())
                .output()
                .unwrap();
            let after = snapshot(&root);
            let changed: Vec<_> = before
                .keys()
                .chain(after.keys())
                .filter(|path| before.get(*path) != after.get(*path))
                .collect();
            assert!(
                changed.is_empty(),
                "{test} with inherited {routing} routing changed unrelated files: {changed:?}"
            );
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("test result: ok. 1 passed;"),
                "{test} with inherited {routing} routing: {stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn visit(root: &Path, at: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in std::fs::read_dir(at).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                visit(root, &path, files);
            } else {
                let bytes = if kind.is_symlink() {
                    std::fs::read_link(&path)
                        .unwrap()
                        .as_os_str()
                        .as_encoded_bytes()
                        .to_vec()
                } else {
                    std::fs::read(&path).unwrap()
                };
                files.insert(path.strip_prefix(root).unwrap().to_path_buf(), bytes);
            }
        }
    }
    let mut files = BTreeMap::new();
    visit(root, root, &mut files);
    files
}

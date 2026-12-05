use crate::hardening::contains_bytes;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, Stdio};

mod push_side_translation;
mod stalled_receive_timeouts;

type Env = BTreeMap<OsString, OsString>;

type Setting = Vec<(&'static str, &'static str)>;

fn locales() -> Vec<(&'static str, Setting)> {
    let blank = [("LC_ALL", ""), ("LC_MESSAGES", ""), ("LANGUAGE", "")];
    let setting = |named: &[(&'static str, &'static str)]| -> Setting {
        blank.iter().chain(named).copied().collect()
    };
    vec![
        ("C", setting(&[("LC_ALL", "C")])),
        ("LANG=de_DE.UTF-8", setting(&[("LANG", "de_DE.UTF-8")])),
        ("LC_ALL=de_DE.UTF-8", setting(&[("LC_ALL", "de_DE.UTF-8")])),
        ("LANG=fr_FR.UTF-8", setting(&[("LANG", "fr_FR.UTF-8")])),
        (
            "LANG=fr_FR.ISO8859-1",
            setting(&[("LANG", "fr_FR.ISO8859-1")]),
        ),
        (
            "LANGUAGE=de LANG=en_US.UTF-8",
            setting(&[("LANG", "en_US.UTF-8"), ("LANGUAGE", "de")]),
        ),
    ]
}

fn applied(env: &Env, setting: &Setting) -> Env {
    let mut env = env.clone();
    for (key, value) in setting {
        env.insert(key.into(), value.into());
    }
    env
}

fn git_is_translated(env: &Env, place: &Path) -> bool {
    let outside = place.join("not-a-repo");
    if !outside.is_dir() {
        std::fs::create_dir(&outside).unwrap();
    }
    let probe = Command::new("git")
        .args(["rev-parse", "--git-dir"])
        .current_dir(&outside)
        .env_clear()
        .envs(env)
        .env("GIT_CEILING_DIRECTORIES", place)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    !probe.status.success() && !contains_bytes(&probe.stderr, b"not a git repository")
}

const WINNER_IDENTITY: &str = concat!(
    "export GIT_AUTHOR_NAME=winner GIT_AUTHOR_EMAIL=w@example.invalid ",
    "GIT_COMMITTER_NAME=winner GIT_COMMITTER_EMAIL=w@example.invalid\n"
);

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;
use std::sync::LazyLock;

use regex_lite::Regex;

use crate::error::Error;
use crate::runner::{Env, Output};

pub(crate) const TRANSPORT_KEYS: &str =
    r"^(core\.sshcommand|ssh\.variant|http\..+|credential\..+|url\..+\.(insteadof|pushinsteadof))$";

pub const REPO_LOCATION_ENV: [&str; 14] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
    "GIT_QUARANTINE_PATH",
];

pub const SYNC_REPO_CONFIG: [(&str, &str); 4] = [
    ("gc.auto", "0"),
    ("gc.autoDetach", "false"),
    ("maintenance.auto", "false"),
    ("fetch.unpackLimit", "1"),
];

pub(crate) const DEFAULT_SSH_COMMAND: &str =
    "ssh -o ConnectTimeout=15 -o ServerAliveInterval=15 -o ServerAliveCountMax=2";

static RESETTABLE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(credential\.(.+\.)?helper|http\.(.+\.)?extraheader)$").ok());

pub fn with_settings(env: &Env, settings: &[(String, OsString)]) -> Result<Env, Error> {
    let entries = settings
        .iter()
        .map(|(key, value)| (OsStr::new(key), value.as_os_str()));
    env.with_vars(append_config(env.vars().clone(), entries)?)
}

pub fn transport_settings(env: &Env) -> Result<Output, Error> {
    env.git(["config", "--null", "--get-regexp", TRANSPORT_KEYS])
        .run()
}

/// Read Git's NUL-delimited config output, keeping explicit empty values distinct from bare flags.
pub fn parse_null_config(proc: &Output) -> Vec<(OsString, OsString)> {
    let mut rows = Vec::new();
    if proc.success() {
        for item in proc.stdout.split(|byte| *byte == 0) {
            if item.is_empty() {
                continue;
            }
            let bytes = |bytes: &[u8]| OsStr::from_bytes(bytes).to_owned();
            match item.iter().position(|byte| *byte == b'\n') {
                Some(at) => rows.push((bytes(&item[..at]), bytes(&item[at + 1..]))),
                None => rows.push((bytes(item), OsString::from("true"))),
            }
        }
    }
    rows
}

pub fn transport_config(proc: &Output) -> Vec<(OsString, OsString)> {
    let rows = parse_null_config(proc);
    let mut resets: Vec<(OsString, OsString)> = Vec::new();
    for (key, _) in &rows {
        let resettable = (RESETTABLE.as_ref())
            .is_some_and(|re| key.to_str().is_some_and(|key| re.is_match(key)));
        if resettable && !resets.iter().any(|(seen, _)| seen == key) {
            resets.push((key.clone(), OsString::new()));
        }
    }
    resets.extend(rows);
    resets
}

#[derive(Clone, Copy)]
pub(crate) struct ConfigCount(u32);

impl ConfigCount {
    fn parse(value: &OsStr) -> Result<Self, Error> {
        if value.is_empty() {
            return Ok(Self(0));
        }
        value
            .to_str()
            .and_then(|text| text.trim().parse::<i32>().ok())
            .and_then(|n| u32::try_from(n).ok())
            .map(Self)
            .ok_or_else(|| Error::ConfigCount(value.to_string_lossy().into_owned()))
    }

    pub(crate) fn normalize(vars: &mut BTreeMap<OsString, OsString>) -> Result<(), Error> {
        if let Some(value) = vars.get_mut(OsStr::new("GIT_CONFIG_COUNT")) {
            *value = Self::parse(value)?.0.to_string().into();
        }
        Ok(())
    }
}

pub(crate) fn append_config<'a>(
    mut vars: BTreeMap<OsString, OsString>,
    entries: impl IntoIterator<Item = (&'a OsStr, &'a OsStr)>,
) -> Result<BTreeMap<OsString, OsString>, Error> {
    let given = vars
        .get(OsStr::new("GIT_CONFIG_COUNT"))
        .cloned()
        .unwrap_or_default();
    let invalid = || Error::ConfigCount(given.to_string_lossy().into_owned());
    let start = ConfigCount::parse(&given)?.0;
    let mut indices = start..i32::MAX as u32;
    for (key, value) in entries {
        let at = indices.next().ok_or_else(invalid)?;
        vars.insert(format!("GIT_CONFIG_KEY_{at}").into(), key.into());
        vars.insert(format!("GIT_CONFIG_VALUE_{at}").into(), value.into());
    }
    vars.insert("GIT_CONFIG_COUNT".into(), indices.start.to_string().into());
    Ok(vars)
}

impl Env {
    pub fn vars_without_repo_location(&self) -> BTreeMap<OsString, OsString> {
        self.vars()
            .iter()
            .filter(|(name, _)| {
                !REPO_LOCATION_ENV
                    .iter()
                    .any(|gone| OsStr::new(gone) == *name)
            })
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect()
    }

    pub(crate) fn sync_vars(&self, git_dir: &Path) -> BTreeMap<OsString, OsString> {
        let mut vars = self.vars_without_repo_location();
        vars.insert("GIT_DIR".into(), git_dir.as_os_str().to_owned());
        for (name, value) in [
            ("GIT_TERMINAL_PROMPT", "0"),
            ("LC_ALL", "C"),
            ("GIT_AUTHOR_NAME", "bead"),
            ("GIT_AUTHOR_EMAIL", "bead@localhost"),
            ("GIT_COMMITTER_NAME", "bead"),
            ("GIT_COMMITTER_EMAIL", "bead@localhost"),
        ] {
            vars.insert(name.into(), value.into());
        }
        vars
    }
}

pub(crate) fn set_default_ssh(vars: &mut BTreeMap<OsString, OsString>) {
    if !vars.contains_key(OsStr::new("GIT_SSH_COMMAND"))
        && !vars.contains_key(OsStr::new("GIT_SSH"))
    {
        vars.insert("GIT_SSH_COMMAND".into(), DEFAULT_SSH_COMMAND.into());
    }
}

pub(crate) fn sync_config<'a>() -> impl Iterator<Item = (&'a OsStr, &'a OsStr)> {
    SYNC_REPO_CONFIG
        .into_iter()
        .map(|(key, value)| (OsStr::new(key), OsStr::new(value)))
}

pub fn sync_env(
    checkout: &Env,
    git_dir: &Path,
    carried: &[(OsString, OsString)],
) -> Result<Env, Error> {
    let mut env = checkout.sync_vars(git_dir);
    if carried.iter().all(|(key, _)| key != "core.sshcommand") {
        set_default_ssh(&mut env);
    }
    let entries = carried
        .iter()
        .map(|(k, v)| (k.as_os_str(), v.as_os_str()))
        .chain(sync_config());
    checkout.with_vars(append_config(env, entries)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_settings_are_carried_as_bytes() {
        let answered = Output {
            ended: crate::runner::Ended::Exit(0),
            stdout: b"http.cookiefile\n/tmp/caf\xe9\0url.\xff.insteadof\nx\0http.sslverify\0"
                .to_vec(),
            stderr: Vec::new(),
        };
        let rows = transport_config(&answered);
        let bytes = |text: &OsString| text.as_bytes().to_vec();
        let rows: Vec<(Vec<u8>, Vec<u8>)> =
            (rows.iter()).map(|(k, v)| (bytes(k), bytes(v))).collect();
        assert!(
            rows.contains(&(b"http.cookiefile".to_vec(), b"/tmp/caf\xe9".to_vec())),
            "{rows:?}"
        );
        assert!(
            rows.contains(&(b"url.\xff.insteadof".to_vec(), b"x".to_vec())),
            "{rows:?}"
        );
        assert!(
            rows.contains(&(b"http.sslverify".to_vec(), b"true".to_vec())),
            "{rows:?}"
        );
    }

    fn checkout(vars: &[(&str, &str)]) -> Env {
        Env::new(
            vars.iter()
                .map(|(k, v)| (OsString::from(k), OsString::from(v))),
            None,
            std::env::temp_dir(),
        )
        .unwrap()
    }

    fn get<'a>(env: &'a Env, name: &str) -> Option<&'a str> {
        env.var(name).and_then(OsStr::to_str)
    }

    #[test]
    fn helpers_share_their_environment_until_variables_change() {
        let env = checkout(&[("KEY", "local")]);
        let helper = env.with_dir("/repo".into()).with_tmp("/tmp".into());
        assert!(std::ptr::eq(env.vars(), helper.vars()));

        let mut vars = helper.vars().clone();
        vars.insert("KEY".into(), "remote".into());
        let changed = helper.with_vars(vars).unwrap();
        assert_eq!(get(&changed, "KEY"), Some("remote"));
        assert_eq!(get(&env, "KEY"), Some("local"));
    }

    #[test]
    fn the_sync_environment_is_built_as_link_builds_it() {
        let base = checkout(&[
            ("GIT_DIR", "/elsewhere"),
            ("GIT_WORK_TREE", "/w"),
            ("GIT_CONFIG", "/custom/config"),
            ("GIT_NO_REPLACE_OBJECTS", "0"),
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "user.name"),
            ("GIT_CONFIG_VALUE_0", "x"),
            ("HOME", "/h"),
        ]);
        let carried = vec![
            (OsString::from("credential.helper"), OsString::new()),
            (OsString::from("credential.helper"), OsString::from("store")),
        ];
        let env = sync_env(&base, Path::new("/s/sync.git"), &carried).unwrap();
        assert_eq!(get(&env, "GIT_DIR"), Some("/s/sync.git"));
        assert_eq!(get(&env, "GIT_WORK_TREE"), None);
        assert_eq!(get(&env, "GIT_CONFIG"), Some("/custom/config"));
        assert_eq!(get(&env, "GIT_NO_REPLACE_OBJECTS"), None);
        assert_eq!(get(&env, "HOME"), Some("/h"));
        assert_eq!(get(&env, "LC_ALL"), Some("C"));
        assert_eq!(get(&env, "GIT_CONFIG_KEY_1"), Some("credential.helper"));
        assert_eq!(get(&env, "GIT_CONFIG_VALUE_2"), Some("store"));
        assert_eq!(get(&env, "GIT_CONFIG_KEY_3"), Some("gc.auto"));
        assert_eq!(get(&env, "GIT_CONFIG_KEY_6"), Some("fetch.unpackLimit"));
        assert_eq!(get(&env, "GIT_CONFIG_COUNT"), Some("7"));
        assert_eq!(get(&env, "GIT_SSH_COMMAND"), Some(DEFAULT_SSH_COMMAND));
    }

    #[test]
    fn the_resettable_lists_pattern_compiles_and_matches_them() {
        let re = RESETTABLE.as_ref().expect("RESETTABLE compiles");
        for key in [
            "credential.helper",
            "credential.https://h.helper",
            "http.extraheader",
        ] {
            assert!(re.is_match(key), "{key}");
        }
        assert!(!re.is_match("credential.username"));
    }

    #[test]
    fn a_caller_ssh_setting_suppresses_the_default() {
        for vars in [&[("GIT_SSH", "")][..], &[("GIT_SSH_COMMAND", "x")][..]] {
            let env = sync_env(&checkout(vars), Path::new("/s"), &[]).unwrap();
            assert_ne!(get(&env, "GIT_SSH_COMMAND"), Some(DEFAULT_SSH_COMMAND));
        }
        let carried = [(OsString::from("core.sshcommand"), OsString::from("ssh -v"))];
        let env = sync_env(&checkout(&[]), Path::new("/s"), &carried).unwrap();
        assert_eq!(get(&env, "GIT_SSH_COMMAND"), None);
    }

    #[test]
    fn counts_are_numbered_on_exactly() {
        for (given, first, total) in [("007", "7", "11"), ("0", "0", "4")] {
            let env = sync_env(
                &checkout(&[("GIT_CONFIG_COUNT", given)]),
                Path::new("/s"),
                &[],
            )
            .unwrap();
            assert_eq!(
                get(&env, &format!("GIT_CONFIG_KEY_{first}")),
                Some("gc.auto"),
                "{given}"
            );
            assert_eq!(get(&env, "GIT_CONFIG_COUNT"), Some(total), "{given}");
        }
        let near = (i32::MAX - 4).to_string();
        let env = sync_env(
            &checkout(&[("GIT_CONFIG_COUNT", &near)]),
            Path::new("/s"),
            &[],
        );
        assert_eq!(
            get(&env.unwrap(), "GIT_CONFIG_COUNT"),
            Some(i32::MAX.to_string().as_str())
        );
    }

    #[test]
    fn a_count_without_room_for_beads_settings_is_refused() {
        let full = (i32::MAX - 3).to_string();
        let error = sync_env(
            &checkout(&[("GIT_CONFIG_COUNT", &full)]),
            Path::new("/s"),
            &[],
        );
        assert!(matches!(error, Err(Error::ConfigCount(_))), "{error:?}");
    }

    #[test]
    fn settings_are_added_after_the_count_the_link_has() {
        let env = checkout(&[("GIT_CONFIG_COUNT", "5")]);
        let added =
            with_settings(&env, &[("remote.r.url".to_owned(), OsString::from("u"))]).unwrap();
        assert_eq!(get(&added, "GIT_CONFIG_KEY_5"), Some("remote.r.url"));
        assert_eq!(get(&added, "GIT_CONFIG_COUNT"), Some("6"));
    }

    #[test]
    fn transport_lookup_uses_the_normalized_count() {
        let home = tempfile::tempdir().unwrap();
        let base = crate::testing::clean_env(
            Some(home.path()),
            home.path(),
            &[
                ("GIT_CONFIG_COUNT", &" 1 ".into()),
                ("GIT_CONFIG_KEY_0", &"http.useragent".into()),
                ("GIT_CONFIG_VALUE_0", &"from caller".into()),
            ],
        );
        let output = transport_settings(&base).unwrap();
        assert!(output.success(), "{output:?}");
        assert!(
            transport_config(&output).contains(&("http.useragent".into(), "from caller".into()))
        );
    }

    #[test]
    fn counts_reject_invalid_numbers_and_accept_surrounding_whitespace() {
        let env = sync_env(
            &checkout(&[("GIT_CONFIG_COUNT", " 2 ")]),
            Path::new("/s"),
            &[],
        )
        .unwrap();
        assert_eq!(get(&env, "GIT_CONFIG_KEY_2"), Some("gc.auto"));
        assert_eq!(get(&env, "GIT_CONFIG_COUNT"), Some("6"));
        for invalid in ["x", "-3", "2147483648"] {
            let vars = BTreeMap::from([("GIT_CONFIG_COUNT".into(), invalid.into())]);
            assert!(matches!(Env::new(vars.clone(), None, std::env::temp_dir()),
                Err(Error::ConfigCount(value)) if value == invalid));
            assert!(
                matches!(env.with_vars(vars), Err(Error::ConfigCount(value)) if value == invalid)
            );
        }
    }

    #[test]
    fn carried_settings_share_single_pass_config_count_rules() {
        let carried = [(OsString::from("http.sslverify"), OsString::from("false"))];
        let (home, repo) = crate::testing::bare("sha1");
        let git_dir = Path::new(repo.var("GIT_DIR").expect("bare repository path"));
        repo.git(["config", "--local", "http.sslverify", "true"])
            .check()
            .unwrap();
        let base = crate::testing::clean_env(
            Some(home.path()),
            home.path(),
            &[
                ("GIT_CONFIG_COUNT", &" 2 ".into()),
                ("GIT_CONFIG_KEY_0", &"user.name".into()),
                ("GIT_CONFIG_VALUE_0", &"alice".into()),
                ("GIT_CONFIG_KEY_1", &"user.email".into()),
                ("GIT_CONFIG_VALUE_1", &"a@example".into()),
            ],
        );
        let env = sync_env(&base, git_dir, &carried).unwrap();
        assert_eq!(get(&env, "GIT_CONFIG_KEY_0"), Some("user.name"));
        assert_eq!(get(&env, "GIT_CONFIG_VALUE_0"), Some("alice"));
        assert_eq!(get(&env, "GIT_CONFIG_KEY_2"), Some("http.sslverify"));
        assert_eq!(get(&env, "GIT_CONFIG_KEY_3"), Some("gc.auto"));
        assert_eq!(get(&env, "GIT_CONFIG_COUNT"), Some("7"));

        let visible = env
            .git(["config", "--get-all", "http.sslverify"])
            .check()
            .unwrap();
        assert_eq!(visible.stdout, b"true\nfalse\n");

        let full = checkout(&[("GIT_CONFIG_COUNT", &i32::MAX.to_string())]);
        assert!(matches!(
            with_settings(&full, &[("remote.r.url".into(), "u".into())]),
            Err(Error::ConfigCount(_))
        ));

        let tight = (i32::MAX - 4).to_string();
        let overflow = sync_env(
            &checkout(&[("GIT_CONFIG_COUNT", &tight)]),
            git_dir,
            &carried,
        );
        assert!(
            matches!(overflow, Err(Error::ConfigCount(_))),
            "{overflow:?}"
        );
    }
}

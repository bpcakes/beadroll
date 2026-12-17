use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::Path;

use crate::env::{DEFAULT_SSH_COMMAND, REPO_LOCATION_ENV, SYNC_REPO_CONFIG, append_config};
use crate::error::Error;
use crate::runner::Env;

pub const BOARD_ALLOWED_PROTOCOLS: [&str; 5] = ["file", "git", "http", "https", "ssh"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SshDefault {
    Inject,
    PreserveConfig,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProtocolRule {
    Always,
    User,
    Never,
}

impl ProtocolRule {
    fn parse(raw: &OsStr) -> Self {
        let Some(text) = raw.to_str() else {
            return Self::Never;
        };
        if text.eq_ignore_ascii_case("always") {
            Self::Always
        } else if text.eq_ignore_ascii_case("user") {
            Self::User
        } else {
            Self::Never
        }
    }
}

pub fn intersect_allow_protocol(raw: &OsStr) -> OsString {
    let mut kept: Vec<&str> = Vec::new();
    for entry in raw.as_bytes().split(|b| *b == b':') {
        let Ok(proto) = std::str::from_utf8(entry) else {
            continue;
        };
        if BOARD_ALLOWED_PROTOCOLS.contains(&proto) && !kept.contains(&proto) {
            kept.push(proto);
        }
    }
    OsString::from(kept.join(":"))
}

pub fn protocol_config_overrides(
    config_rows: &[(OsString, OsString)],
) -> Vec<(OsString, OsString)> {
    let mut default_rule: Option<ProtocolRule> = None;
    let mut per_proto: BTreeMap<String, ProtocolRule> = BTreeMap::new();
    for (key, value) in config_rows {
        let Some(key_str) = key.to_str() else {
            continue;
        };
        if key_str.eq_ignore_ascii_case("protocol.allow") {
            default_rule = Some(ProtocolRule::parse(value));
        } else if key_str.len() > "protocol..allow".len()
            && key_str
                .get(..9)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("protocol."))
            && key_str
                .get(key_str.len() - 6..)
                .is_some_and(|suffix| suffix.eq_ignore_ascii_case(".allow"))
        {
            // Git subsection names are case-sensitive: never fold `FILE` into `file`.
            let proto = &key_str[9..key_str.len() - 6];
            per_proto.insert(proto.to_owned(), ProtocolRule::parse(value));
        }
    }

    // Override only non-board `always` rules via Git config, keeping GIT_ALLOW_PROTOCOL unset
    // so Git preserves exact `user`/`never` redirect guards and native GIT_PROTOCOL_FROM_USER.
    let mut overrides = Vec::new();
    if default_rule == Some(ProtocolRule::Always) {
        overrides.push((OsString::from("protocol.allow"), OsString::from("never")));
        for proto in BOARD_ALLOWED_PROTOCOLS {
            if !per_proto.contains_key(proto) {
                overrides.push((
                    OsString::from(format!("protocol.{proto}.allow")),
                    OsString::from("always"),
                ));
            }
        }
    }
    for (proto, rule) in &per_proto {
        if !BOARD_ALLOWED_PROTOCOLS.contains(&proto.as_str()) && *rule == ProtocolRule::Always {
            overrides.push((
                OsString::from(format!("protocol.{proto}.allow")),
                OsString::from("never"),
            ));
        }
    }
    overrides
}

fn append_git_config_parameters(existing: &OsStr, overrides: &[(OsString, OsString)]) -> OsString {
    let mut bytes = existing.as_bytes().to_vec();
    for (key, value) in overrides {
        // GIT_CONFIG_PARAMETERS splits on the first `=`, so keys containing `=` cannot appear there.
        if key.as_bytes().contains(&b'=') {
            continue;
        }
        if !bytes.is_empty() {
            bytes.push(b' ');
        }
        bytes.push(b'\'');
        for &b in key
            .as_bytes()
            .iter()
            .chain(std::iter::once(&b'='))
            .chain(value.as_bytes())
        {
            if b == b'\'' {
                bytes.extend_from_slice(b"'\\''");
            } else {
                bytes.push(b);
            }
        }
        bytes.push(b'\'');
    }
    OsString::from_vec(bytes)
}

pub fn board_sync_env(
    detached: &Env,
    git_dir: &Path,
    ssh_override: Option<&OsStr>,
    ssh_default: SshDefault,
    protocol_overrides: &[(OsString, OsString)],
) -> Result<Env, Error> {
    let mut env: BTreeMap<OsString, OsString> = detached
        .vars()
        .iter()
        .filter(|(name, _)| {
            *name != OsStr::new("GIT_CONFIG")
                && !REPO_LOCATION_ENV
                    .iter()
                    .any(|gone| OsStr::new(gone) == *name)
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let mut set = |name: &str, value: &OsStr| {
        env.insert(name.into(), value.to_owned());
    };
    set("GIT_DIR", git_dir.as_os_str());
    for (name, value) in [
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_NO_REPLACE_OBJECTS", "1"),
        ("LC_ALL", "C"),
        ("GIT_AUTHOR_NAME", "bead"),
        ("GIT_AUTHOR_EMAIL", "bead@localhost"),
        ("GIT_COMMITTER_NAME", "bead"),
        ("GIT_COMMITTER_EMAIL", "bead@localhost"),
    ] {
        set(name, OsStr::new(value));
    }
    if let Some(ssh) = ssh_override {
        env.remove(OsStr::new("GIT_SSH"));
        env.insert("GIT_SSH_COMMAND".into(), ssh.to_owned());
    } else if ssh_default == SshDefault::Inject
        && !env.contains_key(OsStr::new("GIT_SSH_COMMAND"))
        && !env.contains_key(OsStr::new("GIT_SSH"))
    {
        env.insert("GIT_SSH_COMMAND".into(), DEFAULT_SSH_COMMAND.into());
    }
    if let Some(ambient) = env.get(OsStr::new("GIT_ALLOW_PROTOCOL")).cloned() {
        env.insert(
            "GIT_ALLOW_PROTOCOL".into(),
            intersect_allow_protocol(&ambient),
        );
    }
    // GIT_CONFIG_PARAMETERS is parsed after GIT_CONFIG_COUNT, so mirror overrides there too.
    if !protocol_overrides.is_empty()
        && let Some(params) = env.get(OsStr::new("GIT_CONFIG_PARAMETERS")).cloned()
        && !params.is_empty()
    {
        env.insert(
            "GIT_CONFIG_PARAMETERS".into(),
            append_git_config_parameters(&params, protocol_overrides),
        );
    }
    let entries = SYNC_REPO_CONFIG
        .iter()
        .map(|(k, v)| (OsStr::new(k), OsStr::new(v)))
        .chain(
            protocol_overrides
                .iter()
                .map(|(k, v)| (k.as_os_str(), v.as_os_str())),
        );
    detached.with_vars(append_config(env, entries)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_with(vars: &[(&str, &str)]) -> Env {
        Env::new(
            vars.iter()
                .map(|(k, v)| (OsString::from(k), OsString::from(v))),
            Some(Path::new("/").to_path_buf()),
            std::env::temp_dir(),
        )
        .unwrap()
    }

    fn get<'a>(env: &'a Env, name: &str) -> Option<&'a str> {
        env.var(name).and_then(OsStr::to_str)
    }

    #[test]
    fn board_sync_env_strips_repo_env_and_honors_ssh_modes() {
        let base = env_with(&[
            ("GIT_DIR", "/checkout/.git"),
            ("GIT_WORK_TREE", "/checkout"),
            ("GIT_CONFIG", "/dev/null"),
            ("GIT_CONFIG_GLOBAL", "/etc/custom.gitconfig"),
            ("GIT_SSH", "/usr/bin/custom-ssh"),
        ]);
        let overridden = board_sync_env(
            &base,
            Path::new("/boards/s/sync.git"),
            Some(OsStr::new("ssh -i /key")),
            SshDefault::Inject,
            &[],
        )
        .unwrap();
        assert_eq!(get(&overridden, "GIT_DIR"), Some("/boards/s/sync.git"));
        assert_eq!(get(&overridden, "GIT_WORK_TREE"), None);
        assert_eq!(get(&overridden, "GIT_CONFIG"), None);
        assert_eq!(
            get(&overridden, "GIT_CONFIG_GLOBAL"),
            Some("/etc/custom.gitconfig")
        );
        assert_eq!(get(&overridden, "GIT_SSH"), None);
        assert_eq!(get(&overridden, "GIT_SSH_COMMAND"), Some("ssh -i /key"));

        let clean = env_with(&[]);
        let preserved = board_sync_env(
            &clean,
            Path::new("/boards/s/sync.git"),
            None,
            SshDefault::PreserveConfig,
            &[],
        )
        .unwrap();
        assert_eq!(get(&preserved, "GIT_SSH_COMMAND"), None);
        assert_eq!(get(&preserved, "GIT_ALLOW_PROTOCOL"), None);

        let injected = board_sync_env(
            &clean,
            Path::new("/boards/s/sync.git"),
            None,
            SshDefault::Inject,
            &[],
        )
        .unwrap();
        assert_eq!(get(&injected, "GIT_SSH_COMMAND"), Some(DEFAULT_SSH_COMMAND));
        assert_eq!(get(&injected, "GIT_ALLOW_PROTOCOL"), None);
    }

    #[test]
    fn protocol_policy_intersects_ambient_and_caps_only_non_board_always_rules() {
        let ambient = env_with(&[("GIT_ALLOW_PROTOCOL", "ext:https:fd:ssh:https")]);
        let env = board_sync_env(
            &ambient,
            Path::new("/s"),
            None,
            SshDefault::PreserveConfig,
            &[],
        )
        .unwrap();
        assert_eq!(get(&env, "GIT_ALLOW_PROTOCOL"), Some("https:ssh"));

        let only_blocked = env_with(&[("GIT_ALLOW_PROTOCOL", "ext:fd")]);
        let env = board_sync_env(
            &only_blocked,
            Path::new("/s"),
            None,
            SshDefault::PreserveConfig,
            &[],
        )
        .unwrap();
        assert_eq!(get(&env, "GIT_ALLOW_PROTOCOL"), Some(""));

        // Without non-board `always` rules, no config overrides are emitted.
        let native_only = vec![
            (
                OsString::from("protocol.file.allow"),
                OsString::from("never"),
            ),
            (
                OsString::from("protocol.https.allow"),
                OsString::from("user"),
            ),
        ];
        assert!(protocol_config_overrides(&native_only).is_empty());

        // Non-board `always` rules are capped to `never` without flattening `user` board rules.
        let rows = vec![
            (OsString::from("protocol.allow"), OsString::from("always")),
            (
                OsString::from("protocol.https.allow"),
                OsString::from("user"),
            ),
            (
                OsString::from("protocol.FILE.allow"),
                OsString::from("always"),
            ),
            (
                OsString::from("protocol.ext.allow"),
                OsString::from("always"),
            ),
        ];
        let overrides = protocol_config_overrides(&rows);
        assert_eq!(
            overrides,
            vec![
                (OsString::from("protocol.allow"), OsString::from("never")),
                (
                    OsString::from("protocol.file.allow"),
                    OsString::from("always"),
                ),
                (
                    OsString::from("protocol.git.allow"),
                    OsString::from("always"),
                ),
                (
                    OsString::from("protocol.http.allow"),
                    OsString::from("always"),
                ),
                (
                    OsString::from("protocol.ssh.allow"),
                    OsString::from("always"),
                ),
                (
                    OsString::from("protocol.FILE.allow"),
                    OsString::from("never"),
                ),
                (
                    OsString::from("protocol.ext.allow"),
                    OsString::from("never"),
                ),
            ]
        );
        // Overrides also beat GIT_CONFIG_PARAMETERS when present.
        let with_params = env_with(&[("GIT_CONFIG_PARAMETERS", "'protocol.ext.allow=always'")]);
        let built = board_sync_env(
            &with_params,
            Path::new("/s"),
            None,
            SshDefault::PreserveConfig,
            &overrides,
        )
        .unwrap();
        assert_eq!(get(&built, "GIT_ALLOW_PROTOCOL"), None);
        assert!(
            get(&built, "GIT_CONFIG_PARAMETERS")
                .unwrap()
                .ends_with("'protocol.ext.allow=never'")
        );
    }
}

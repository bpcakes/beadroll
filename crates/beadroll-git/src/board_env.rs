use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;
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
enum ProtocolOrigin {
    User,
    Untrusted,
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

fn intersect_lists(a: &OsStr, b: &OsStr) -> OsString {
    let left = intersect_allow_protocol(a);
    let right = intersect_allow_protocol(b);
    let right_items: Vec<&str> = right
        .to_str()
        .map(|text| text.split(':').filter(|s| !s.is_empty()).collect())
        .unwrap_or_default();
    let kept: Vec<&str> = left
        .to_str()
        .map(|text| {
            text.split(':')
                .filter(|s| !s.is_empty() && right_items.contains(s))
                .collect()
        })
        .unwrap_or_default();
    OsString::from(kept.join(":"))
}

fn parse_git_int_unit(text: &str) -> Option<(&str, i128)> {
    let last = text.as_bytes().last().copied()?;
    let (digits, mult) = match last {
        b'k' | b'K' => (&text[..text.len() - 1], 1024i128),
        b'm' | b'M' => (&text[..text.len() - 1], 1024i128 * 1024),
        b'g' | b'G' => (&text[..text.len() - 1], 1024i128 * 1024 * 1024),
        _ => (text, 1i128),
    };
    (!digits.is_empty()).then_some((digits, mult))
}

fn parse_git_env_bool(raw: &OsStr) -> Option<bool> {
    let text = raw.to_str()?;
    if text.is_empty()
        || text.eq_ignore_ascii_case("false")
        || text.eq_ignore_ascii_case("no")
        || text.eq_ignore_ascii_case("off")
    {
        return Some(false);
    }
    if text.eq_ignore_ascii_case("true")
        || text.eq_ignore_ascii_case("yes")
        || text.eq_ignore_ascii_case("on")
    {
        return Some(true);
    }
    let (sign, rest) = if let Some(rest) = text.strip_prefix('-') {
        (-1i128, rest)
    } else if let Some(rest) = text.strip_prefix('+') {
        (1i128, rest)
    } else {
        (1i128, text)
    };
    let (digits, mult) = parse_git_int_unit(rest)?;
    let magnitude = if let Some(hex) = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"))
    {
        if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        i128::from_str_radix(hex, 16).ok()?
    } else if digits.starts_with('0') && digits.len() > 1 {
        if !digits.bytes().all(|b| matches!(b, b'0'..=b'7')) {
            return None;
        }
        i128::from_str_radix(digits, 8).ok()?
    } else {
        if !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        digits.parse::<i128>().ok()?
    };
    let value = magnitude.checked_mul(mult)?.checked_mul(sign)?;
    if value < i128::from(i64::MIN) || value > i128::from(i64::MAX) {
        return None;
    }
    Some(value != 0)
}

fn git_protocol_origin(env: &Env) -> ProtocolOrigin {
    let Some(raw) = env.var("GIT_PROTOCOL_FROM_USER") else {
        return ProtocolOrigin::User;
    };
    match parse_git_env_bool(raw) {
        Some(true) => ProtocolOrigin::User,
        Some(false) | None => ProtocolOrigin::Untrusted,
    }
}

pub fn effective_protocol_allow(
    detached: &Env,
    config_rows: &[(OsString, OsString)],
    endpoint_protocol: Option<&str>,
) -> Option<OsString> {
    if let Some(ambient) = detached.var("GIT_ALLOW_PROTOCOL") {
        return Some(intersect_allow_protocol(ambient));
    }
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
    // Only synthesize GIT_ALLOW_PROTOCOL when config enables a non-board protocol with `always`;
    // otherwise leave it unset so Git enforces `user`/`never` and HTTP redirect rules natively.
    let non_board_always = default_rule == Some(ProtocolRule::Always)
        || per_proto.iter().any(|(proto, rule)| {
            !BOARD_ALLOWED_PROTOCOLS.contains(&proto.as_str()) && *rule == ProtocolRule::Always
        });
    if !non_board_always {
        return None;
    }
    let origin = git_protocol_origin(detached);
    let mut kept = Vec::new();
    for proto in BOARD_ALLOWED_PROTOCOLS {
        let builtin = if proto == "file" {
            ProtocolRule::User
        } else {
            ProtocolRule::Always
        };
        let rule = per_proto
            .get(proto)
            .copied()
            .or(default_rule)
            .unwrap_or(builtin);
        let allowed = match rule {
            ProtocolRule::Always => true,
            ProtocolRule::User => {
                origin == ProtocolOrigin::User && endpoint_protocol == Some(proto)
            }
            ProtocolRule::Never => false,
        };
        if allowed {
            kept.push(proto);
        }
    }
    Some(OsString::from(kept.join(":")))
}

pub fn board_sync_env(
    detached: &Env,
    git_dir: &Path,
    ssh_override: Option<&OsStr>,
    ssh_default: SshDefault,
    protocol_allow: Option<&OsStr>,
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
    match (
        env.get(OsStr::new("GIT_ALLOW_PROTOCOL")).cloned(),
        protocol_allow,
    ) {
        (Some(ambient), Some(filtered)) => {
            env.insert(
                "GIT_ALLOW_PROTOCOL".into(),
                intersect_lists(&ambient, filtered),
            );
        }
        (Some(ambient), None) => {
            env.insert(
                "GIT_ALLOW_PROTOCOL".into(),
                intersect_allow_protocol(&ambient),
            );
        }
        (None, Some(filtered)) => {
            env.insert(
                "GIT_ALLOW_PROTOCOL".into(),
                intersect_allow_protocol(filtered),
            );
        }
        (None, None) => {}
    }
    let entries = SYNC_REPO_CONFIG.map(|(k, v)| (OsStr::new(k), OsStr::new(v)));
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
            ("GIT_CONFIG_GLOBAL", "/etc/custom.gitconfig"),
            ("GIT_SSH", "/usr/bin/custom-ssh"),
        ]);
        let overridden = board_sync_env(
            &base,
            Path::new("/boards/s/sync.git"),
            Some(OsStr::new("ssh -i /key")),
            SshDefault::Inject,
            None,
        )
        .unwrap();
        assert_eq!(get(&overridden, "GIT_DIR"), Some("/boards/s/sync.git"));
        assert_eq!(get(&overridden, "GIT_WORK_TREE"), None);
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
            None,
        )
        .unwrap();
        assert_eq!(get(&preserved, "GIT_SSH_COMMAND"), None);
        assert_eq!(get(&preserved, "GIT_ALLOW_PROTOCOL"), None);

        let injected = board_sync_env(
            &clean,
            Path::new("/boards/s/sync.git"),
            None,
            SshDefault::Inject,
            None,
        )
        .unwrap();
        assert_eq!(get(&injected, "GIT_SSH_COMMAND"), Some(DEFAULT_SSH_COMMAND));
        assert_eq!(get(&injected, "GIT_ALLOW_PROTOCOL"), None);
    }

    #[test]
    fn protocol_policy_preserves_never_rules_and_intersects_ambient_allowlist() {
        let ambient = env_with(&[("GIT_ALLOW_PROTOCOL", "ext:https:fd:ssh:https")]);
        let env = board_sync_env(
            &ambient,
            Path::new("/s"),
            None,
            SshDefault::PreserveConfig,
            None,
        )
        .unwrap();
        assert_eq!(get(&env, "GIT_ALLOW_PROTOCOL"), Some("https:ssh"));

        let only_blocked = env_with(&[("GIT_ALLOW_PROTOCOL", "ext:fd")]);
        let env = board_sync_env(
            &only_blocked,
            Path::new("/s"),
            None,
            SshDefault::PreserveConfig,
            None,
        )
        .unwrap();
        assert_eq!(get(&env, "GIT_ALLOW_PROTOCOL"), Some(""));

        let clean = env_with(&[]);
        // Without a non-board `always` rule, GIT_ALLOW_PROTOCOL stays unset so Git enforces
        // `never` and `user` (including HTTP redirect downgrade guards) natively.
        let native_only = vec![
            (
                OsString::from("protocol.file.allow"),
                OsString::from("never"),
            ),
            (
                OsString::from("protocol.http.allow"),
                OsString::from("user"),
            ),
        ];
        assert_eq!(
            effective_protocol_allow(&clean, &native_only, Some("https")),
            None
        );

        // A non-board `always` rule triggers synthesis without promoting `user`-only protocols.
        let non_board_always = vec![
            (
                OsString::from("protocol.file.allow"),
                OsString::from("never"),
            ),
            (
                OsString::from("protocol.FILE.allow"),
                OsString::from("always"),
            ),
            (
                OsString::from("protocol.ext.allow"),
                OsString::from("always"),
            ),
            (
                OsString::from("protocol.http.allow"),
                OsString::from("user"),
            ),
        ];
        assert_eq!(
            effective_protocol_allow(&clean, &non_board_always, Some("https")),
            Some(OsString::from("git:https:ssh"))
        );
        let upper_only = vec![
            (OsString::from("protocol.allow"), OsString::from("never")),
            (
                OsString::from("protocol.FILE.allow"),
                OsString::from("always"),
            ),
        ];
        assert_eq!(
            effective_protocol_allow(&clean, &upper_only, Some("file")),
            Some(OsString::new())
        );

        let with_legacy = env_with(&[("GIT_CONFIG", "/dev/null")]);
        let stripped = board_sync_env(
            &with_legacy,
            Path::new("/s"),
            None,
            SshDefault::PreserveConfig,
            None,
        )
        .unwrap();
        assert_eq!(get(&stripped, "GIT_CONFIG"), None);
    }

    #[test]
    fn synthesized_user_protocol_follows_git_protocol_from_user_grammar() {
        let clean = env_with(&[]);
        // Synthesized `user` endpoint protocol follows Git's exact GIT_PROTOCOL_FROM_USER grammar.
        let file_user_with_ext_always = vec![
            (
                OsString::from("protocol.ext.allow"),
                OsString::from("always"),
            ),
            (
                OsString::from("protocol.file.allow"),
                OsString::from("user"),
            ),
        ];
        for truthy in ["1", "true", "0x1", "1k"] {
            let env = env_with(&[("GIT_PROTOCOL_FROM_USER", truthy)]);
            assert_eq!(
                effective_protocol_allow(&env, &file_user_with_ext_always, Some("file")),
                Some(OsString::from("file:git:http:https:ssh")),
                "{truthy}"
            );
        }
        for falsy_or_invalid in ["0", "false", "", "08", " true "] {
            let env = env_with(&[("GIT_PROTOCOL_FROM_USER", falsy_or_invalid)]);
            assert_eq!(
                effective_protocol_allow(&env, &file_user_with_ext_always, Some("file")),
                Some(OsString::from("git:http:https:ssh")),
                "{falsy_or_invalid:?}"
            );
        }
        // Even with GIT_PROTOCOL_FROM_USER=1, a `user` protocol is not promoted for another scheme.
        assert_eq!(
            effective_protocol_allow(&clean, &file_user_with_ext_always, Some("https")),
            Some(OsString::from("git:http:https:ssh"))
        );
    }
}

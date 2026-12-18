use std::ffi::OsStr;
use std::time::Duration;

use beadroll_core::board::{
    DEFAULT_BOARD_PREFIX, DEFAULT_BOARD_REF, DEFAULT_INBOX_LIMIT, InboxLimit,
};
use beadroll_core::code::Code;
use beadroll_git::ObjectFormat;
use beadroll_store::{ForceMode, SetDefault};
use beadroll_sync::SshCommandUpdate;

use crate::cli::parse::Namespace;
use crate::commands::Failure;
use crate::commands::board::{
    BoardAgent, BoardSelect, ChannelsArgs, ConfigArgs, DoctorArgs, FieldChange, HookArgs,
    InboxAdvance, InboxArgs, InitArgs, JoinArgs, LeaveArgs, LeaveMode, LeaveTarget, ListArgs,
    ListScope, OnboardArgs, PendingArgs, PrimeArgs, PullMode, ReadArgs, ReadTarget, RebindArgs,
    RekeyArgs, SyncArgs, WhoamiArgs,
};

pub(super) fn utf8(value: &OsStr, label: &str) -> Result<String, Failure> {
    value
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| Failure::new(Code::Validation, format!("{label} must be valid UTF-8")))
}

pub(super) fn opt_text(ns: &Namespace, dest: &str, label: &str) -> Result<Option<String>, Failure> {
    ns.text(dest).map(|v| utf8(v, label)).transpose()
}

pub(super) fn required_text(ns: &Namespace, dest: &str, label: &str) -> Result<String, Failure> {
    let Some(raw) = ns.text(dest) else {
        return Err(Failure::new(
            Code::Usage,
            format!("missing required {label}"),
        ));
    };
    let text = utf8(raw, label)?;
    if text.is_empty() {
        return Err(Failure::new(
            Code::Validation,
            format!("{label} must not be empty"),
        ));
    }
    Ok(text)
}

fn force_mode(ns: &Namespace) -> ForceMode {
    if ns.flag("force") {
        ForceMode::Force
    } else {
        ForceMode::Safe
    }
}

fn set_default(ns: &Namespace) -> SetDefault {
    if ns.flag("default") {
        SetDefault::MakeDefault
    } else {
        SetDefault::MakeDefaultIfFirst
    }
}

fn list_scope(ns: &Namespace) -> ListScope {
    if ns.flag("all") {
        ListScope::All
    } else {
        ListScope::Active
    }
}

pub(super) fn pull_mode(ns: &Namespace) -> PullMode {
    if ns.flag("local") {
        PullMode::Local
    } else {
        PullMode::Online
    }
}

fn ssh_update(ns: &Namespace) -> Result<SshCommandUpdate, Failure> {
    if ns.flag("clear_ssh_command") {
        return Ok(SshCommandUpdate::Clear);
    }
    match opt_text(ns, "ssh_command", "--ssh-command")? {
        Some(cmd) => Ok(SshCommandUpdate::Set(cmd)),
        None => Ok(SshCommandUpdate::Keep),
    }
}

pub(super) fn init(ns: &Namespace) -> Result<InitArgs, Failure> {
    let object_format = match opt_text(ns, "object_format", "--object-format")? {
        None => None,
        Some(raw) => match raw.as_str() {
            "sha1" => Some(ObjectFormat::Sha1),
            "sha256" => Some(ObjectFormat::Sha256),
            _ => {
                return Err(Failure::new(
                    Code::Usage,
                    format!("invalid --object-format {raw:?}: expected sha1 or sha256"),
                ));
            }
        },
    };
    Ok(InitArgs {
        remote: required_text(ns, "remote", "--remote URL")?,
        alias: opt_text(ns, "alias", "--alias")?,
        prefix: opt_text(ns, "prefix", "--prefix")?
            .unwrap_or_else(|| DEFAULT_BOARD_PREFIX.to_owned()),
        ref_name: opt_text(ns, "ref_name", "--ref")?
            .unwrap_or_else(|| DEFAULT_BOARD_REF.to_owned()),
        object_format,
        handle: opt_text(ns, "handle", "--handle")?,
        ssh_command: opt_text(ns, "ssh_command", "--ssh-command")?,
        set_default: set_default(ns),
    })
}

pub(super) fn join(ns: &Namespace) -> Result<JoinArgs, Failure> {
    Ok(JoinArgs {
        remote: required_text(ns, "remote", "REMOTE")?,
        alias: opt_text(ns, "alias", "--alias")?,
        ref_name: opt_text(ns, "ref_name", "--ref")?
            .unwrap_or_else(|| DEFAULT_BOARD_REF.to_owned()),
        handle: opt_text(ns, "handle", "--handle")?,
        ssh_command: opt_text(ns, "ssh_command", "--ssh-command")?,
        set_default: set_default(ns),
        force: force_mode(ns),
    })
}

pub(super) fn rebind(ns: &Namespace) -> Result<RebindArgs, Failure> {
    Ok(RebindArgs {
        alias: required_text(ns, "alias", "ALIAS")?,
        new_remote: required_text(ns, "new_remote", "NEW_REMOTE")?,
        ssh_command: ssh_update(ns)?,
        force: force_mode(ns),
    })
}

pub(super) fn config(ns: &Namespace) -> Result<ConfigArgs, Failure> {
    let handle = if ns.flag("clear_handle") {
        FieldChange::Clear
    } else if let Some(val) = opt_text(ns, "handle", "--handle")? {
        FieldChange::Set(val)
    } else {
        FieldChange::Keep
    };
    let default = if ns.flag("clear_default") {
        FieldChange::Clear
    } else if let Some(val) = opt_text(ns, "default", "--default")? {
        FieldChange::Set(val)
    } else {
        FieldChange::Keep
    };
    Ok(ConfigArgs {
        handle,
        default,
        ssh_command: ssh_update(ns)?,
        board: opt_text(ns, "board", "--board")?,
    })
}

pub(super) fn list(ns: &Namespace) -> ListArgs {
    ListArgs {
        scope: list_scope(ns),
    }
}

pub(super) fn leave(ns: &Namespace) -> Result<LeaveArgs, Failure> {
    let target = match (
        opt_text(ns, "alias", "ALIAS")?,
        opt_text(ns, "store", "--store")?,
    ) {
        (Some(alias), None) => LeaveTarget::Alias(alias),
        (None, Some(store)) => LeaveTarget::Store(store),
        _ => {
            return Err(Failure::new(
                Code::Usage,
                "pass either ALIAS or --store HASH",
            ));
        }
    };
    let mode = if ns.flag("forget") {
        LeaveMode::Forget(force_mode(ns))
    } else {
        if matches!(target, LeaveTarget::Store(_)) {
            return Err(Failure::new(Code::Usage, "--store HASH requires --forget"));
        }
        LeaveMode::Retain
    };
    Ok(LeaveArgs { target, mode })
}

pub(super) fn sync(ns: &Namespace) -> Result<SyncArgs, Failure> {
    Ok(SyncArgs {
        board: opt_text(ns, "board", "--board")?,
    })
}

pub(super) fn rekey(ns: &Namespace) -> Result<RekeyArgs, Failure> {
    Ok(RekeyArgs {
        board: opt_text(ns, "board", "--board")?,
        force: force_mode(ns),
    })
}

pub(super) fn whoami(ns: &Namespace) -> Result<WhoamiArgs, Failure> {
    Ok(WhoamiArgs {
        board: opt_text(ns, "board", "--board")?,
        as_handle: ns.text("as_handle").map(OsStr::to_os_string),
    })
}

pub(super) fn doctor(ns: &Namespace) -> Result<DoctorArgs, Failure> {
    Ok(DoctorArgs {
        board: opt_text(ns, "board", "--board")?,
    })
}

pub(super) fn prime(ns: &Namespace) -> Result<PrimeArgs, Failure> {
    Ok(PrimeArgs {
        board: opt_text(ns, "board", "--board")?,
        as_handle: ns.text("as_handle").map(OsStr::to_os_string),
        pull: pull_mode(ns),
    })
}

pub(super) fn channels(ns: &Namespace) -> Result<ChannelsArgs, Failure> {
    Ok(ChannelsArgs {
        board: opt_text(ns, "board", "--board")?,
        scope: list_scope(ns),
        pull: pull_mode(ns),
    })
}

fn parse_kinds(ns: &Namespace) -> Result<Vec<String>, Failure> {
    let mut kinds = Vec::new();
    for raw in ns.texts("kind") {
        let text = utf8(raw, "--kind")?;
        for part in text.split(',') {
            let trimmed = part.trim().to_ascii_lowercase();
            if trimmed.is_empty() {
                return Err(Failure::new(
                    Code::Validation,
                    "--kind must not contain empty kind names",
                ));
            }
            kinds.push(trimmed);
        }
    }
    Ok(kinds)
}

fn parse_limit(ns: &Namespace) -> Result<Option<usize>, Failure> {
    ns.int("limit")
        .map(|val| {
            let raw = val.as_i128();
            if raw < 0 {
                return Err(Failure::new(
                    Code::Validation,
                    "--limit must be non-negative",
                ));
            }
            usize::try_from(raw).map_err(|_| Failure::new(Code::Validation, "--limit is too large"))
        })
        .transpose()
}

pub(super) fn parse_board_select(ns: &Namespace) -> Result<BoardSelect, Failure> {
    let board = opt_text(ns, "board", "--board")?;
    let all = ns.flag("all_boards");
    match (board, all) {
        (Some(_), true) => Err(Failure::new(
            Code::Usage,
            "--board and --all-boards cannot be used together",
        )),
        (None, true) => Ok(BoardSelect::All),
        (flag, false) => Ok(BoardSelect::Single(flag)),
    }
}

pub(super) fn pending(ns: &Namespace) -> Result<PendingArgs, Failure> {
    Ok(PendingArgs {
        select: parse_board_select(ns)?,
        as_handle: ns.text("as_handle").map(OsStr::to_os_string),
        kinds: parse_kinds(ns)?,
        pull: pull_mode(ns),
    })
}

pub(super) fn inbox(ns: &Namespace) -> Result<InboxArgs, Failure> {
    let limit = InboxLimit::from_cli(parse_limit(ns)?.unwrap_or(DEFAULT_INBOX_LIMIT));
    let advance = if ns.flag("peek") {
        InboxAdvance::Peek
    } else {
        InboxAdvance::Commit
    };
    Ok(InboxArgs {
        select: parse_board_select(ns)?,
        as_handle: ns.text("as_handle").map(OsStr::to_os_string),
        limit,
        advance,
        pull: pull_mode(ns),
    })
}

pub(super) fn read(ns: &Namespace) -> Result<ReadArgs, Failure> {
    let target = match (
        opt_text(ns, "target", "TARGET")?,
        opt_text(ns, "channel", "--channel")?,
        opt_text(ns, "thread", "--thread")?,
    ) {
        (Some(raw), None, None) => ReadTarget::Auto(raw),
        (None, Some(ch), None) => ReadTarget::Channel(ch),
        (None, None, Some(id)) => ReadTarget::Thread(id),
        (None, None, None) => ReadTarget::All,
        _ => {
            return Err(Failure::new(
                Code::Usage,
                "specify at most one of TARGET, --channel, or --thread",
            ));
        }
    };
    Ok(ReadArgs {
        target,
        board: opt_text(ns, "board", "--board")?,
        as_handle: ns.text("as_handle").map(OsStr::to_os_string),
        kinds: parse_kinds(ns)?,
        scope: list_scope(ns),
        limit: parse_limit(ns)?,
        pull: pull_mode(ns),
    })
}

const DEFAULT_HOOK_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_HOOK_TIMEOUT_SECS: u64 = 24 * 60 * 60;

fn parse_agent(raw: &str, label: &str) -> Result<BoardAgent, Failure> {
    BoardAgent::parse(raw).ok_or_else(|| {
        Failure::new(
            Code::Usage,
            format!("invalid {label} {raw:?}: expected claude, codex, cursor, or antigravity"),
        )
    })
}

pub(super) fn parse_positive_duration(raw: &str, label: &str) -> Result<Duration, Failure> {
    if raw.is_empty() || raw.bytes().any(|b| b.is_ascii_whitespace() || b == b'-') {
        return Err(Failure::new(
            Code::Usage,
            format!("invalid {label} {raw:?}: expected a positive duration such as 8s or 500ms"),
        ));
    }
    let (number, unit_scale_ns): (&str, u128) = if let Some(v) = raw.strip_suffix("ms") {
        (v, 1_000_000)
    } else if let Some(v) = raw.strip_suffix('s') {
        (v, 1_000_000_000)
    } else if let Some(v) = raw.strip_suffix('m') {
        (v, 60 * 1_000_000_000)
    } else if let Some(v) = raw.strip_suffix('h') {
        (v, 3600 * 1_000_000_000)
    } else {
        (raw, 1_000_000_000)
    };
    let (whole_str, frac_str) = match number.split_once('.') {
        Some((w, f)) => (w, Some(f)),
        None => (number, None),
    };
    if whole_str.is_empty()
        || !whole_str.bytes().all(|b| b.is_ascii_digit())
        || frac_str.is_some_and(|f| f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(Failure::new(
            Code::Usage,
            format!("invalid {label} {raw:?}: expected a positive duration such as 8s or 500ms"),
        ));
    }
    let whole: u128 = whole_str
        .parse()
        .map_err(|_| Failure::new(Code::Usage, format!("{label} {raw:?} is out of range")))?;
    let mut nanos = whole
        .checked_mul(unit_scale_ns)
        .ok_or_else(|| Failure::new(Code::Usage, format!("{label} {raw:?} is out of range")))?;
    if let Some(frac) = frac_str {
        let mut scale = unit_scale_ns;
        for byte in frac.bytes() {
            scale /= 10;
            if scale == 0 {
                break;
            }
            nanos = nanos
                .checked_add(u128::from(byte - b'0') * scale)
                .ok_or_else(|| {
                    Failure::new(Code::Usage, format!("{label} {raw:?} is out of range"))
                })?;
        }
    }
    let max_nanos = u128::from(MAX_HOOK_TIMEOUT_SECS) * 1_000_000_000;
    if nanos == 0 || nanos > max_nanos {
        return Err(Failure::new(
            Code::Usage,
            format!("{label} {raw:?} must be greater than 0 and at most 24h"),
        ));
    }
    let secs = u64::try_from(nanos / 1_000_000_000).unwrap_or(MAX_HOOK_TIMEOUT_SECS);
    let subsec = (nanos % 1_000_000_000) as u32;
    Ok(Duration::new(secs, subsec))
}

pub(super) fn onboard(ns: &Namespace) -> Result<OnboardArgs, Failure> {
    let agent = opt_text(ns, "agent", "--agent")?
        .map(|raw| parse_agent(&raw, "--agent"))
        .transpose()?;
    Ok(OnboardArgs { agent })
}

pub(super) fn hook(ns: &Namespace) -> Result<HookArgs, Failure> {
    let agent_raw = required_text(ns, "agent", "AGENT")?;
    let agent = parse_agent(&agent_raw, "AGENT")?;
    let timeout = match opt_text(ns, "timeout", "--timeout")? {
        Some(raw) => parse_positive_duration(&raw, "--timeout")?,
        None => DEFAULT_HOOK_TIMEOUT,
    };
    Ok(HookArgs {
        agent,
        board: opt_text(ns, "board", "--board")?,
        timeout,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_timeout_parser_accepts_positive_durations_and_rejects_zero_or_invalid() {
        assert_eq!(
            parse_positive_duration("8s", "--timeout").unwrap(),
            Duration::from_secs(8)
        );
        assert_eq!(
            parse_positive_duration("500ms", "--timeout").unwrap(),
            Duration::from_millis(500)
        );
        assert_eq!(
            parse_positive_duration("1.5s", "--timeout").unwrap(),
            Duration::from_millis(1500)
        );
        assert_eq!(
            parse_positive_duration("2m", "--timeout").unwrap(),
            Duration::from_secs(120)
        );
        assert_eq!(
            parse_positive_duration("1h", "--timeout").unwrap(),
            Duration::from_secs(3600)
        );
        assert_eq!(
            parse_positive_duration("3", "--timeout").unwrap(),
            Duration::from_secs(3)
        );
        for bad in [
            "",
            "0",
            "0s",
            "0ms",
            "0.0s",
            "-1s",
            "inf",
            "nan",
            "8x",
            " 8s",
            "8s ",
            "9999999999999s",
        ] {
            assert!(
                parse_positive_duration(bad, "--timeout").is_err(),
                "{bad:?} must be rejected"
            );
        }
    }
}

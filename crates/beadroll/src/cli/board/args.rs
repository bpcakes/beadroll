use std::ffi::OsStr;
use std::time::Duration;

use beadroll_core::board::{
    BoardLink, DEFAULT_BOARD_PREFIX, DEFAULT_BOARD_REF, DEFAULT_INBOX_LIMIT, InboxLimit,
    is_valid_board_alias, is_valid_board_channel,
};
use beadroll_core::code::Code;
use beadroll_git::ObjectFormat;
use beadroll_store::{ForceMode, SetDefault};
use beadroll_sync::SshCommandUpdate;

use super::duration::parse_hook;
use super::links;
use crate::cli::parse::Namespace;
use crate::commands::Failure;
use crate::commands::board::{
    BoardAgent, BoardContext, BoardSelect, ChannelsArgs, ConfigArgs, FieldChange, HookArgs,
    InboxAdvance, InboxArgs, InitArgs, JoinArgs, LeaveArgs, LeaveMode, LeaveTarget, ListArgs,
    ListScope, OnboardArgs, PendingArgs, PendingView, PrimeArgs, PullMode, ReadArgs, ReadTarget,
    RebindArgs, RekeyArgs, SearchArgs, SnoozeArgs, WhoamiArgs, select_issues,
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

pub(super) fn force_mode(ns: &Namespace) -> ForceMode {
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

fn remote(ns: &Namespace, positional: &str, option: &str) -> Result<String, Failure> {
    if ns.text(option).is_some() {
        required_text(ns, option, "--remote URL")
    } else {
        required_text(ns, positional, "REMOTE")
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
        remote: remote(ns, "remote_arg", "remote")?,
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
        remote: remote(ns, "remote", "remote_opt")?,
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

fn channel_filter(ns: &Namespace) -> Result<Option<String>, Failure> {
    let channel = opt_text(ns, "channel", "--channel")?;
    if let Some(ch) = &channel
        && !is_valid_board_channel(ch)
    {
        return Err(Failure::new(
            Code::InvalidChannel,
            format!("invalid channel name {ch:?}"),
        ));
    }
    Ok(channel)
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
        view: if ns.flag("snoozed") {
            PendingView::Snoozed
        } else {
            PendingView::Active
        },
        select: parse_board_select(ns)?,
        as_handle: ns.text("as_handle").map(OsStr::to_os_string),
        channel: channel_filter(ns)?,
        kinds: parse_kinds(ns)?,
        pull: pull_mode(ns),
    })
}

pub(super) fn snooze(ns: &Namespace) -> Result<SnoozeArgs, Failure> {
    let duration = if ns.flag("clear") {
        None
    } else {
        let raw = required_text(ns, "duration", "--for")?;
        let duration = super::duration::parse(&raw, "--for")?;
        if duration.is_zero() {
            return Err(Failure::new(
                Code::Validation,
                "--for must be greater than zero",
            ));
        }
        Some(duration)
    };
    Ok(SnoozeArgs {
        board: opt_text(ns, "board", "--board")?,
        as_handle: ns.text("as_handle").map(OsStr::to_os_string),
        thread_id: required_text(ns, "thread_id", "THREAD_ID")?,
        duration,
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

pub(super) fn search(ns: &Namespace, ctx: &BoardContext) -> Result<SearchArgs, Failure> {
    let select = parse_board_select(ns)?;
    if let BoardSelect::Single(Some(alias)) = &select
        && !is_valid_board_alias(alias)
    {
        return Err(Failure::new(
            Code::Validation,
            format!("invalid board alias {alias:?}"),
        ));
    }
    let kinds = parse_kinds(ns)?;
    let limit = parse_limit(ns)?.unwrap_or(20);
    let text = opt_text(ns, "text", "TEXT")?;
    if text.as_deref().is_some_and(|s| s.trim().is_empty()) {
        return Err(Failure::new(
            Code::Validation,
            "search TEXT must not be blank",
        ));
    }
    let channel = channel_filter(ns)?;
    let target = if let Some(raw) = ns.text("issue_ref") {
        Some(links::issue_ref(raw)?)
    } else if let Some(raw) = ns.text("pr") {
        Some(links::pull_request(raw)?)
    } else if let Some(key) = opt_text(ns, "issue", "--issue")? {
        if key.trim().is_empty() {
            return Err(Failure::new(Code::Validation, "--issue must not be blank"));
        }
        let mut issue = select_issues(ctx, &[key])?
            .pop()
            .ok_or_else(|| Failure::new(Code::IssueNotFound, "no matching issue"))?;
        // A current lookup key need not be the key when any match was posted.
        if let BoardLink::Issue { key, .. } = &mut issue.link {
            *key = None;
        }
        Some(issue.link)
    } else if text.is_none() {
        return Err(Failure::new(
            Code::Usage,
            "provide TEXT, --issue KEY, --issue-ref WORKSPACE/UID or --pr URL",
        ));
    } else {
        None
    };
    Ok(SearchArgs {
        text,
        target,
        channel,
        select,
        kinds,
        scope: list_scope(ns),
        limit,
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
        resolve_links: ns.flag("resolve_links"),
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

fn parse_agent(raw: &str, label: &str) -> Result<BoardAgent, Failure> {
    BoardAgent::parse(raw).ok_or_else(|| {
        Failure::new(
            Code::Usage,
            format!("invalid {label} {raw:?}: expected claude, codex, cursor, or antigravity"),
        )
    })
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
        Some(raw) => parse_hook(&raw)?,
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
        assert_eq!(parse_hook("8s").unwrap(), Duration::from_secs(8));
        assert_eq!(parse_hook("500ms").unwrap(), Duration::from_millis(500));
        assert_eq!(parse_hook("1.5s").unwrap(), Duration::from_millis(1500));
        assert_eq!(parse_hook("2m").unwrap(), Duration::from_secs(120));
        assert_eq!(parse_hook("1h").unwrap(), Duration::from_secs(3600));
        assert_eq!(parse_hook("3").unwrap(), Duration::from_secs(3));
        assert_eq!(
            parse_hook("0.0000000001m").unwrap(),
            Duration::from_nanos(6)
        );
        assert_eq!(parse_hook("24h").unwrap(), Duration::from_hours(24));
        assert_eq!(parse_hook(" 1d ").unwrap(), Duration::from_hours(24));
        assert_eq!(parse_hook("1m30s").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_hook(".5s").unwrap(), Duration::from_millis(500));
        assert_eq!(parse_hook("1.s").unwrap(), Duration::from_secs(1));
        for bad in [
            "1d1ms",
            "24.00000001h",
            "10m1",
            "1μs",
            "",
            "0",
            "0s",
            "0ms",
            "0.0s",
            "-1s",
            "inf",
            "nan",
            "8x",
            "8 s",
            "9999999999999s",
        ] {
            assert_eq!(
                parse_hook(bad).unwrap_err().code,
                Code::Validation,
                "{bad:?}"
            );
        }
    }
}

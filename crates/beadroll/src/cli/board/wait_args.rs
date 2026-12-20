use std::ffi::OsStr;
use std::path::PathBuf;
use std::time::Duration;

use beadroll_core::board::is_valid_board_channel;
use beadroll_core::code::Code;
use beadroll_core::id::EventId;

use super::args::{opt_text, parse_board_select, pull_mode};
use super::duration::parse as parse_duration;
use crate::cli::parse::Namespace;
use crate::commands::Failure;
use crate::commands::board::{BoardSelect, StreamMode, WaitArgs, WaitTarget, WaitTimeout};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const DEFAULT_INTERVAL: Duration = Duration::from_secs(15);

pub(super) fn wait(ns: &Namespace) -> Result<WaitArgs, Failure> {
    let select = parse_board_select(ns)?;
    let target = parse_wait_target(ns)?;
    let after = parse_after(ns)?;
    let cursor_file = parse_cursor_file(ns)?;
    let timeout = match opt_text(ns, "timeout", "--timeout")? {
        Some(raw) => parse_timeout(&raw)?,
        None => WaitTimeout::Finite(DEFAULT_TIMEOUT),
    };
    let interval = match opt_text(ns, "interval", "--interval")? {
        Some(raw) => parse_interval(&raw)?,
        None => DEFAULT_INTERVAL,
    };
    let stream = if ns.flag("stream") {
        StreamMode::Stream
    } else {
        StreamMode::SingleBatch
    };

    if select == BoardSelect::All {
        if after.is_some() {
            return Err(Failure::new(
                Code::Usage,
                "--after requires a single thread target and cannot be used with --all-boards",
            ));
        }
        match &target {
            WaitTarget::Thread(_) => return Err(single_board_required()),
            WaitTarget::Auto(raw) if EventId::parse(raw).is_some() => {
                return Err(single_board_required());
            }
            WaitTarget::Auto(raw) => validate_channel(raw)?,
            _ => {}
        }
    }

    if after.is_some() {
        if cursor_file.is_some() {
            return Err(Failure::new(
                Code::Usage,
                "--after cannot be used with --cursor-file",
            ));
        }
        match &target {
            WaitTarget::Thread(_) => {}
            WaitTarget::Auto(raw) if !raw.contains('/') => {}
            WaitTarget::Auto(_) | WaitTarget::Channel(_) => {
                return Err(Failure::new(
                    Code::Usage,
                    "--after requires a single thread target and cannot be used with a channel",
                ));
            }
            WaitTarget::Inbox => {
                return Err(Failure::new(
                    Code::Usage,
                    "--after requires a single thread target and cannot be used with --inbox",
                ));
            }
            WaitTarget::All => {
                return Err(Failure::new(
                    Code::Usage,
                    "--after requires a single thread target (TARGET or --thread ID)",
                ));
            }
        }
    }

    Ok(WaitArgs {
        target,
        select,
        as_handle: ns.text("as_handle").map(OsStr::to_os_string),
        after,
        pull: pull_mode(ns),
        timeout,
        interval,
        stream,
        cursor_file,
    })
}

fn single_board_required() -> Failure {
    Failure::new(
        Code::Usage,
        "watching a thread requires a single board; specify --board ALIAS instead of --all-boards",
    )
}

fn validate_channel(channel: &str) -> Result<(), Failure> {
    if !is_valid_board_channel(channel) {
        return Err(Failure::new(
            Code::InvalidChannel,
            format!("invalid channel name {channel:?}"),
        ));
    }
    Ok(())
}

fn parse_wait_target(ns: &Namespace) -> Result<WaitTarget, Failure> {
    let raw_target = opt_text(ns, "target", "TARGET")?;
    let channel = opt_text(ns, "channel", "--channel")?;
    let thread = opt_text(ns, "thread", "--thread")?;
    let inbox = ns.flag("inbox");

    match (raw_target, channel, thread, inbox) {
        (Some(raw), None, None, false) => {
            if raw.is_empty() {
                return Err(Failure::new(Code::Validation, "TARGET must not be empty"));
            }
            Ok(WaitTarget::Auto(raw))
        }
        (None, Some(ch), None, false) => {
            validate_channel(&ch)?;
            Ok(WaitTarget::Channel(ch))
        }
        (None, None, Some(id), false) => {
            if id.is_empty() {
                return Err(Failure::new(Code::Validation, "--thread must not be empty"));
            }
            Ok(WaitTarget::Thread(id))
        }
        (None, None, None, true) => Ok(WaitTarget::Inbox),
        (None, None, None, false) => Ok(WaitTarget::All),
        _ => Err(Failure::new(
            Code::Usage,
            "specify at most one of TARGET, --channel, --thread, or --inbox",
        )),
    }
}

fn parse_after(ns: &Namespace) -> Result<Option<String>, Failure> {
    let Some(raw) = opt_text(ns, "after", "--after")? else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Err(Failure::new(Code::Validation, "--after must not be empty"));
    }
    Ok(Some(raw))
}

fn parse_cursor_file(ns: &Namespace) -> Result<Option<PathBuf>, Failure> {
    let Some(raw) = ns.text("cursor_file") else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Err(Failure::new(
            Code::Validation,
            "--cursor-file must not be empty",
        ));
    }
    Ok(Some(PathBuf::from(raw)))
}

fn parse_timeout(raw: &str) -> Result<WaitTimeout, Failure> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("inf") {
        return Ok(WaitTimeout::Infinite);
    }
    let duration = parse_duration(trimmed, "--timeout")?;
    if duration.is_zero() {
        return Err(Failure::new(
            Code::Validation,
            "--timeout must be greater than zero (use --timeout inf for no timeout)",
        ));
    }
    Ok(WaitTimeout::Finite(duration))
}

fn parse_interval(raw: &str) -> Result<Duration, Failure> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("inf") {
        return Err(Failure::new(
            Code::Validation,
            "--interval must be a finite duration greater than zero",
        ));
    }
    let duration = parse_duration(trimmed, "--interval")?;
    if duration.is_zero() {
        return Err(Failure::new(
            Code::Validation,
            "--interval must be greater than zero",
        ));
    }
    Ok(duration)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_parser_handles_units_compounds_fractions_and_rejections() {
        for (text, millis) in [
            ("0", 0),
            ("15", 15_000),
            ("250ms", 250),
            ("1.5s", 1_500),
            ("1m30s", 90_000),
            ("2h15m500ms", 8_100_500),
            ("1d", 86_400_000),
            (".5s", 500),
            ("1.s", 1_000),
            (" 5s ", 5_000),
        ] {
            for flag in ["--timeout", "--interval"] {
                assert_eq!(
                    parse_duration(text, flag).unwrap(),
                    Duration::from_millis(millis),
                    "{flag} {text}"
                );
            }
        }
        assert_eq!(
            parse_interval("0.0000000001m").unwrap(),
            Duration::from_nanos(6)
        );
        assert_eq!(parse_interval(" 1m30s ").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_timeout("inf").unwrap(), WaitTimeout::Infinite);
        assert_eq!(parse_timeout("INF").unwrap(), WaitTimeout::Infinite);

        for bad in ["", "-5s", "10x", "1m30", "abc", ".", "1.2.3s", "5 s"] {
            assert!(parse_duration(bad, "--timeout").is_err(), "{bad:?}");
        }
        assert_eq!(parse_interval("0").unwrap_err().code, Code::Validation);
        assert_eq!(parse_interval("0ms").unwrap_err().code, Code::Validation);
        assert_eq!(parse_interval("inf").unwrap_err().code, Code::Validation);
        assert_eq!(parse_timeout("0").unwrap_err().code, Code::Validation);
        assert_eq!(parse_timeout("0s").unwrap_err().code, Code::Validation);
    }
}

use std::ffi::OsStr;
use std::path::PathBuf;
use std::time::Duration;

use beadroll_core::board::is_valid_board_channel;
use beadroll_core::code::Code;

use super::args::{opt_text, parse_board_select, pull_mode};
use crate::cli::parse::Namespace;
use crate::commands::Failure;
use crate::commands::board::{BoardSelect, StreamMode, WaitArgs, WaitTarget, WaitTimeout};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const DEFAULT_INTERVAL: Duration = Duration::from_secs(15);

const NS_PER_MS: u128 = 1_000_000;
const NS_PER_SEC: u128 = 1_000_000_000;
const NS_PER_MIN: u128 = 60 * NS_PER_SEC;
const NS_PER_HOUR: u128 = 60 * NS_PER_MIN;
const NS_PER_DAY: u128 = 24 * NS_PER_HOUR;

pub(super) fn wait(ns: &Namespace) -> Result<WaitArgs, Failure> {
    let select = parse_board_select(ns)?;
    let mut target = parse_wait_target(ns)?;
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
        match target {
            WaitTarget::Thread(_) => {
                return Err(Failure::new(
                    Code::Usage,
                    "--thread cannot be used with --all-boards; specify --board ALIAS",
                ));
            }
            WaitTarget::Auto(raw) => {
                if raw.contains('/') {
                    if !is_valid_board_channel(&raw) {
                        return Err(Failure::new(
                            Code::InvalidChannel,
                            format!("invalid channel name {raw:?}"),
                        ));
                    }
                    target = WaitTarget::Channel(raw);
                } else {
                    return Err(Failure::new(
                        Code::Usage,
                        "positional TARGET without '/' cannot be used with --all-boards; pass \
                         --channel CH or --board ALIAS",
                    ));
                }
            }
            WaitTarget::All | WaitTarget::Inbox | WaitTarget::Channel(_) => {}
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
            if !is_valid_board_channel(&ch) {
                return Err(Failure::new(
                    Code::InvalidChannel,
                    format!("invalid channel name {ch:?}"),
                ));
            }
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

pub(super) fn parse_duration(raw: &str, flag: &str) -> Result<Duration, Failure> {
    let bad = || {
        Failure::new(
            Code::Validation,
            format!("invalid {flag} duration {raw:?}: expected e.g. 500ms, 15s, 30m, 1h, or 1m30s"),
        )
    };
    let bytes = raw.as_bytes();
    if bytes.is_empty() {
        return Err(bad());
    }
    let mut pos = 0usize;
    let mut total_ns: u128 = 0;
    let mut parts = 0usize;

    while pos < bytes.len() {
        let int_start = pos;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() {
            pos += 1;
        }
        let int_part = &raw[int_start..pos];
        let mut frac_part = "";
        if pos < bytes.len() && bytes[pos] == b'.' {
            pos += 1;
            let frac_start = pos;
            while pos < bytes.len() && bytes[pos].is_ascii_digit() {
                pos += 1;
            }
            frac_part = &raw[frac_start..pos];
        }
        if int_part.is_empty() && frac_part.is_empty() {
            return Err(bad());
        }

        let unit_start = pos;
        while pos < bytes.len() && bytes[pos].is_ascii_alphabetic() {
            pos += 1;
        }
        let unit = &raw[unit_start..pos];
        let unit_ns = if unit.is_empty() {
            if parts > 0 || pos < bytes.len() {
                return Err(bad());
            }
            NS_PER_SEC
        } else {
            match unit {
                "ms" => NS_PER_MS,
                "s" => NS_PER_SEC,
                "m" => NS_PER_MIN,
                "h" => NS_PER_HOUR,
                "d" => NS_PER_DAY,
                _ => return Err(bad()),
            }
        };

        let whole: u128 = if int_part.is_empty() {
            0
        } else {
            int_part.parse().map_err(|_| bad())?
        };
        let whole_ns = whole.checked_mul(unit_ns).ok_or_else(bad)?;
        let frac_ns = parse_fraction_ns(frac_part, unit_ns).ok_or_else(bad)?;
        total_ns = total_ns
            .checked_add(whole_ns)
            .and_then(|v| v.checked_add(frac_ns))
            .ok_or_else(bad)?;
        parts += 1;
    }

    let secs = u64::try_from(total_ns / NS_PER_SEC).map_err(|_| bad())?;
    let nanos = (total_ns % NS_PER_SEC) as u32;
    Ok(Duration::new(secs, nanos))
}

fn parse_fraction_ns(frac: &str, unit_ns: u128) -> Option<u128> {
    if frac.is_empty() {
        return Some(0);
    }
    let mut acc: u128 = 0;
    let mut scale: u128 = 1;
    let mut digits = 0usize;
    for b in frac.bytes() {
        if digits < 9 {
            acc = acc.checked_mul(10)?.checked_add(u128::from(b - b'0'))?;
            scale = scale.checked_mul(10)?;
            digits += 1;
        }
    }
    acc.checked_mul(unit_ns).map(|num| num / scale)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_parser_handles_units_compounds_fractions_and_rejections() {
        assert_eq!(parse_duration("0", "--timeout").unwrap(), Duration::ZERO);
        assert_eq!(
            parse_duration("15", "--interval").unwrap(),
            Duration::from_secs(15)
        );
        assert_eq!(
            parse_duration("250ms", "--interval").unwrap(),
            Duration::from_millis(250)
        );
        assert_eq!(
            parse_duration("1.5s", "--interval").unwrap(),
            Duration::from_millis(1_500)
        );
        assert_eq!(
            parse_duration("1m30s", "--timeout").unwrap(),
            Duration::from_secs(90)
        );
        assert_eq!(
            parse_duration("2h15m500ms", "--timeout").unwrap(),
            Duration::from_millis((2 * 3600 + 15 * 60) * 1000 + 500)
        );
        assert_eq!(
            parse_duration("1d", "--timeout").unwrap(),
            Duration::from_secs(86_400)
        );
        assert_eq!(parse_timeout("inf").unwrap(), WaitTimeout::Infinite);
        assert_eq!(parse_timeout("INF").unwrap(), WaitTimeout::Infinite);

        for bad in ["", "-5s", "10x", "1m30", "abc", ".", "1.2.3s", "5s "] {
            assert!(parse_duration(bad, "--timeout").is_err(), "{bad:?}");
        }
        assert_eq!(parse_interval("0").unwrap_err().code, Code::Validation);
        assert_eq!(parse_interval("0ms").unwrap_err().code, Code::Validation);
        assert_eq!(parse_interval("inf").unwrap_err().code, Code::Validation);
        assert_eq!(parse_timeout("0").unwrap_err().code, Code::Validation);
        assert_eq!(parse_timeout("0s").unwrap_err().code, Code::Validation);
    }
}

use std::time::Duration;

use beadroll_core::code::Code;

use crate::commands::Failure;

const SECOND: u128 = 1_000_000_000;
const MINUTE: u128 = 60 * SECOND;
const HOUR: u128 = 60 * MINUTE;
const DAY: u128 = 24 * HOUR;

pub(super) fn parse_hook(raw: &str) -> Result<Duration, Failure> {
    let duration = parse(raw, "--timeout")?;
    if duration.is_zero() || duration > Duration::from_hours(24) {
        return Err(Failure::new(
            Code::Validation,
            format!("--timeout {raw:?} must be greater than 0 and at most 24h"),
        ));
    }
    Ok(duration)
}

fn take_while<'a>(rest: &mut &'a str, predicate: fn(&u8) -> bool) -> &'a str {
    let count = rest.as_bytes().iter().take_while(|b| predicate(b)).count();
    let (prefix, tail) = rest.split_at(count);
    *rest = tail;
    prefix
}

pub(super) fn parse(raw: &str, flag: &str) -> Result<Duration, Failure> {
    let invalid = || {
        Failure::new(
            Code::Validation,
            format!("invalid {flag} duration {raw:?}: expected e.g. 500ms, 15s, 30m, 1h, or 1m30s"),
        )
    };
    let overflow = || Failure::new(Code::Validation, format!("{flag} {raw:?} is out of range"));
    let raw = raw.trim();
    let mut rest = raw;
    let mut total = 0u128;
    loop {
        let first = rest.len() == raw.len();
        let whole = take_while(&mut rest, u8::is_ascii_digit);
        let fraction = if let Some(after_dot) = rest.strip_prefix('.') {
            rest = after_dot;
            take_while(&mut rest, u8::is_ascii_digit)
        } else {
            ""
        };
        if whole.is_empty() && fraction.is_empty() {
            return Err(invalid());
        }
        let unit = take_while(&mut rest, u8::is_ascii_alphabetic);
        let scale = match unit {
            "" if first && rest.is_empty() => SECOND,
            "ms" => SECOND / 1000,
            "s" => SECOND,
            "m" => MINUTE,
            "h" => HOUR,
            "d" => DAY,
            _ => return Err(invalid()),
        };
        if !whole.is_empty() {
            let number: u128 = whole.parse().map_err(|_| overflow())?;
            total = total
                .checked_add(number.checked_mul(scale).ok_or_else(overflow)?)
                .ok_or_else(overflow)?;
        }
        // Work from the least significant digit to keep fractional nanoseconds
        // until they can no longer contribute, even for long decimal strings.
        let nanos = fraction.bytes().rev().fold(0, |tail, digit| {
            (u128::from(digit - b'0') * scale + tail) / 10
        });
        total = total.checked_add(nanos).ok_or_else(overflow)?;
        if rest.is_empty() {
            break;
        }
    }

    let secs = u64::try_from(total / SECOND).map_err(|_| overflow())?;
    Ok(Duration::new(secs, (total % SECOND) as u32))
}

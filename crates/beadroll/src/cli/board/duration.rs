use std::time::Duration;

use beadroll_core::code::Code;

use crate::commands::Failure;

const SECOND: u128 = 1_000_000_000;
const MINUTE: u128 = 60 * SECOND;
const HOUR: u128 = 60 * MINUTE;
const DAY: u128 = 24 * HOUR;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Syntax {
    Hook,
    Wait,
}

pub(super) fn parse_hook(raw: &str) -> Result<Duration, Failure> {
    parse(raw, "--timeout", Syntax::Hook)
}

pub(super) fn parse_wait(raw: &str, flag: &str) -> Result<Duration, Failure> {
    parse(raw, flag, Syntax::Wait)
}

fn take_while<'a>(rest: &mut &'a str, predicate: fn(&u8) -> bool) -> &'a str {
    let count = rest.as_bytes().iter().take_while(|b| predicate(b)).count();
    let (prefix, tail) = rest.split_at(count);
    *rest = tail;
    prefix
}

fn parse(raw: &str, flag: &str, syntax: Syntax) -> Result<Duration, Failure> {
    let invalid = || match syntax {
        Syntax::Hook => Failure::new(
            Code::Usage,
            format!("invalid {flag} {raw:?}: expected a positive duration such as 8s or 500ms"),
        ),
        Syntax::Wait => Failure::new(
            Code::Validation,
            format!("invalid {flag} duration {raw:?}: expected e.g. 500ms, 15s, 30m, 1h, or 1m30s"),
        ),
    };
    let overflow = || match syntax {
        Syntax::Hook => Failure::new(Code::Usage, format!("{flag} {raw:?} is out of range")),
        Syntax::Wait => invalid(),
    };

    let mut rest = raw;
    let mut total = 0u128;
    loop {
        let first = rest.len() == raw.len();
        let whole = take_while(&mut rest, u8::is_ascii_digit);
        let fraction = if let Some(after_dot) = rest.strip_prefix('.') {
            rest = after_dot;
            let digits = take_while(&mut rest, u8::is_ascii_digit);
            if syntax == Syntax::Hook && digits.is_empty() {
                return Err(invalid());
            }
            digits
        } else {
            ""
        };
        if whole.is_empty() && (fraction.is_empty() || syntax == Syntax::Hook) {
            return Err(invalid());
        }
        let unit = take_while(&mut rest, u8::is_ascii_alphabetic);
        let mut scale = match unit {
            "" if first && rest.is_empty() => SECOND,
            "ms" => SECOND / 1000,
            "s" => SECOND,
            "m" => MINUTE,
            "h" => HOUR,
            "d" if syntax == Syntax::Wait => DAY,
            _ => return Err(invalid()),
        };
        if syntax == Syntax::Hook && !rest.is_empty() {
            return Err(invalid());
        }
        if !whole.is_empty() {
            let number: u128 = whole.parse().map_err(|_| overflow())?;
            total = total
                .checked_add(number.checked_mul(scale).ok_or_else(overflow)?)
                .ok_or_else(overflow)?;
        }
        // Wait truncates after nine digits. Hook uses every whole-nanosecond place.
        for (index, digit) in fraction.bytes().enumerate() {
            scale /= 10;
            if scale == 0 || (syntax == Syntax::Wait && index == 9) {
                break;
            }
            total = total
                .checked_add(u128::from(digit - b'0') * scale)
                .ok_or_else(overflow)?;
        }
        if rest.is_empty() {
            break;
        }
    }

    if syntax == Syntax::Hook && !(1..=DAY).contains(&total) {
        return Err(Failure::new(
            Code::Usage,
            format!("{flag} {raw:?} must be greater than 0 and at most 24h"),
        ));
    }
    let secs = u64::try_from(total / SECOND).map_err(|_| overflow())?;
    Ok(Duration::new(secs, (total % SECOND) as u32))
}

pub const MAX_MILLIS: u64 = 4_102_444_800_000;

pub fn event_time(millis: u64) -> String {
    let millis = millis.min(MAX_MILLIS);
    let (seconds, fraction) = (millis / 1000, millis % 1000);
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    let date = civil(days);
    let mut out = String::with_capacity(24);
    let parts = [
        TimePart {
            value: date.year,
            width: 4,
            after: '-',
        },
        TimePart {
            value: date.month,
            width: 2,
            after: '-',
        },
        TimePart {
            value: date.day,
            width: 2,
            after: 'T',
        },
        TimePart {
            value: rest / 3600,
            width: 2,
            after: ':',
        },
        TimePart {
            value: rest % 3600 / 60,
            width: 2,
            after: ':',
        },
        TimePart {
            value: rest % 60,
            width: 2,
            after: '.',
        },
        TimePart {
            value: fraction,
            width: 3,
            after: 'Z',
        },
    ];
    for part in parts {
        padded(&mut out, part.value, part.width);
        out.push(part.after);
    }
    out
}

fn padded(out: &mut String, value: u64, width: usize) {
    let mut digits = [0u8; 20];
    let (mut rest, mut count) = (value, 0);
    for slot in &mut digits {
        *slot = b'0' + (rest % 10) as u8;
        rest /= 10;
        count += 1;
        if rest == 0 {
            break;
        }
    }
    for _ in count..width {
        out.push('0');
    }
    for digit in digits.iter().take(count).rev() {
        out.push(char::from(*digit));
    }
}

pub fn utc_stamp(seconds: u64) -> String {
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    let CivilDate { year, month, day } = civil(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

pub fn utc_stamp_signed(seconds: i64) -> String {
    let days = i128::from(seconds).div_euclid(86_400);
    let rest = i128::from(seconds).rem_euclid(86_400);
    let (year, month, day) = civil_signed(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

#[derive(Clone, Copy)]
struct TimePart {
    value: u64,
    width: usize,
    after: char,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CivilDate {
    year: u64,
    month: u64,
    day: u64,
}

fn civil(days: u64) -> CivilDate {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    CivilDate {
        year: yoe + era * 400 + u64::from(month <= 2),
        month,
        day,
    }
}

fn civil_signed(days: i128) -> (i128, i128, i128) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i128::from(month <= 2), month, day)
}

pub fn parse_timestamp_nanos(raw: &str) -> Option<i128> {
    let bytes = raw.as_bytes();
    if bytes.len() < 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year = parse_digits(&bytes[0..4])?;
    let month = parse_digits(&bytes[5..7])?;
    let day = parse_digits(&bytes[8..10])?;
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }
    let days = days_from_civil(year as i64, month as u32, day as u32);
    let rest = &bytes[10..];
    if rest.is_empty() {
        return Some(i128::from(days) * 86_400 * 1_000_000_000);
    }
    if !matches!(rest[0], b'T' | b't' | b' ') {
        return None;
    }
    let (secs_of_day, nanos, offset_secs) = parse_time_of_day(&rest[1..])?;
    let total_secs = i128::from(days) * 86_400 + i128::from(secs_of_day) - i128::from(offset_secs);
    Some(total_secs * 1_000_000_000 + i128::from(nanos))
}

fn parse_time_of_day(bytes: &[u8]) -> Option<(i64, i64, i64)> {
    if bytes.len() < 5 || bytes[2] != b':' {
        return None;
    }
    let hour = parse_digits(&bytes[0..2])?;
    let minute = parse_digits(&bytes[3..5])?;
    if hour > 23 || minute > 59 {
        return None;
    }
    let mut rest = &bytes[5..];
    let (second, nanos) = if rest.starts_with(b":") {
        if rest.len() < 3 {
            return None;
        }
        let sec = parse_digits(&rest[1..3])?;
        if sec > 59 {
            return None;
        }
        rest = &rest[3..];
        let (frac, after) = parse_fraction_nanos(rest)?;
        rest = after;
        (sec, frac)
    } else {
        (0, 0)
    };
    let offset = parse_tz_offset_secs(rest)?;
    let secs = (hour * 3600 + minute * 60 + second) as i64;
    Some((secs, nanos, offset))
}

fn parse_fraction_nanos(bytes: &[u8]) -> Option<(i64, &[u8])> {
    let Some(rest) = bytes.strip_prefix(b".") else {
        return Some((0, bytes));
    };
    let count = rest.iter().take_while(|b| b.is_ascii_digit()).count();
    if count == 0 {
        return None;
    }
    let mut nanos = 0i64;
    let mut scale = 100_000_000i64;
    for &b in &rest[..count] {
        if scale > 0 {
            nanos += i64::from(b - b'0') * scale;
            scale /= 10;
        }
    }
    Some((nanos, &rest[count..]))
}

fn parse_tz_offset_secs(bytes: &[u8]) -> Option<i64> {
    match bytes {
        [] | b"Z" | b"z" => Some(0),
        [sign @ (b'+' | b'-'), rest @ ..] => {
            let (hh, mm) = match rest {
                [h0, h1, b':', m0, m1] | [h0, h1, m0, m1] => {
                    (parse_digits(&[*h0, *h1])?, parse_digits(&[*m0, *m1])?)
                }
                _ => return None,
            };
            if hh > 23 || mm > 59 {
                return None;
            }
            let secs = (hh * 3600 + mm * 60) as i64;
            Some(if *sign == b'+' { secs } else { -secs })
        }
        _ => None,
    }
}

fn parse_digits(bytes: &[u8]) -> Option<u64> {
    let mut value = 0u64;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        value = value * 10 + u64::from(b - b'0');
    }
    Some(value)
}

fn days_in_month(year: u64, month: u64) -> u64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamps_are_seconds_in_utc() {
        assert_eq!(utc_stamp(1_760_047_200), "2025-10-09T22:00:00Z");
        assert_eq!(utc_stamp(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc_stamp(4_102_444_801), "2100-01-01T00:00:01Z");
        assert_eq!(utc_stamp_signed(1_760_047_200), "2025-10-09T22:00:00Z");
        assert_eq!(utc_stamp_signed(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc_stamp_signed(-1), "1969-12-31T23:59:59Z");
        assert_eq!(utc_stamp_signed(-86_400), "1969-12-31T00:00:00Z");
        assert_eq!(utc_stamp_signed(-86_401), "1969-12-30T23:59:59Z");
        assert_eq!(utc_stamp_signed(-62_167_219_200), "0000-01-01T00:00:00Z");
        assert_eq!(utc_stamp_signed(-62_167_219_201), "-001-12-31T23:59:59Z");
        assert_eq!(utc_stamp_signed(i64::MIN), "-292277022657-01-27T08:29:52Z");
        assert_eq!(utc_stamp_signed(i64::MAX), "292277026596-12-04T15:30:07Z");
        assert_eq!(utc_stamp(u64::MAX), "584554051223-11-09T07:00:15Z");
    }

    #[test]
    fn times_use_utc_with_milliseconds() {
        assert_eq!(event_time(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(event_time(951_782_400_007), "2000-02-29T00:00:00.007Z");
        assert_eq!(event_time(1_791_558_245_123), "2026-10-09T15:04:05.123Z");
        assert_eq!(event_time(MAX_MILLIS - 1), "2099-12-31T23:59:59.999Z");
        assert_eq!(event_time(MAX_MILLIS), "2100-01-01T00:00:00.000Z");
        assert_eq!(event_time(u64::MAX >> 16), "2100-01-01T00:00:00.000Z");
    }

    #[test]
    fn times_print_as_format_would() {
        let formatted = |millis: u64| {
            let millis = millis.min(MAX_MILLIS);
            let (seconds, fraction) = (millis / 1000, millis % 1000);
            let (days, rest) = (seconds / 86_400, seconds % 86_400);
            let CivilDate { year, month, day } = civil(days);
            format!(
                "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{fraction:03}Z",
                rest / 3600,
                rest % 3600 / 60,
                rest % 60
            )
        };
        let mut millis = 0u64;
        while millis < MAX_MILLIS + 10_000 {
            assert_eq!(event_time(millis), formatted(millis), "{millis}");
            millis = millis * 3 / 2 + 7_919;
        }
        for millis in [
            1,
            9,
            10,
            99,
            100,
            999,
            1000,
            59_999,
            86_399_999,
            MAX_MILLIS - 1,
            u64::MAX,
        ] {
            assert_eq!(event_time(millis), formatted(millis), "{millis}");
        }
        let mut padded_text = String::new();
        padded(&mut padded_text, 12_345, 3);
        padded(&mut padded_text, 7, 3);
        padded(&mut padded_text, 0, 0);
        assert_eq!(padded_text, "123450070");
    }

    #[test]
    fn timestamps_parse_utc_subseconds_and_offsets() {
        let base = parse_timestamp_nanos("2026-10-09T12:00:00Z").unwrap();
        let half = parse_timestamp_nanos("2026-10-09T12:00:00.500Z").unwrap();
        assert!(half > base);
        assert_eq!(half - base, 500_000_000);
        assert_eq!(parse_timestamp_nanos("2026-10-09T12:00:00.5Z"), Some(half));
        assert_eq!(
            parse_timestamp_nanos("2026-10-09T14:00:00+02:00"),
            Some(base)
        );
        assert_eq!(
            parse_timestamp_nanos("2026-10-09T10:00:00-0200"),
            Some(base)
        );
        assert_eq!(parse_timestamp_nanos("2026-10-09T12:00"), Some(base));
        assert_eq!(parse_timestamp_nanos("1970-01-01"), Some(0));
        assert_eq!(
            parse_timestamp_nanos("2000-02-29T00:00:00.007Z"),
            Some(951_782_400_007i128 * 1_000_000)
        );
        assert_eq!(
            parse_timestamp_nanos("1969-12-31T23:59:59Z"),
            Some(-1_000_000_000)
        );
    }

    #[test]
    fn timestamps_reject_malformed_dates_and_times() {
        for bad in [
            "",
            "not-a-time",
            "2026-13-01",
            "2026-02-29",
            "2026-04-31T00:00:00Z",
            "2026-10-09T24:00:00Z",
            "2026-10-09T12:60:00Z",
            "2026-10-09T12:00:60Z",
            "2026-10-09T12:00:00.Z",
            "2026-10-09T12:00:00+25:00",
            "2026-10-09T12:00:00+02:60",
            "2026-10-09T12:00:00Zextra",
            "2026-10-09_12:00:00Z",
        ] {
            assert_eq!(parse_timestamp_nanos(bad), None, "{bad}");
        }
    }
}

//! `Date.parse` and `Date.UTC` as far as the usage ledger, its traces and the limit clock need them.
//!
//! V8 reads a time in two passes: the ECMAScript date-time format first, and a legacy parser of its
//! own for anything that format refuses. Only the first pass is ported. A text it takes is read
//! exactly (a fraction past the millisecond is cut, `24:00` is the next midnight, a date alone is
//! UTC). A text it does not take is [`Parsed::Unknown`]: the legacy parser reads some of those
//! (`2026-02-30` rolls over to March, `Nov 3 2026` is a date) and refuses others, and which is
//! which is not ported, so the caller says so instead of guessing. Two texts of the format are
//! [`Parsed::Unknown`] too: a date and time with no offset (V8 reads it in the place's own zone)
//! and a year written with six digits.

use serde_json::Value;

/// What `Date.parse(text)` gives.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Parsed {
    /// A moment, in milliseconds since 1970 UTC.
    Ms(f64),
    /// `NaN`.
    Invalid,
    /// A text only V8's legacy parser reads, or reads in the local zone: not ported.
    Unknown,
}

impl Parsed {
    /// The moment, when there is one.
    pub fn ms(self) -> Option<f64> {
        match self {
            Parsed::Ms(ms) => Some(ms),
            _ => None,
        }
    }
}

/// The day number of a civil date (Howard Hinnant's `days_from_civil`).
pub fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The civil date of a day number (Howard Hinnant's `civil_from_days`): year, month, day.
pub fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

fn leap(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

pub fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 if leap(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

const DAY_MS: i64 = 86_400_000;

/// `Date.UTC(year, month0, day, hours, minutes, seconds, ms)` for whole arguments: a month past
/// December or a day past the month's end rolls over, and a year from 0 to 99 is one of the
/// 1900s, as they are in JavaScript.
pub fn utc(
    year: i64,
    month0: i64,
    day: i64,
    hours: i64,
    minutes: i64,
    seconds: i64,
    ms: i64,
) -> i64 {
    let year = if (0..=99).contains(&year) {
        year + 1900
    } else {
        year
    };
    let year = year + month0.div_euclid(12);
    let month = month0.rem_euclid(12) + 1;
    let days = days_from_civil(year, month, 1) + day - 1;
    days * DAY_MS + ((hours * 60 + minutes) * 60 + seconds) * 1000 + ms
}

fn digits(bytes: &[u8]) -> Option<i64> {
    (!bytes.is_empty() && bytes.iter().all(u8::is_ascii_digit)).then(|| {
        bytes
            .iter()
            .fold(0i64, |n, digit| n * 10 + i64::from(digit - b'0'))
    })
}

/// `Date.parse(text)`.
pub fn parse(text: &str) -> Parsed {
    let bytes = text.as_bytes();
    // YYYY, YYYY-MM or YYYY-MM-DD.
    if bytes.len() < 4 {
        return Parsed::Unknown;
    }
    let Some(year) = digits(&bytes[..4]) else {
        return Parsed::Unknown;
    };
    let mut at = 4;
    let mut month = 1;
    let mut day = 1;
    let mut full_date = false;
    if bytes.get(at) == Some(&b'-') {
        let Some(m) = bytes.get(at + 1..at + 3).and_then(digits) else {
            return Parsed::Unknown;
        };
        month = m;
        at += 3;
        if bytes.get(at) == Some(&b'-') {
            let Some(d) = bytes.get(at + 1..at + 3).and_then(digits) else {
                return Parsed::Unknown;
            };
            day = d;
            at += 3;
            full_date = true;
        }
    }
    if !(1..=12).contains(&month) {
        // `2026-13-01`: V8 says NaN, but the legacy pass is not followed here.
        return Parsed::Unknown;
    }
    if day < 1 || day > days_in_month(year, month) {
        return Parsed::Unknown;
    }
    let date_ms = days_from_civil(year, month, day) * DAY_MS;
    if at == bytes.len() {
        return Parsed::Ms(date_ms as f64);
    }
    // THH:mm[:ss[.fraction]] and Z or ±HH:mm, after a whole date only.
    if !full_date || bytes[at] != b'T' {
        return Parsed::Unknown;
    }
    at += 1;
    let (Some(hours), Some(b':'), Some(minutes)) = (
        bytes.get(at..at + 2).and_then(digits),
        bytes.get(at + 2).copied(),
        bytes.get(at + 3..at + 5).and_then(digits),
    ) else {
        return Parsed::Unknown;
    };
    at += 5;
    let mut seconds = 0;
    let mut millis = 0;
    if bytes.get(at) == Some(&b':') {
        let Some(s) = bytes.get(at + 1..at + 3).and_then(digits) else {
            return Parsed::Unknown;
        };
        seconds = s;
        at += 3;
        if bytes.get(at) == Some(&b'.') {
            let start = at + 1;
            let mut end = start;
            while bytes.get(end).is_some_and(u8::is_ascii_digit) {
                end += 1;
            }
            if end == start {
                return Parsed::Unknown;
            }
            let mut scale = 100;
            for digit in &bytes[start..end.min(start + 3)] {
                millis += i64::from(digit - b'0') * scale;
                scale /= 10;
            }
            at = end;
        }
    }
    let offset_minutes = match &bytes[at..] {
        b"Z" => 0,
        [sign @ (b'+' | b'-'), h1, h2, b':', m1, m2] => {
            let (Some(h), Some(m)) = (digits(&[*h1, *h2]), digits(&[*m1, *m2])) else {
                return Parsed::Unknown;
            };
            if h > 23 || m > 59 {
                return Parsed::Unknown;
            }
            let minutes = h * 60 + m;
            if *sign == b'-' { -minutes } else { minutes }
        }
        // No offset: V8 reads the place's own zone. Anything else: the legacy pass.
        _ => return Parsed::Unknown,
    };
    if hours > 24
        || minutes > 59
        || seconds > 59
        || (hours == 24 && (minutes > 0 || seconds > 0 || millis > 0))
    {
        return Parsed::Invalid;
    }
    let ms = date_ms + ((hours * 60 + minutes - offset_minutes) * 60 + seconds) * 1000 + millis;
    if (ms as f64).abs() > 8.64e15 {
        return Parsed::Invalid;
    }
    Parsed::Ms(ms as f64)
}

/// `Date.parse(value)` for a value read from JSON: a string as [`parse`] reads it. Anything else is
/// first turned into text (`"null"`, `"[object Object]"`, a number's digits), which only the legacy
/// pass reads.
pub fn parse_value(value: Option<&Value>) -> Parsed {
    match value {
        Some(Value::String(text)) => parse(text),
        _ => Parsed::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_date_time_format_is_read_as_v8_reads_it() {
        // Recorded from Node 24 (V8 13.6) with TZ=UTC.
        for (text, expected) in [
            ("2026-11-03T10:00:00.000Z", Parsed::Ms(1_793_700_000_000.0)),
            ("2026-11-03", Parsed::Ms(1_793_664_000_000.0)),
            ("2026-11", Parsed::Ms(1_793_491_200_000.0)),
            ("2026", Parsed::Ms(1_767_225_600_000.0)),
            ("2026-02-29T00:00:00Z", Parsed::Unknown),
            ("2028-02-29T00:00:00Z", Parsed::Ms(1_835_395_200_000.0)),
            ("2026-11-03T24:00:00Z", Parsed::Ms(1_793_750_400_000.0)),
            ("2026-11-03T24:00:01Z", Parsed::Invalid),
            ("2026-11-03T10:00Z", Parsed::Ms(1_793_700_000_000.0)),
            (
                "2026-11-03T10:00:00.123456Z",
                Parsed::Ms(1_793_700_000_123.0),
            ),
            ("2026-11-03T10:00:00.1Z", Parsed::Ms(1_793_700_000_100.0)),
            ("2026-11-03T10:00:00+09:00", Parsed::Ms(1_793_667_600_000.0)),
            ("2026-11-03T10:00:60Z", Parsed::Invalid),
            ("2026-11-03T25:00:00Z", Parsed::Invalid),
            ("2026-11-03T10:00:00", Parsed::Unknown),
            ("2026-02-30", Parsed::Unknown),
            ("garbage", Parsed::Unknown),
            ("", Parsed::Unknown),
            ("2026-11-03T10:00:00.Z", Parsed::Unknown),
        ] {
            assert_eq!(parse(text), expected, "{text}");
        }
        // Recorded from Node 24: `Date.UTC(2026, 11, 1)` and `new Date(20425 * 86400000)`.
        assert_eq!(utc(2026, 11, 1, 0, 0, 0, 0), 1_796_083_200_000);
        // `Date.UTC(26, 0, 1)` is 1926.
        assert_eq!(utc(26, 0, 1, 0, 0, 0, 0), -1_388_534_400_000);
        assert_eq!(civil_from_days(20_425), (2025, 12, 3));
    }
}

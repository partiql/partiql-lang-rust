//! The string forms the item methods read: SQL `<signed numeric literal>`s and the datetime strings of
//! `.date()`, `.time()` and `.timestamp()`, ports of the patterns in PLK's `JsonPathMethods.kt:188` and `:366-411`.
//!
//! PLK matches them with `java.util.regex`. These are hand-written scanners that accept exactly the same strings,
//! in one pass with no recursion, so a string of 5,000,000 characters is safe. `[0-9]` is ASCII only, as in Java
//! without `UNICODE_CHARACTER_CLASS`, and `(?i)` folds ASCII letters only, as Java's `CASE_INSENSITIVE` does
//! without `UNICODE_CASE`.

// The scanners index only with `get`, and their sums are of digit values and counts far below `i64::MAX`.
#![allow(clippy::arithmetic_side_effects)]

use partiql_json_item::{JsonDate, JsonTime};

/// The years of an `<unquoted date string>` that `.date()` accepts (`JsonPathMethods.kt:379`).
const MIN_DATE_YEAR: i64 = 1;
const MAX_DATE_YEAR: i64 = 9999;

/// The largest offset `ZoneOffset.ofHoursMinutes` accepts, in hours.
const MAX_OFFSET_HOURS: i64 = 18;

/// Whether `s` matches `[+-]?([0-9]+(\.[0-9]*)?|\.[0-9]+)([eE][+-]?[0-9]+)?` as a whole.
pub(crate) fn is_signed_numeric_literal(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    if matches!(b.first(), Some(b'+' | b'-')) {
        i = 1;
    }
    let int = digits(b, i);
    i += int;
    if b.get(i) == Some(&b'.') {
        i += 1;
        let frac = digits(b, i);
        i += frac;
        if int == 0 && frac == 0 {
            return false;
        }
    } else if int == 0 {
        return false;
    }
    if matches!(b.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(b.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        let exp = digits(b, i);
        if exp == 0 {
            return false;
        }
        i += exp;
    }
    i == b.len()
}

/// The number of ASCII digits in `b` from `at`.
fn digits(b: &[u8], at: usize) -> usize {
    b.get(at..)
        .map_or(0, |r| r.iter().take_while(|c| c.is_ascii_digit()).count())
}

/// `unquote`: the string trimmed of spaces, or, when it is a datetime literal such as `DATE '2024-01-31'`, the text
/// between its quotes, trimmed (`JsonPathMethods.kt:360-368`). `keyword` is `DATE`, `TIME` or `TIMESTAMP`. The
/// literal's pattern is `(?i)KEYWORD *'(.*)'`, and `.` matches no line terminator.
pub(crate) fn unquote<'a>(s: &'a str, keyword: &str) -> &'a str {
    let t = s.trim_matches(' ');
    let n = keyword.len();
    let starts = t
        .as_bytes()
        .get(..n)
        .is_some_and(|head| head.eq_ignore_ascii_case(keyword.as_bytes()));
    if !starts {
        return t;
    }
    // The keyword is ASCII, so byte `n` is a character boundary.
    let rest = t.get(n..).unwrap_or("").trim_start_matches(' ');
    let inner = rest
        .strip_prefix('\'')
        .and_then(|r| r.strip_suffix('\''))
        .filter(|i| !i.contains(['\n', '\r', '\u{85}', '\u{2028}', '\u{2029}']));
    match inner {
        Some(i) => i.trim_matches(' '),
        None => t,
    }
}

/// An unsigned run of ASCII digits as a Kotlin `toInt` reads it: `None` when it is empty or past `i32::MAX`.
fn int(s: &str) -> Option<i64> {
    if s.is_empty() || !s.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    s.parse::<i32>().ok().map(i64::from)
}

/// Whether `day` exists in `month` of `year`, in the proleptic Gregorian calendar, as `LocalDate.of` checks.
fn is_date(year: i64, month: i64, day: i64) -> bool {
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    (1..=days).contains(&day)
}

/// An `<unquoted date string>`: `([0-9]+)-([0-9]+)-([0-9]+)`, with years from 1 to 9999
/// (`JsonPathMethods.kt:374-383`). `None` for any other string, or a date that doesn't exist.
pub(crate) fn parse_date(s: &str) -> Option<JsonDate> {
    let mut parts = s.split('-');
    let (y, m, d) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let (y, m, d) = (int(y)?, int(m)?, int(d)?);
    if !(MIN_DATE_YEAR..=MAX_DATE_YEAR).contains(&y) || !is_date(y, m, d) {
        return None;
    }
    Some(JsonDate {
        year: i16::try_from(y).ok()?,
        month: u8::try_from(m).ok()?,
        day: u8::try_from(d).ok()?,
    })
}

/// An `<unquoted time string>` and its offset in minutes, if it has one:
/// `([0-9]+):([0-9]+):([0-9]+)(?:\.([0-9]*))?(?:([+-])([0-9]+):([0-9]+))?` (`JsonPathMethods.kt:386-402`).
///
/// The fields are checked as `LocalTime.of` and `ZoneOffset.ofHoursMinutes` check them: hours 0 to 23, minutes and
/// seconds 0 to 59, and an offset of at most 18:00. Fractional digits past the ninth are dropped.
pub(crate) fn parse_time(s: &str) -> Option<(JsonTime, Option<i16>)> {
    let b = s.as_bytes();
    let field = |at: usize| -> Option<(i64, usize)> {
        let n = digits(b, at);
        Some((int(s.get(at..at + n)?)?, at + n))
    };
    let (h, i) = field(0)?;
    let i = expect(b, i, b':')?;
    let (m, i) = field(i)?;
    let i = expect(b, i, b':')?;
    let (sec, mut i) = field(i)?;
    let mut nanos = 0i64;
    if b.get(i) == Some(&b'.') {
        i += 1;
        let n = digits(b, i);
        // The first nine digits, padded with zeros: `(g4 + "000000000").substring(0, 9)`.
        let frac = s.get(i..i + n.min(9))?;
        nanos = frac
            .bytes()
            .fold(0, |acc, c| acc * 10 + i64::from(c - b'0'));
        nanos *= 10i64.pow(u32::try_from(9 - n.min(9)).ok()?);
        i += n;
    }
    let mut offset = None;
    if let Some(&sign) = b.get(i).filter(|c| matches!(c, b'+' | b'-')) {
        let (oh, j) = field(i + 1)?;
        let j = expect(b, j, b':')?;
        let (om, j) = field(j)?;
        i = j;
        // `ofHoursMinutes(sign * h, sign * m)`: hours to 18, minutes to 59, and no minutes at 18 hours.
        if oh > MAX_OFFSET_HOURS || om > 59 || (oh == MAX_OFFSET_HOURS && om != 0) {
            return None;
        }
        let minutes = oh * 60 + om;
        offset = Some(i16::try_from(if sign == b'-' { -minutes } else { minutes }).ok()?);
    }
    if i != b.len() || h > 23 || m > 59 || sec > 59 {
        return None;
    }
    Some((
        JsonTime {
            hour: u8::try_from(h).ok()?,
            minute: u8::try_from(m).ok()?,
            second: u8::try_from(sec).ok()?,
            nanosecond: u32::try_from(nanos).ok()?,
        },
        offset,
    ))
}

fn expect(b: &[u8], at: usize, c: u8) -> Option<usize> {
    (b.get(at) == Some(&c)).then_some(at + 1)
}

/// An `<unquoted timestamp string>`: a date, the first space, and a time (`JsonPathMethods.kt:405-411`).
pub(crate) fn parse_timestamp(s: &str) -> Option<(JsonDate, JsonTime, Option<i16>)> {
    let (date, time) = s.split_once(' ')?;
    let date = parse_date(date)?;
    let (time, offset) = parse_time(time)?;
    Some((date, time, offset))
}

/// The nanoseconds cut to `precision` fractional digits, which truncates (IA002, `JsonPathMethods.kt:418-422`).
pub(crate) fn truncate_nanos(nanos: u32, precision: u8) -> u32 {
    let unit = 10u32.pow(u32::from(9u8.saturating_sub(precision.min(9))));
    nanos / unit * unit
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_literals() {
        for s in [
            "1", "+1", "-1", "1.", ".5", "-.5", "1.5e3", "1E-3", "5.e3", ".5e+3", "007",
        ] {
            assert!(is_signed_numeric_literal(s), "{s}");
        }
        for s in [
            "", "+", ".", "-.", "1e", "1e+", "e1", "1.5.5", "1 2", "0x10", "1_000", "NaN",
            "Infinity", "\u{0661}", "1e1_0",
        ] {
            assert!(!is_signed_numeric_literal(s), "{s}");
        }
    }

    #[test]
    fn literals_lose_their_key_word_and_quotes() {
        assert_eq!(unquote(" DATE '2024-01-31' ", "DATE"), "2024-01-31");
        assert_eq!(unquote("date'2024-01-31'", "DATE"), "2024-01-31");
        assert_eq!(unquote("DATE ' x '", "DATE"), "x");
        assert_eq!(unquote("DATE '2024\n'", "DATE"), "DATE '2024\n'");
        assert_eq!(unquote("DATE '", "DATE"), "DATE '");
        assert_eq!(unquote("TIMESTAMP '1'", "TIME"), "TIMESTAMP '1'");
        assert_eq!(unquote("DATÉ '1'", "DATE"), "DATÉ '1'");
    }

    #[test]
    fn dates_are_checked_as_local_date_checks_them() {
        assert_eq!(
            parse_date("2024-2-29"),
            Some(JsonDate {
                year: 2024,
                month: 2,
                day: 29
            })
        );
        assert!(parse_date("0002024-01-01").is_some());
        for s in [
            "2023-02-29",
            "1900-02-29",
            "0000-01-01",
            "10000-01-01",
            "2024-00-01",
            "2024-04-31",
            "2024-01-01-",
            "-2024-01-01",
            "99999999999-01-01",
            "2024-1",
        ] {
            assert_eq!(parse_date(s), None, "{s}");
        }
        assert!(parse_date("2000-02-29").is_some());
        assert!(parse_date("9999-12-31").is_some());
    }

    #[test]
    fn times_are_checked_as_local_time_and_zone_offset_check_them() {
        let (t, o) = parse_time("23:59:59.1234567891").unwrap();
        assert_eq!(
            (t.hour, t.minute, t.second, t.nanosecond, o),
            (23, 59, 59, 123_456_789, None)
        );
        assert_eq!(parse_time("1:2:3.").unwrap().0.nanosecond, 0);
        assert_eq!(parse_time("00:00:00+18:00").unwrap().1, Some(1080));
        assert_eq!(parse_time("00:00:00-05:30").unwrap().1, Some(-330));
        assert_eq!(parse_time("00:00:00-00:00").unwrap().1, Some(0));
        for s in [
            "24:00:00",
            "00:60:00",
            "00:00:60",
            "00:00:00+18:01",
            "00:00:00+19:00",
            "00:00:00+01:60",
            "00:00",
            "00:00:00Z",
            "00:00:00+1",
            "00:00:00.+01:00:00",
            "99999999999:00:00",
            " 00:00:00",
        ] {
            assert_eq!(parse_time(s), None, "{s}");
        }
        assert!(parse_timestamp("2024-01-31 10:20:30").is_some());
        assert!(parse_timestamp("2024-01-31  10:20:30").is_none());
        assert!(parse_timestamp("2024-01-31T10:20:30").is_none());
    }

    #[test]
    fn fractions_truncate() {
        assert_eq!(truncate_nanos(999_999_999, 0), 0);
        assert_eq!(truncate_nanos(999_999_999, 2), 990_000_000);
        assert_eq!(truncate_nanos(123_456_789, 9), 123_456_789);
    }
}

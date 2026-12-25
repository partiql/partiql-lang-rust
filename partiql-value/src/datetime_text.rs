//! Datetimes read from text.

use crate::DateTime;
use std::num::NonZeroU8;

/// What reads the text of a datetime (EXPERIMENTAL).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TextForm {
    /// A typed literal, such as `TIMESTAMP '2020-01-02 03:04:05+01:00'`.
    Literal,
    /// A cast from text. It also accepts what ISO 8601 and a cast to text write: a `T` between
    /// the date and the time, and `Z` for `+00:00`.
    Cast,
}

impl DateTime {
    /// The DATE that `text`, `YYYY-MM-DD`, is (EXPERIMENTAL). The years are 0 to 9999.
    #[must_use]
    pub fn parse_date(text: &str) -> Option<DateTime> {
        let (year, month, day) = date(text.as_bytes())?;
        Some(DateTime::from_ymd(year, month, day))
    }

    /// The TIME that `text`, `hh:mm:ss[.f][(+|-)hh:mm]`, is (EXPERIMENTAL). It has a time zone if
    /// the text has an offset, at most 18 hours. The digits of `f` after the ninth are dropped.
    #[must_use]
    pub fn parse_time(text: &str, form: TextForm) -> Option<DateTime> {
        let t = time(text.as_bytes(), form)?;
        Some(match t.offset {
            None => DateTime::from_hms_nano(t.hour, t.minute, t.second, t.nanos),
            Some(minutes) => DateTime::from_hms_nano_tz(
                t.hour,
                t.minute,
                t.second,
                t.nanos,
                Some(i8::try_from(minutes / 60).expect("|offset| <= 18 hours")),
                Some(i8::try_from(minutes % 60).expect("|minutes| < 60")),
            ),
        })
    }

    /// The TIMESTAMP that `text`, a date, a space and a time, is (EXPERIMENTAL). See
    /// [`DateTime::parse_date`] and [`DateTime::parse_time`].
    #[must_use]
    pub fn parse_timestamp(text: &str, form: TextForm) -> Option<DateTime> {
        let b = text.as_bytes();
        let separated = b.get(10).is_some_and(|c| match form {
            TextForm::Literal => is_space(*c),
            TextForm::Cast => matches!(c, b' ' | b'T'),
        });
        if !separated {
            return None;
        }
        let (year, month, day) = date(&b[..10])?;
        let t = time(&b[11..], form)?;
        Some(DateTime::from_ymdhms_nano_offset_minutes(
            year, month, day, t.hour, t.minute, t.second, t.nanos, t.offset,
        ))
    }
}

struct Time {
    hour: u8,
    minute: u8,
    second: u8,
    nanos: u32,
    offset: Option<i32>,
}

/// `YYYY-MM-DD`, a valid date of the years 0 to 9999.
fn date(b: &[u8]) -> Option<(i32, NonZeroU8, u8)> {
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let y = i32::from(digits(&b[0..4])?);
    let m = u8::try_from(digits(&b[5..7])?).ok()?;
    let d = u8::try_from(digits(&b[8..10])?).ok()?;
    let m = NonZeroU8::new(m).filter(|m| m.get() <= 12)?;
    (d >= 1 && d <= days_in_month(y, m.get())).then_some((y, m, d))
}

/// `hh:mm:ss[.f][(+|-)hh:mm]`; the digits of `f` after the ninth are dropped.
fn time(b: &[u8], form: TextForm) -> Option<Time> {
    if b.len() < 8 || b[2] != b':' || b[5] != b':' {
        return None;
    }
    let hour = u8::try_from(digits(&b[0..2])?).ok()?;
    let minute = u8::try_from(digits(&b[3..5])?).ok()?;
    let second = u8::try_from(digits(&b[6..8])?).ok()?;
    let mut rest = &b[8..];
    let mut nanos = 0u32;
    if let Some(after) = rest.strip_prefix(b".") {
        let n = after.iter().take_while(|c| c.is_ascii_digit()).count();
        if n == 0 {
            return None;
        }
        // The first nine digits, as if zeros followed
        let digits = after[..n].iter().chain(std::iter::repeat(&b'0'));
        nanos = digits
            .take(9)
            .fold(0, |nanos, c| nanos * 10 + u32::from(c - b'0'));
        rest = &after[n..];
    }
    let offset = match rest {
        [] => None,
        b"Z" if form == TextForm::Cast => Some(0),
        [sign @ (b'+' | b'-'), h1, h2, b':', m1, m2] => {
            let h = i32::from(digits(&[*h1, *h2])?);
            let m = i32::from(digits(&[*m1, *m2])?);
            let total = h * 60 + m;
            if m > 59 || total > 18 * 60 || (*sign == b'-' && total == 0) {
                return None;
            }
            Some(if *sign == b'-' { -total } else { total })
        }
        _ => return None,
    };
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    Some(Time {
        hour,
        minute,
        second,
        nanos,
        offset,
    })
}

/// ASCII digits as a number (1 to 4 of them).
fn digits(b: &[u8]) -> Option<u16> {
    if b.is_empty() || b.len() > 4 || !b.iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some(b.iter().fold(0u16, |n, c| n * 10 + u16::from(c - b'0')))
}

fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | 0x0B | 0x0C | b'\r')
}

fn days_in_month(y: i32, m: u8) -> u8 {
    match m {
        2 if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

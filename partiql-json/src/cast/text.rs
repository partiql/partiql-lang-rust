//! The text `CAST(v AS STRING)` writes in PLK, which is Java's: `BigDecimal.toString`, PLK's `castText` for a
//! double, and `toString` of `LocalDate`, `LocalTime` and `ZoneOffset`.

use std::borrow::Cow;
use std::fmt::Write;

use partiql_json_item::{JsonDate, JsonTime};

use super::exact::Exact;
use crate::num::Dec;

/// `BigDecimal.toString()`: plain digits when the scale is not negative and the adjusted exponent is at least -6,
/// otherwise one digit, the rest after a point, and an exponent, as `1E-7`, `1.5E+3` and `0E-10`.
pub(crate) fn big_decimal(e: &Exact<'_>) -> String {
    let digits = e.digits();
    let scale = i128::from(e.scale());
    let len = i128::try_from(digits.len()).unwrap_or(i128::MAX);
    let adjusted = len.saturating_sub(1).saturating_sub(scale);
    let mut out = String::new();
    if e.is_negative() {
        out.push('-');
    }
    if scale >= 0 && adjusted >= -6 {
        let scale = usize::try_from(scale).unwrap_or(usize::MAX);
        if scale == 0 {
            out.push_str(digits);
        } else if digits.len() > scale {
            let (int, frac) = digits.split_at(digits.len().saturating_sub(scale));
            out.push_str(int);
            out.push('.');
            out.push_str(frac);
        } else {
            out.push_str("0.");
            for _ in digits.len()..scale {
                out.push('0');
            }
            out.push_str(digits);
        }
    } else {
        let (head, tail) = digits.split_at_checked(1).unwrap_or((digits, ""));
        out.push_str(head);
        if !tail.is_empty() {
            out.push('.');
            out.push_str(tail);
        }
        let sign = if adjusted > 0 { "+" } else { "" };
        let _ = write!(out, "E{sign}{adjusted}");
    }
    out
}

/// A double as PLK's `CAST(x AS STRING)` writes it, `NumberUtils.castText` (`NumberUtils.kt:69-79`): the
/// shortest digits that read back, plain with at least one digit after the point from 10^-3 up to 10^7, and
/// otherwise as `1.0E7` and `1.5E-4`. A NaN or an infinity never comes from an SQL/JSON scalar.
pub(crate) fn double(x: f64) -> String {
    if x == 0.0 {
        return if x.is_sign_negative() { "-0.0" } else { "0.0" }.to_string();
    }
    let Some(shortest) = Dec::from_f64(x.abs()) else {
        return x.to_string();
    };
    let sign = if x < 0.0 { "-" } else { "" };
    let magnitude = x.abs();
    if (1e-3..1e7).contains(&magnitude) {
        let plain = shortest.to_string();
        return if plain.contains('.') {
            format!("{sign}{plain}")
        } else {
            format!("{sign}{plain}.0")
        };
    }
    let digits = shortest.unscaled_string();
    let len = i64::try_from(digits.len()).unwrap_or(i64::MAX);
    let exponent = len.saturating_sub(1).saturating_sub(shortest.scale());
    let (head, tail) = digits.split_at_checked(1).unwrap_or((&digits, ""));
    let tail = if tail.is_empty() { "0" } else { tail };
    format!("{sign}{head}.{tail}E{exponent}")
}

/// `LocalDate.toString()`: a year of fewer than four digits is padded to four, with its sign when negative. Java
/// writes a year above 9999 with a `+`, but a `JsonDate` from an item holds a year from `MIN_YEAR` (-9999) to
/// `MAX_YEAR` (9999) only, so none comes here.
pub(crate) fn date(d: JsonDate) -> String {
    let year = i32::from(d.year);
    let y = if year.unsigned_abs() < 1000 {
        let sign = if year < 0 { "-" } else { "" };
        format!("{sign}{:04}", year.unsigned_abs())
    } else {
        year.to_string()
    };
    format!("{y}-{:02}-{:02}", d.month, d.day)
}

/// `LocalTime.toString()`: `HH:mm`, then `:ss` when the seconds or the fraction are not zero, then the fraction in
/// groups of three digits, as many as it needs.
pub(crate) fn time(t: JsonTime) -> String {
    let mut out = format!("{:02}:{:02}", t.hour, t.minute);
    if t.second > 0 || t.nanosecond > 0 {
        let _ = write!(out, ":{:02}", t.second);
        let n = t.nanosecond;
        if n > 0 {
            if n.checked_rem(1_000_000) == Some(0) {
                let _ = write!(out, ".{:03}", n / 1_000_000);
            } else if n.checked_rem(1_000) == Some(0) {
                let _ = write!(out, ".{:06}", n / 1_000);
            } else {
                let _ = write!(out, ".{n:09}");
            }
        }
    }
    out
}

/// `ZoneOffset.toString()`: `Z` for UTC, else `+HH:MM` or `-HH:MM`.
pub(crate) fn offset(minutes: i16) -> String {
    if minutes == 0 {
        return "Z".to_string();
    }
    let sign = if minutes < 0 { '-' } else { '+' };
    let m = minutes.unsigned_abs();
    format!("{sign}{:02}:{:02}", m / 60, m % 60)
}

/// `VARCHAR(n)`: the first `n` code points (`DatumString.firstCodePoints`). No limit keeps all of them.
pub(crate) fn first_code_points(s: Cow<'_, str>, n: Option<u32>) -> Cow<'_, str> {
    let Some(n) = n.and_then(|n| usize::try_from(n).ok()) else {
        return s;
    };
    match s.char_indices().nth(n) {
        None => s,
        Some((end, _)) => match s {
            Cow::Borrowed(b) => Cow::Borrowed(b.get(..end).unwrap_or(b)),
            Cow::Owned(mut o) => {
                o.truncate(end);
                Cow::Owned(o)
            }
        },
    }
}

/// `CHAR(n)`: the first `n` code points, padded with spaces to `n` (`Datum.java:768-783`).
pub(crate) fn padded(s: Cow<'_, str>, n: u32) -> Cow<'_, str> {
    let kept = first_code_points(s, Some(n));
    let count = kept.chars().count();
    let n = usize::try_from(n).unwrap_or(usize::MAX);
    if count >= n {
        return kept;
    }
    let mut out = kept.into_owned();
    out.extend(std::iter::repeat_n(' ', n.saturating_sub(count)));
    Cow::Owned(out)
}

/// Kotlin's `Char.isWhitespace()`, which `trim()` uses: Java's `Character.isWhitespace` or `isSpaceChar`. That is
/// the space separators, the line and paragraph separators, tab, line feed, vertical tab, form feed, carriage
/// return, and the four separators U+001C to U+001F. U+0085 is not among them.
pub(crate) fn is_kotlin_whitespace(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n'
            | '\u{0B}'
            | '\u{0C}'
            | '\r'
            | '\u{1C}'..='\u{1F}'
            | ' '
            | '\u{A0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200A}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Java's `java.util.Random`, to draw the same doubles as PLK's test.
    struct JavaRandom(u64);

    impl JavaRandom {
        fn new(seed: u64) -> Self {
            JavaRandom((seed ^ 0x5DEECE66D) & ((1 << 48) - 1))
        }

        fn next(&mut self, bits: u32) -> i32 {
            self.0 = (self.0.wrapping_mul(0x5DEECE66D).wrapping_add(0xB)) & ((1 << 48) - 1);
            (self.0 >> (48 - bits)) as i64 as i32
        }

        fn next_long(&mut self) -> i64 {
            (i64::from(self.next(32)) << 32).wrapping_add(i64::from(self.next(32)))
        }
    }

    fn digits(text: &str) -> usize {
        let mantissa = text.split('E').next().unwrap_or("");
        let d: String = mantissa.chars().filter(char::is_ascii_digit).collect();
        d.trim_start_matches('0').trim_end_matches('0').len()
    }

    /// PLK's `NumberUtilsCastTextTest`: the text reads back, is never longer than the shortest digits, and gives
    /// PLK's text for its named cases.
    #[test]
    fn double_text() {
        let mut random = JavaRandom::new(7);
        let mut samples: Vec<f64> = (-1074..=1023)
            .flat_map(|e| {
                let x = 2f64.powi(e);
                [x, x.next_up(), x.next_down()]
            })
            .collect();
        samples.extend((0..50_000).map(|_| f64::from_bits(random.next_long() as u64)));
        samples.extend([1e-3, 1e7, 9999999.0, 0.001, 0.00099, 100.0, -0.5, 1e23]);
        for d in samples.into_iter().filter(|d| d.is_finite()) {
            let text = double(d);
            assert_eq!(text.parse::<f64>().ok(), Some(d), "{text}");
            let shortest = format!("{d:e}");
            assert!(
                digits(&text) <= digits(&shortest),
                "{text} is longer than {shortest}"
            );
        }
        assert_eq!(double(1e23), "1.0E23");
        assert_eq!(double(1e3), "1000.0");
        assert_eq!(double(1e7), "1.0E7");
        assert_eq!(double(1e-3), "0.001");
        assert_eq!(double(-0.0), "-0.0");
    }

    #[test]
    fn datetime_text() {
        let t = |hour, minute, second, nanosecond| JsonTime {
            hour,
            minute,
            second,
            nanosecond,
        };
        assert_eq!(time(t(10, 0, 0, 0)), "10:00");
        assert_eq!(time(t(10, 5, 1, 0)), "10:05:01");
        assert_eq!(time(t(1, 2, 0, 1000)), "01:02:00.000001");
        assert_eq!(time(t(1, 2, 3, 120_000_000)), "01:02:03.120");
        assert_eq!(time(t(1, 2, 3, 4)), "01:02:03.000000004");
        let d = |year, month, day| JsonDate { year, month, day };
        assert_eq!(date(d(2024, 1, 31)), "2024-01-31");
        assert_eq!(date(d(1, 1, 1)), "0001-01-01");
        assert_eq!(date(d(-1, 1, 1)), "-0001-01-01");
        assert_eq!(date(d(-9999, 1, 1)), "-9999-01-01");
        assert_eq!(offset(0), "Z");
        assert_eq!(offset(-330), "-05:30");
        assert_eq!(offset(60), "+01:00");
    }
}

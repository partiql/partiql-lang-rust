//! Datetime types written as words: the typed literals `DATE '..'`, `TIME [(p)] [WITH | WITHOUT
//! TIME ZONE] '..'` and `TIMESTAMP [(p)] [WITH | WITHOUT TIME ZONE] '..'`, and the type of
//! `<expr> IS [NOT] DATE | TIME | TIMESTAMP`.
//!
//! A literal is read as in the reference results:
//! - `DATE 'YYYY-MM-DD'`: a date;
//! - `TIME 'hh:mm:ss[.f]'`: a time, and with an offset `[+-]hh:mm` a time with a time zone even
//!   when no `WITH TIME ZONE` is written (`WITH TIME ZONE` needs an offset, `WITHOUT TIME ZONE`
//!   takes none);
//! - `TIMESTAMP 'YYYY-MM-DD hh:mm:ss[.f]'`, one whitespace character between the date and the
//!   time (a space, tab, line feed, vertical tab, form feed or carriage return, as the reference
//!   results accept; SQL writes a space), with an offset as for `TIME`.
//!
//! A precision from 0 to 9 may be written; the fraction is then rounded, half up, to that many
//! digits (`TIME (2) '01:23:45.678'` is `01:23:45.68`), carrying into the seconds and on (a
//! `TIME` past midnight wraps to `00:00:00`; a `TIMESTAMP` moves to the next day). Without one,
//! the value keeps the fraction as written, its digits past the ninth dropped. The plan's value
//! carries no precision.
//!
//! Text not of these forms, a date or time that does not exist (`2023-02-29`, `24:00:00`), an
//! offset of `-00:00` and an offset beyond 18 hours are literal errors.

use partiql_ast::ast::{self, CustomTypeParam, CustomTypePart, Lit};
use partiql_logical::Type;
use partiql_value::DateTime;
use std::num::NonZeroU8;

/// What a datetime type is, by the name it starts with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    Date,
    Time,
    Timestamp,
}

/// The time zone clause after a datetime type's name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Zone {
    Unwritten,
    With,
    Without,
}

/// A datetime type: its form, its written precision, and its time zone clause.
struct Written {
    form: Form,
    precision: Option<u32>,
    zone: Zone,
}

/// Why a typed literal or an `IS` type has no plan.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum DatetimeError {
    /// A form that has no plan yet; the text names it.
    NotYetImplemented(String),
    /// Literal text or a type that is not a value or not a type; the text says why.
    Invalid(String),
}

/// The written datetime type `parts`, or `None` when it is not `DATE`, `TIME` or `TIMESTAMP`.
fn written(parts: &[CustomTypePart]) -> Result<Option<Written>, DatetimeError> {
    let (head, params) = match parts.first() {
        Some(CustomTypePart::Name(n)) => (n, None),
        Some(CustomTypePart::Parameterized(n, ps)) => (n, Some(ps.as_slice())),
        _ => return Ok(None),
    };
    if head.case != ast::CaseSensitivity::CaseInsensitive {
        return Ok(None);
    }
    let form = match head.value.to_ascii_uppercase().as_str() {
        "DATE" => Form::Date,
        "TIME" => Form::Time,
        "TIMESTAMP" => Form::Timestamp,
        _ => return Ok(None),
    };
    let words: Option<Vec<String>> = parts[1..]
        .iter()
        .map(|p| match p {
            CustomTypePart::Name(n) if n.case == ast::CaseSensitivity::CaseInsensitive => {
                Some(n.value.to_ascii_uppercase())
            }
            _ => None,
        })
        .collect();
    // A quoted or parameterized word after the name makes no datetime type.
    let Some(words) = words else {
        return Ok(None);
    };
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let zone = match words.as_slice() {
        [] => Zone::Unwritten,
        ["WITH", "TIME", "ZONE"] => Zone::With,
        ["WITHOUT", "TIME", "ZONE"] => Zone::Without,
        _ => return Ok(None),
    };
    let precision = match params {
        None => None,
        Some([CustomTypeParam::Lit(Lit::Int64Lit(p @ 0..=9))]) => {
            Some(u32::try_from(*p).expect("0 to 9"))
        }
        Some(_) => {
            return Err(DatetimeError::Invalid(
                "a datetime type takes one precision, from 0 to 9".to_string(),
            ))
        }
    };
    if form == Form::Date && (precision.is_some() || zone != Zone::Unwritten) {
        return Err(DatetimeError::Invalid(
            "DATE takes no precision and no time zone".to_string(),
        ));
    }
    Ok(Some(Written {
        form,
        precision,
        zone,
    }))
}

/// The type `ty` tests in `<expr> IS [NOT] <ty>`, for `DATE`, `TIME` and `TIMESTAMP`
/// (`WITHOUT TIME ZONE` is the same as the bare type). In the plan, [`Type::TimeType`] and
/// [`Type::TimestampType`] in an `IS` match a value with or without a time zone, as in the
/// reference results. `Err` names a type that has no plan yet.
pub(super) fn is_type(ty: &ast::Type) -> Result<Type, DatetimeError> {
    let nyi = |what: &str| Err(DatetimeError::NotYetImplemented(what.to_string()));
    let ast::Type::CustomType(custom) = ty else {
        return nyi("IS <type> for a type other than DATE, TIME or TIMESTAMP");
    };
    let Some(w) = written(&custom.parts)? else {
        return nyi("IS <type> for a type other than DATE, TIME or TIMESTAMP");
    };
    let name = match w.form {
        Form::Date => "DATE",
        Form::Time => "TIME",
        Form::Timestamp => "TIMESTAMP",
    };
    if w.zone == Zone::With {
        return nyi(&format!("IS {name} WITH TIME ZONE"));
    }
    if w.precision.is_some() {
        return nyi(&format!("IS {name} (<precision>)"));
    }
    Ok(match w.form {
        Form::Date => Type::DateType,
        Form::Time => Type::TimeType,
        Form::Timestamp => Type::TimestampType,
    })
}

/// The value of the typed literal `text` of the written type `parts`, if it is a `DATE`, `TIME`
/// or `TIMESTAMP` literal; `Ok(None)` for another type.
pub(super) fn literal(
    parts: &[CustomTypePart],
    text: &str,
) -> Result<Option<DateTime>, DatetimeError> {
    let Some(w) = written(parts)? else {
        return Ok(None);
    };
    let invalid = |why: &str| DatetimeError::Invalid(why.to_string());
    let offset = |t: &Time| match (t.offset, w.zone) {
        (None, Zone::With) => Err(invalid(
            "WITH TIME ZONE needs an offset in the literal text",
        )),
        (Some(_), Zone::Without) => Err(invalid(
            "WITHOUT TIME ZONE takes no offset in the literal text",
        )),
        (offset, _) => Ok(offset),
    };
    Ok(Some(match w.form {
        Form::Date => {
            let (y, m, d) = date(text.as_bytes()).ok_or_else(|| invalid("not a DATE"))?;
            DateTime::from_ymd(y, m, d)
        }
        Form::Time => {
            let mut t = time(text.as_bytes()).ok_or_else(|| invalid("not a TIME"))?;
            if let Some(p) = w.precision {
                // Past midnight, a time of day wraps.
                round_fraction(&mut t, p);
            }
            match offset(&t)? {
                None => DateTime::from_hms_nano(t.hour, t.minute, t.second, t.nanos),
                Some(minutes) => DateTime::from_hms_nano_tz(
                    t.hour,
                    t.minute,
                    t.second,
                    t.nanos,
                    Some(i8::try_from(minutes / 60).expect("|offset| <= 18 hours")),
                    Some(i8::try_from(minutes % 60).expect("|minutes| < 60")),
                ),
            }
        }
        Form::Timestamp => {
            let b = text.as_bytes();
            // `YYYY-MM-DD`, one whitespace character, then the time.
            let parsed = (b.len() > 11 && is_space(b[10]))
                .then(|| Some((date(&b[..10])?, time(&b[11..])?)))
                .flatten();
            let ((mut y, mut mo, mut d), mut t) =
                parsed.ok_or_else(|| invalid("not a TIMESTAMP"))?;
            if let Some(p) = w.precision {
                if round_fraction(&mut t, p) {
                    (y, mo, d) =
                        next_day(y, mo, d).ok_or_else(|| invalid("rounded past the year 9999"))?;
                }
            }
            let offset = offset(&t)?;
            DateTime::from_ymdhms_nano_offset_minutes(
                y, mo, d, t.hour, t.minute, t.second, t.nanos, offset,
            )
        }
    }))
}

/// The literal text for a message, quoted as in the query (a `'` written `''`), its control
/// characters escaped, and cut to its first 64 characters, with `...` after the closing quote
/// when cut.
pub(super) fn quoted(text: &str) -> String {
    const MAX: usize = 64;
    let mut quoted = String::from("'");
    for c in text.chars().take(MAX) {
        match c {
            '\'' => quoted.push_str("''"),
            c if c.is_control() => quoted.extend(c.escape_debug()),
            c => quoted.push(c),
        }
    }
    quoted.push('\'');
    if text.chars().nth(MAX).is_some() {
        quoted.push_str("...");
    }
    quoted
}

/// A time's fields and its offset in minutes.
struct Time {
    hour: u8,
    minute: u8,
    second: u8,
    nanos: u32,
    offset: Option<i32>,
}

/// Rounds `t`'s fraction, half up, to `p` digits (0 to 9), carrying into its seconds, minutes
/// and hours; whether the carry passed midnight (the hour then wraps to 0).
fn round_fraction(t: &mut Time, p: u32) -> bool {
    let unit = 10u32.pow(9 - p);
    // `nanos` < 10^9 and `unit` <= 10^9, so the sum stays below 2 * 10^9.
    let rounded = (t.nanos + unit / 2) / unit * unit;
    if rounded < 1_000_000_000 {
        t.nanos = rounded;
        return false;
    }
    t.nanos = 0;
    t.second += 1;
    if t.second == 60 {
        t.second = 0;
        t.minute += 1;
        if t.minute == 60 {
            t.minute = 0;
            t.hour += 1;
            if t.hour == 24 {
                t.hour = 0;
                return true;
            }
        }
    }
    false
}

/// The day after `y-m-d`, if it is in the year 9999 or before.
fn next_day(y: i32, m: NonZeroU8, d: u8) -> Option<(i32, NonZeroU8, u8)> {
    if d < days_in_month(y, m.get()) {
        Some((y, m, d + 1))
    } else if m.get() < 12 {
        Some((y, NonZeroU8::new(m.get() + 1)?, 1))
    } else if y < 9999 {
        Some((y + 1, NonZeroU8::new(1)?, 1))
    } else {
        None
    }
}

/// `YYYY-MM-DD`, a date that exists, of the years 0 to 9999.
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

/// `hh:mm:ss[.f][(+|-)hh:mm]`, a time of day and an offset within 18 hours other than `-00:00`.
fn time(b: &[u8]) -> Option<Time> {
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
        // The first nine digits, padded: later digits are dropped, as the reference results read
        // the text; a written precision rounds this nine-digit fraction afterwards, so
        // `TIME (9) '00:00:00.9999999995'` is `00:00:00.999999999`.
        for i in 0..9 {
            let d = after
                .get(i)
                .filter(|_| i < n)
                .map_or(0, |c| u32::from(c - b'0'));
            nanos = nanos * 10 + d;
        }
        rest = &after[n..];
    }
    let offset = match rest {
        [] => None,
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

/// ASCII digits as a number (one to four digits).
fn digits(b: &[u8]) -> Option<u16> {
    if b.is_empty() || b.len() > 4 || !b.iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some(b.iter().fold(0u16, |n, c| n * 10 + u16::from(c - b'0')))
}

/// A whitespace character between a timestamp's date and time: space, tab, line feed, vertical
/// tab, form feed or carriage return.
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

#[cfg(test)]
mod tests {
    use super::*;

    fn word(value: &str, case: ast::CaseSensitivity) -> CustomTypePart {
        CustomTypePart::Name(ast::SymbolPrimitive {
            value: value.to_string(),
            case,
        })
    }

    // A quoted or parameterized word after the name makes no datetime type (the parser builds
    // neither; an AST built by hand can).
    #[test]
    fn a_quoted_or_parameterized_zone_word_is_no_datetime_type() {
        use ast::CaseSensitivity::{CaseInsensitive, CaseSensitive};
        let quoted = [
            word("TIME", CaseInsensitive),
            word("WITH", CaseSensitive),
            word("TIME", CaseInsensitive),
            word("ZONE", CaseInsensitive),
        ];
        let parameterized = [
            word("TIME", CaseInsensitive),
            CustomTypePart::Parameterized(
                ast::SymbolPrimitive {
                    value: "WITH".to_string(),
                    case: CaseInsensitive,
                },
                vec![],
            ),
        ];
        for parts in [&quoted[..], &parameterized[..]] {
            assert_eq!(literal(parts, "12:30:45+05:00"), Ok(None), "{parts:?}");
        }
        let plain = [
            word("TIME", CaseInsensitive),
            word("WITH", CaseInsensitive),
            word("TIME", CaseInsensitive),
            word("ZONE", CaseInsensitive),
        ];
        assert!(matches!(literal(&plain, "12:30:45+05:00"), Ok(Some(_))));
    }
}

//! Typed literals: `DATE '..'`, `TIME [(p)] [WITH | WITHOUT TIME ZONE] '..'`,
//! `TIMESTAMP [(p)] [WITH | WITHOUT TIME ZONE] '..'` and `INTERVAL '..' <qualifier>`.
//!
//! Datetime literals are read as partiql-irgen reads them (see its `convert::datetime`):
//! - `DATE 'YYYY-MM-DD'`, a valid date of the years 0 to 9999;
//! - `TIME 'hh:mm:ss[.f]'`, and with an offset `(+|-)hh:mm` (within 18 hours, not `-00:00`) a
//!   `TIME WITH TIME ZONE` even when no `WITH TIME ZONE` is written; `WITH TIME ZONE` needs an
//!   offset and `WITHOUT TIME ZONE` takes none;
//! - `TIMESTAMP 'YYYY-MM-DD hh:mm:ss[.f]'`, one whitespace character between the date and the
//!   time, with an offset as for `TIME`;
//! - a precision, if written, is one integer from 0 to 9. It is checked but not applied yet:
//!   the value keeps the fraction as written (its first nine digits), as a `DateTime` keeps no
//!   precision, and as partiql-irgen plans these literals.
//!
//! An interval literal follows SQL:2023:
//! - 10.1 SR 2: a range's start field is more significant than its end field, and both are of
//!   one family, `YEAR` and `MONTH`, or `DAY`, `HOUR`, `MINUTE` and `SECOND`;
//! - 5.3 SR 42: the string has the fields the qualifier names, in order, with their separators
//!   (`'[+|-]y-m'`, `'[+|-]d h:m:s[.f]'`, ...), each unsigned digits; only `SECOND` has a
//!   fraction;
//! - 10.1: only a SECOND field, alone or as a range's end, takes a fractional seconds
//!   precision; the parser makes no other, and one in an AST built by hand is rejected (as are
//!   precisions outside 1 to 9 and 0 to 9). This planner checks it; partiql-irgen does not.
//! - 10.1 SR 4 and 5: the leading field has at most its precision's digits (default 2), and
//!   every other field is within its range (a month below 12, an hour below 24, a minute and a
//!   second below 60). The value is the amount the fields make, so `INTERVAL '999' HOUR(3)` is
//!   41 days 15 hours.
//! - Implementation-defined (SQL leaves it open; partiql-tests' `eval/primitives/interval.ion`
//!   records it the same way, as the reference results do): a fraction of a second is cut, not
//!   rounded, to the fractional seconds precision (default 6), and one of more than nine digits
//!   is rejected.
//!
//! Text not of its form, and values out of range, are [`AstTransformError::Literal`].

use partiql_ast::ast;
use partiql_ast_passes::error::AstTransformError;
use partiql_logical as logical;
use partiql_value::{DateTime, Interval};
use std::num::NonZeroU8;

type Result<T> = std::result::Result<T, AstTransformError>;

/// The logical literal of the typed literal `text` of the written type `ty`.
pub(super) fn typed_lit(text: &str, ty: &ast::Type) -> Result<logical::Lit> {
    match ty {
        ast::Type::CustomType(c) => datetime(&c.parts, text).map(logical::Lit::DateTime),
        ast::Type::IntervalType(q) => interval(text, q).map(logical::Lit::Interval),
        _ => Err(super::nyi("typed literals of this type")),
    }
}

fn literal_error(written: impl Into<String>, error: impl Into<String>) -> AstTransformError {
    AstTransformError::Literal {
        literal: written.into(),
        error: error.into(),
    }
}

/// The literal text as written in a query: `'` doubled.
fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

// ---- datetime literals ----

#[derive(Clone, Copy, PartialEq)]
enum Form {
    Date,
    Time,
    Timestamp,
}

#[derive(Clone, Copy, PartialEq)]
enum Zone {
    Unwritten,
    With,
    Without,
}

fn datetime(parts: &[ast::CustomTypePart], text: &str) -> Result<DateTime> {
    let (form, name) = form(parts)?;
    let written = || format!("{name} {}", quoted(text));
    let rejected = |why: &str| literal_error(written(), why);
    match form.0 {
        Form::Date => {
            let (y, m, d) = date(text.as_bytes()).ok_or_else(|| rejected("not a DATE"))?;
            Ok(DateTime::from_ymd(y, m, d))
        }
        Form::Time => {
            let t = time(text.as_bytes()).ok_or_else(|| rejected("not a TIME"))?;
            Ok(match zone_offset(t.offset, form.1).map_err(rejected)? {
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
        Form::Timestamp => {
            let b = text.as_bytes();
            let parsed = (b.len() > 11 && is_space(b[10]))
                .then(|| Some((date(&b[..10])?, time(&b[11..])?)))
                .flatten();
            let ((y, mo, d), t) = parsed.ok_or_else(|| rejected("not a TIMESTAMP"))?;
            let offset = zone_offset(t.offset, form.1).map_err(rejected)?;
            Ok(DateTime::from_ymdhms_nano_offset_minutes(
                y, mo, d, t.hour, t.minute, t.second, t.nanos, offset,
            ))
        }
    }
}

fn zone_offset(offset: Option<i32>, zone: Zone) -> std::result::Result<Option<i32>, &'static str> {
    match (offset, zone) {
        (None, Zone::With) => Err("WITH TIME ZONE needs an offset in the literal text"),
        (Some(_), Zone::Without) => Err("WITHOUT TIME ZONE takes no offset in the literal text"),
        (offset, _) => Ok(offset),
    }
}

/// The form and time zone clause of a datetime literal's type, and the type as written.
fn form(parts: &[ast::CustomTypePart]) -> Result<((Form, Zone), String)> {
    let nyi = || super::nyi("typed literals of this type");
    let (head, params) = match parts.first() {
        Some(ast::CustomTypePart::Name(n)) => (n, None),
        Some(ast::CustomTypePart::Parameterized(n, ps)) => (n, Some(ps.as_slice())),
        _ => return Err(nyi()),
    };
    if head.case != ast::CaseSensitivity::CaseInsensitive {
        return Err(nyi());
    }
    let name = head.value.to_ascii_uppercase();
    let form = match name.as_str() {
        "DATE" => Form::Date,
        "TIME" => Form::Time,
        "TIMESTAMP" => Form::Timestamp,
        _ => return Err(nyi()),
    };
    let words: Option<Vec<String>> = parts[1..]
        .iter()
        .map(|p| match p {
            ast::CustomTypePart::Name(n) if n.case == ast::CaseSensitivity::CaseInsensitive => {
                Some(n.value.to_ascii_uppercase())
            }
            _ => None,
        })
        .collect();
    let zone = match words.as_deref() {
        Some([]) => Zone::Unwritten,
        Some([w, t, z]) if t == "TIME" && z == "ZONE" && w == "WITH" => Zone::With,
        Some([w, t, z]) if t == "TIME" && z == "ZONE" && w == "WITHOUT" => Zone::Without,
        _ => return Err(nyi()),
    };
    let mut written = name.clone();
    if let Some(params) = params {
        if form == Form::Date {
            return Err(literal_error(written, "a DATE literal takes no precision"));
        }
        let p = match params {
            [ast::CustomTypeParam::Lit(l)] => precision(l),
            _ => None,
        };
        match p {
            // TODO: once `DateTime` carries a precision, round or cut the fraction to `p`
            // digits (SQL gives the value `p` fractional digits), in partiql-irgen too, which
            // keeps the fraction as written today.
            Some(p) => written.push_str(&format!("({p})")),
            None => {
                return Err(literal_error(
                    written,
                    "the precision of a datetime literal is one integer from 0 to 9",
                ))
            }
        }
    }
    match zone {
        Zone::Unwritten => {}
        Zone::With | Zone::Without if form == Form::Date => {
            return Err(literal_error(written, "a DATE literal has no time zone"))
        }
        Zone::With => written.push_str(" WITH TIME ZONE"),
        Zone::Without => written.push_str(" WITHOUT TIME ZONE"),
    }
    Ok(((form, zone), written))
}

/// A datetime type's precision: an integer literal, of any width, from 0 to 9. `IS <type>`
/// reads it the same way (see `datetime::is_type`).
pub(super) fn precision(l: &ast::Lit) -> Option<i64> {
    let n = match l {
        ast::Lit::Int8Lit(n) => i64::from(*n),
        ast::Lit::Int16Lit(n) => i64::from(*n),
        ast::Lit::Int32Lit(n) => i64::from(*n),
        ast::Lit::Int64Lit(n) => *n,
        _ => return None,
    };
    (0..=9).contains(&n).then_some(n)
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

/// `hh:mm:ss[.f][(+|-)hh:mm]`.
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
        nanos = nine_digits(&after[..n]);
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

/// The first nine digits of a fraction as nanoseconds; later digits are dropped.
fn nine_digits(fraction: &[u8]) -> u32 {
    (0..9).fold(0u32, |n, i| {
        n * 10 + fraction.get(i).map_or(0, |c| u32::from(c - b'0'))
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

// ---- interval literals ----

const DEFAULT_LEADING_PRECISION: u32 = 2;
const DEFAULT_FRACTIONAL_PRECISION: u32 = 6;
const MAX_FRACTION_DIGITS: usize = 9;
/// The largest leading or fractional seconds precision the parser accepts.
const MAX_PRECISION: u32 = 9;

// A field's rank: its position from the most significant, `YEAR`. The tables below are indexed
// by it.
const YEAR: usize = 0;
const MONTH: usize = 1;
const DAY: usize = 2;
const HOUR: usize = 3;
const MINUTE: usize = 4;
const SECOND: usize = 5;

/// Each field's name.
const FIELD_NAMES: [&str; 6] = ["YEAR", "MONTH", "DAY", "HOUR", "MINUTE", "SECOND"];
/// Each field's bound when it is not the leading field (`DAY` and `YEAR` always lead).
const FIELD_LIMITS: [u64; 6] = [0, 12, 0, 24, 60, 60];
/// The separator written before each field when it is not the first.
const FIELD_SEPARATORS: [u8; 6] = [0, b'-', 0, b' ', b':', b':'];

/// A field's rank.
fn rank(f: ast::DatetimeField) -> Option<usize> {
    use ast::DatetimeField as F;
    Some(match f {
        F::Year => YEAR,
        F::Month => MONTH,
        F::Day => DAY,
        F::Hour => HOUR,
        F::Minute => MINUTE,
        F::Second => SECOND,
        #[allow(unreachable_patterns)]
        _ => return None,
    })
}

/// Whether a field of rank `r` is of the year-month family.
fn is_year_month(r: usize) -> bool {
    r <= MONTH
}

/// The qualifier as written, its precisions included.
fn qualifier_text(q: &ast::IntervalQualifier) -> String {
    let name = |f| rank(f).map_or("?", |r| FIELD_NAMES[r]);
    match q {
        ast::IntervalQualifier::Single {
            field,
            precision,
            fractional_precision,
        } => match (precision, fractional_precision) {
            (None, None) => name(*field).to_string(),
            (Some(p), None) => format!("{}({p})", name(*field)),
            (p, Some(s)) => format!(
                "{}({}, {s})",
                name(*field),
                p.unwrap_or(DEFAULT_LEADING_PRECISION)
            ),
        },
        ast::IntervalQualifier::Range {
            start,
            start_precision,
            end,
            end_fractional_precision,
        } => {
            let start = match start_precision {
                Some(p) => format!("{}({p})", name(*start)),
                None => name(*start).to_string(),
            };
            let end = match end_fractional_precision {
                Some(s) => format!("{}({s})", name(*end)),
                None => name(*end).to_string(),
            };
            format!("{start} TO {end}")
        }
        #[allow(unreachable_patterns)]
        _ => "this interval qualifier".to_string(),
    }
}

/// The ranks of the qualifier's fields, its leading precision and its fractional seconds
/// precision.
fn qualifier(q: &ast::IntervalQualifier, written: &str) -> Result<(Vec<usize>, u32, u32)> {
    let nyi = || super::nyi("this interval qualifier");
    match q {
        ast::IntervalQualifier::Single {
            field,
            precision,
            fractional_precision,
        } => {
            let r = rank(*field).ok_or_else(nyi)?;
            if r != SECOND && fractional_precision.is_some() {
                return Err(literal_error(
                    written,
                    "only a SECOND field takes a fractional seconds precision",
                ));
            }
            Ok((
                vec![r],
                precision.unwrap_or(DEFAULT_LEADING_PRECISION),
                fractional_precision.unwrap_or(DEFAULT_FRACTIONAL_PRECISION),
            ))
        }
        ast::IntervalQualifier::Range {
            start,
            start_precision,
            end,
            end_fractional_precision,
        } => {
            let (s, e) = (rank(*start).ok_or_else(nyi)?, rank(*end).ok_or_else(nyi)?);
            if is_year_month(s) != is_year_month(e) {
                return Err(literal_error(
                    written,
                    "the interval qualifier mixes year-month and day-time fields",
                ));
            }
            if e != SECOND && end_fractional_precision.is_some() {
                return Err(literal_error(
                    written,
                    "only a SECOND field takes a fractional seconds precision",
                ));
            }
            if s >= e {
                return Err(literal_error(
                    written,
                    "the start field of an interval qualifier must be more significant than its end field",
                ));
            }
            Ok((
                (s..=e).collect(),
                start_precision.unwrap_or(DEFAULT_LEADING_PRECISION),
                end_fractional_precision.unwrap_or(DEFAULT_FRACTIONAL_PRECISION),
            ))
        }
        #[allow(unreachable_patterns)]
        _ => Err(nyi()),
    }
}

/// The interval of the literal `INTERVAL '<text>' <q>`.
fn interval(text: &str, q: &ast::IntervalQualifier) -> Result<Interval> {
    let written = format!("INTERVAL {} {}", quoted(text), qualifier_text(q));
    let (fields, leading_precision, fractional_precision) = qualifier(q, &written)?;
    let error = |why: String| literal_error(written.clone(), why);
    // The parser allows a leading precision of 1 to 9 and a fractional one of 0 to 9; an AST
    // built by hand with others is rejected.
    if !(1..=MAX_PRECISION).contains(&leading_precision) {
        return Err(error(format!(
            "the leading field precision {leading_precision} is not from 1 to {MAX_PRECISION}"
        )));
    }
    if fractional_precision > MAX_PRECISION {
        return Err(error(format!(
            "the fractional seconds precision {fractional_precision} is not from 0 to {MAX_PRECISION}"
        )));
    }
    let mismatch = || error("the interval string does not match its qualifier".to_string());

    let (negative, rest) = match text.as_bytes() {
        [b'-', rest @ ..] => (true, rest),
        [b'+', rest @ ..] => (false, rest),
        rest => (false, rest),
    };
    let mut pos = 0;
    let mut values = [0u64; 6];
    let mut nanos = 0u32;
    for (i, &field) in fields.iter().enumerate() {
        if i > 0 {
            let sep = FIELD_SEPARATORS[field];
            if rest.get(pos) != Some(&sep) {
                return Err(mismatch());
            }
            pos += 1;
        }
        let n = rest[pos..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count();
        if n == 0 {
            return Err(mismatch());
        }
        let value = rest[pos..pos + n].iter().try_fold(0u64, |v, d| {
            v.checked_mul(10)?.checked_add(u64::from(d - b'0'))
        });
        pos += n;
        let name = FIELD_NAMES[field];
        let value = if i == 0 {
            match value.filter(|v| *v < 10u64.pow(leading_precision)) {
                Some(v) => v,
                None => {
                    // The digits the value has, leading zeros aside.
                    let digits = rest[pos - n..pos]
                        .iter()
                        .skip_while(|d| **d == b'0')
                        .count();
                    // The qualifier to write: the leading field with the precision it needs,
                    // keeping a written fractional precision and a range's end field.
                    let suggested = match q {
                        ast::IntervalQualifier::Single {
                            fractional_precision: Some(s),
                            ..
                        } => format!("{name}({digits}, {s})"),
                        ast::IntervalQualifier::Range {
                            end,
                            end_fractional_precision,
                            ..
                        } => {
                            let end = rank(*end).map_or("?", |r| FIELD_NAMES[r]);
                            match end_fractional_precision {
                                Some(s) => format!("{name}({digits}) TO {end}({s})"),
                                None => format!("{name}({digits}) TO {end}"),
                            }
                        }
                        _ => format!("{name}({digits})"),
                    };
                    let fix = if digits <= MAX_PRECISION as usize {
                        format!("write {suggested} to allow {digits}")
                    } else {
                        format!("a precision allows at most {MAX_PRECISION}")
                    };
                    return Err(error(format!(
                        "the {name} field has more than {leading_precision} digits; {fix}"
                    )));
                }
            }
        } else {
            let limit = FIELD_LIMITS[field];
            match value.filter(|v| *v < limit) {
                Some(v) => v,
                None => return Err(error(format!("the {name} field must be less than {limit}"))),
            }
        };
        values[field] = value;
        if field == SECOND && rest.get(pos) == Some(&b'.') {
            pos += 1;
            let n = rest[pos..]
                .iter()
                .take_while(|b| b.is_ascii_digit())
                .count();
            if n > MAX_FRACTION_DIGITS {
                return Err(error(format!(
                    "the fraction of a second has more than {MAX_FRACTION_DIGITS} digits"
                )));
            }
            let kept = n.min(fractional_precision as usize);
            nanos = nine_digits(&rest[pos..pos + kept]);
            pos += n;
        }
    }
    if pos != rest.len() {
        return Err(mismatch());
    }

    let sign = if negative { -1 } else { 1 };
    if is_year_month(fields[0]) {
        // At most 999,999,999 years and 11 months: no overflow.
        let months = values[0] * 12 + values[1];
        Ok(Interval::from_months(sign * months as i64))
    } else {
        let [_, _, d, h, m, s] = values.map(i128::from);
        let total =
            ((d * 24 + h) * 60 + m) * 60 * 1_000_000_000 + s * 1_000_000_000 + i128::from(nanos);
        // At most 999,999,999 days and a day's nanoseconds: in range.
        Interval::from_nanos(i128::from(sign) * total)
            .ok_or_else(|| error("the interval is out of range".to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ast::DatetimeField as F;

    fn single(field: F, precision: Option<u32>, fractional: Option<u32>) -> ast::IntervalQualifier {
        ast::IntervalQualifier::Single {
            field,
            precision,
            fractional_precision: fractional,
        }
    }

    fn range(start: F, p: Option<u32>, end: F, s: Option<u32>) -> ast::IntervalQualifier {
        ast::IntervalQualifier::Range {
            start,
            start_precision: p,
            end,
            end_fractional_precision: s,
        }
    }

    const NS: i128 = 1_000_000_000;

    #[test]
    fn year_month() {
        let ym = |t, q| interval(t, &q).map(|i| i.total_months().unwrap());
        assert_eq!(ym("10", single(F::Year, None, None)).unwrap(), 120);
        assert_eq!(ym("-11", single(F::Month, None, None)).unwrap(), -11);
        assert_eq!(
            ym("+2-6", range(F::Year, None, F::Month, None)).unwrap(),
            30
        );
        assert_eq!(ym("999", single(F::Month, Some(3), None)).unwrap(), 999);
        assert!(ym("100", single(F::Month, None, None)).is_err());
        assert!(ym("100-11", range(F::Year, None, F::Month, None)).is_err());
        assert!(ym("1-12", range(F::Year, None, F::Month, None)).is_err());
        assert!(ym("1-2", single(F::Day, None, None)).is_err());
    }

    #[test]
    fn day_time() {
        let dt = |t, q| interval(t, &q).map(|i| i.total_nanos().unwrap());
        assert_eq!(
            dt("+7", single(F::Day, None, None)).unwrap(),
            7 * 86_400 * NS
        );
        assert_eq!(dt("0.5", single(F::Second, None, None)).unwrap(), NS / 2);
        // Cut to the fractional precision.
        assert_eq!(
            dt("2.123456789", single(F::Second, None, None)).unwrap(),
            2 * NS + 123_456_000
        );
        assert_eq!(
            dt("1.123456789", single(F::Second, Some(2), Some(3))).unwrap(),
            NS + 123_000_000
        );
        assert_eq!(
            dt("-10:15:30.456789", range(F::Hour, None, F::Second, None)).unwrap(),
            -((10 * 3600 + 15 * 60 + 30) * NS + 456_789_000)
        );
        assert_eq!(
            dt("999 23", range(F::Day, Some(3), F::Hour, None)).unwrap(),
            (999 * 24 + 23) * 3600 * NS
        );
        assert!(dt("1.1234567899", single(F::Second, None, None)).is_err());
        assert!(dt("100", single(F::Day, None, None)).is_err());
        assert!(dt("1 24", range(F::Day, None, F::Hour, None)).is_err());
        assert!(dt("1 23:60", range(F::Day, None, F::Minute, None)).is_err());
        assert!(dt("100:59", range(F::Hour, None, F::Minute, None)).is_err());
        assert!(dt("1:2", single(F::Hour, None, None)).is_err());
        assert!(dt("", single(F::Hour, None, None)).is_err());
        assert!(dt("1 2", range(F::Hour, None, F::Day, None)).is_err());
        assert!(dt("1-2", range(F::Year, None, F::Day, None)).is_err());
        assert!(dt("99999999999999999999999", single(F::Day, Some(9), None)).is_err());
        // Precisions the parser does not make, in an AST built by hand, are rejected. Each text
        // matches its qualifier, so that without the check the literal would be accepted (or
        // fail with another message).
        for (text, q, why) in [
            (
                "1",
                single(F::Day, Some(12), None),
                "leading field precision 12 is not from 1 to 9",
            ),
            (
                "1",
                single(F::Day, Some(0), None),
                "leading field precision 0 is not from 1 to 9",
            ),
            (
                "1",
                single(F::Year, Some(10), None),
                "leading field precision 10 is not from 1 to 9",
            ),
            (
                "1",
                single(F::Second, Some(2), Some(10)),
                "fractional seconds precision 10 is not from 0 to 9",
            ),
            (
                "1 1",
                range(F::Day, Some(10), F::Hour, None),
                "leading field precision 10 is not from 1 to 9",
            ),
            (
                "1 1:1:1",
                range(F::Day, None, F::Second, Some(12)),
                "fractional seconds precision 12 is not from 0 to 9",
            ),
            // A fractional precision on a field other than SECOND.
            (
                "1",
                single(F::Day, Some(2), Some(3)),
                "only a SECOND field takes a fractional seconds precision",
            ),
            (
                "1 1",
                range(F::Day, None, F::Hour, Some(3)),
                "only a SECOND field takes a fractional seconds precision",
            ),
        ] {
            match interval(text, &q) {
                Err(AstTransformError::Literal { error, .. }) => {
                    assert!(error.contains(why), "{q:?} '{text}': {error}")
                }
                other => panic!("{q:?} '{text}': {other:?}"),
            }
        }
        // A field too long for its precision says how to write it.
        let message = |text, q| format!("{:?}", interval(text, &q).unwrap_err());
        let m = message("100", single(F::Day, None, None));
        assert!(
            m.contains("the DAY field has more than 2 digits; write DAY(3) to allow 3"),
            "{m}"
        );
        let m = message("-0100-1", range(F::Year, None, F::Month, None));
        assert!(m.contains("write YEAR(3) TO MONTH to allow 3"), "{m}");
        let m = message("100 1:1:1.5", range(F::Day, None, F::Second, Some(3)));
        assert!(m.contains("write DAY(3) TO SECOND(3) to allow 3"), "{m}");
        let m = message("100.5", single(F::Second, Some(2), Some(3)));
        assert!(m.contains("write SECOND(3, 3) to allow 3"), "{m}");
        let m = message("1234567890", single(F::Day, Some(9), None));
        assert!(
            m.contains("more than 9 digits; a precision allows at most 9"),
            "{m}"
        );
        let err = interval("1234567890", &single(F::Day, Some(12), None)).unwrap_err();
        assert!(
            format!("{err:?}").contains("precision 12 is not from 1 to 9"),
            "{err:?}"
        );
    }

    fn name(s: &str) -> ast::CustomTypePart {
        ast::CustomTypePart::Name(ast::SymbolPrimitive {
            value: s.to_string(),
            case: ast::CaseSensitivity::CaseInsensitive,
        })
    }

    #[test]
    fn datetimes() {
        let date = [name("DATE")];
        assert_eq!(
            datetime(&date, "2024-02-29").unwrap(),
            DateTime::from_ymd(2024, NonZeroU8::new(2).unwrap(), 29)
        );
        assert!(datetime(&date, "2023-02-29").is_err());
        assert!(datetime(&date, "2023-1-1").is_err());
        let time_tz = [name("TIME"), name("WITH"), name("TIME"), name("ZONE")];
        // `==` compares the UTC time only; Debug also shows the local time and offset.
        assert_eq!(
            format!("{:?}", datetime(&time_tz, "12:30:00.5-05:30").unwrap()),
            format!(
                "{:?}",
                DateTime::from_hms_nano_tz(12, 30, 0, 500_000_000, Some(-5), Some(-30))
            )
        );
        assert!(datetime(&time_tz, "12:30:00").is_err());
        let ts = [name("TIMESTAMP")];
        assert_eq!(
            datetime(&ts, "2023-01-02 03:04:05").unwrap(),
            DateTime::from_ymdhms_nano_offset_minutes(
                2023,
                NonZeroU8::new(1).unwrap(),
                2,
                3,
                4,
                5,
                0,
                None
            )
        );
        assert!(datetime(&ts, "2023-01-02T03:04:05").is_err());
        assert!(datetime(&[name("TIME")], "24:00:00").is_err());
    }
}

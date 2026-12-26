//! `CAST(x AS <type>)` over the VM's values, with the conversions of the legacy evaluator's
//! cast (`partiql-eval`), which documents them: the two evaluators keep separate value models,
//! so each has its own cast table. Both are checked against the same cases
//! (`partiql/tests/cast_cases`). The value-model-free helpers are copies of those in
//! `partiql-eval`: the Ion number text reader `parse_number` with `radix_float`, `float`,
//! `decimal` and `digit_run`; `is_white_space`, the white space the boolean and number readers
//! trim; and `float_text`, `clip`, `length` and `MAX_PADDED_LENGTH`. Keep the two
//! in step until they move to a shared crate.
//!
//! One difference comes from the value model: a VM datetime holds microseconds, so a datetime
//! with nanoseconds, or text with them, is rounded to microseconds (half up) before it is cast
//! (`` `2017-01-02T03:04:05.123456789+01:00` `` casts to the text
//! `'2017-01-02T03:04:05.123457+01:00'`). An Ion literal the VM keeps undecoded, such as an
//! integer beyond its 96-bit decimal, fails to cast (except to `ANY`): "the Ion literal has no
//! VM value".
//!
//! The datetime choices are those of the legacy evaluator's cast: `TIMESTAMP` to `TIMESTAMP
//! WITH TIME ZONE` takes the time as UTC; a zoned datetime to an unzoned one keeps the local
//! date and time; a zoned datetime to text keeps its offset (the one deliberate difference from
//! the reference cast semantics, which write the local date and time only).

use crate::arena::Arena;
use crate::expr::datetime_value;
use crate::value::variant::alloc_str;
use crate::value::{Date, Offset, Time, Timestamp};
use crate::value::{ValueOwned, ValueRef};
use partiql_logical::Type;
use partiql_value::{DateTime, TextForm};
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use rust_decimal::{Decimal, RoundingStrategy};
use std::str::FromStr;

/// The value of `value` (decoded, no Ion variant) as a value of `t`; `Err` says why there is
/// none.
pub(crate) fn cast<'a>(
    value: ValueRef<'a>,
    t: &Type,
    arena: &'a Arena,
) -> Result<ValueRef<'a>, String> {
    match value {
        ValueRef::Null => return Ok(ValueRef::Null),
        ValueRef::Missing => return Ok(ValueRef::Missing),
        _ => {}
    }
    if matches!(value, ValueRef::Variant(..)) && *t != Type::AnyType {
        // An Ion value `lower` keeps undecoded, e.g. an integer beyond the VM's decimal.
        return Err("the Ion literal has no VM value".to_string());
    }
    let fail = || Err(format!("{} does not convert", kind(&value)));
    let string = |s: String| ValueRef::Str(alloc_str(arena, &s));
    if let ValueRef::Str(s) = value {
        let s = s.trim_matches(' ');
        let datetime = match t {
            Type::DateType => Some(DateTime::parse_date(s, TextForm::Cast)),
            Type::TimeType => Some(DateTime::parse_time(s, TextForm::Cast)),
            Type::TimestampType | Type::ZonedTimestampType => {
                Some(DateTime::parse_timestamp(s, TextForm::Cast))
            }
            _ => None,
        };
        if let Some(datetime) = datetime {
            // The datetime casts on, to drop or add the time zone
            return match datetime.as_ref().and_then(datetime_value) {
                Some(ValueOwned::Date(d)) => cast(ValueRef::Date(d), t, arena),
                Some(ValueOwned::Time(time)) => cast(ValueRef::Time(time), t, arena),
                Some(ValueOwned::Timestamp(ts)) => cast(ValueRef::Timestamp(ts), t, arena),
                _ => fail(),
            };
        }
    }
    match t {
        Type::AnyType => Ok(value),
        Type::BooleanType => match value {
            ValueRef::Bool(b) => Ok(ValueRef::Bool(b)),
            ValueRef::Str(s) => {
                match s.trim_matches(is_white_space).to_ascii_lowercase().as_str() {
                    "true" => Ok(ValueRef::Bool(true)),
                    "false" => Ok(ValueRef::Bool(false)),
                    _ => fail(),
                }
            }
            _ => match number(&value) {
                Some(Num::Int(i)) => Ok(ValueRef::Bool(i != 0)),
                Some(Num::Dec(d)) => Ok(ValueRef::Bool(!d.is_zero())),
                Some(Num::Float(f)) => Ok(ValueRef::Bool(f != 0.0)),
                None => fail(),
            },
        },
        Type::Integer2Type => to_int(&value, i16::MIN.into(), i16::MAX.into()),
        Type::Integer4Type => to_int(&value, i32::MIN.into(), i32::MAX.into()),
        Type::Integer8Type => to_int(&value, i64::MIN, i64::MAX),
        Type::DecimalType | Type::NumericType => {
            let d = match number_or_text(&value)? {
                Some(Num::Int(i)) => Decimal::from_i128(i),
                Some(Num::Dec(d)) => Some(d),
                Some(Num::Float(f)) if f.is_nan() => return Err("NaN has no DECIMAL value".into()),
                Some(Num::Float(f)) => Decimal::from_f64(f),
                None => return text_null(&value).map_or_else(fail, Ok),
            };
            let d = d.ok_or_else(|| "the number is out of the range of DECIMAL".to_string())?;
            Ok(ValueRef::Decimal(d.round_dp_with_strategy(
                0,
                RoundingStrategy::MidpointAwayFromZero,
            )))
        }
        Type::RealType | Type::DoublePrecisionType => {
            let f = match number_or_text(&value)? {
                Some(Num::Int(i)) => i as f64,
                Some(Num::Dec(d)) => d.to_f64().unwrap_or(f64::NAN),
                Some(Num::Float(f)) => f,
                None => return text_null(&value).map_or_else(fail, Ok),
            };
            if matches!(t, Type::RealType) {
                if f.is_finite() && f.abs() > f64::from(f32::MAX) {
                    return Err("the number is out of the range of REAL".to_string());
                }
                Ok(ValueRef::F64(f64::from(f as f32)))
            } else {
                Ok(ValueRef::F64(f))
            }
        }
        Type::StringType => match text(&value) {
            Some(Text::Borrowed(s)) => Ok(ValueRef::Str(s)),
            Some(Text::Owned(s)) => Ok(string(s)),
            None => fail(),
        },
        Type::CharacterVaryingType(n) => match text(&value) {
            Some(s) => Ok(string(s.as_str().chars().take(length(*n)).collect())),
            None => fail(),
        },
        Type::CharacterType(n) => match text(&value) {
            Some(s) => {
                let n = length(*n);
                if n > MAX_PADDED_LENGTH {
                    return Err(format!(
                        "a CHAR longer than {MAX_PADDED_LENGTH} characters is not supported"
                    ));
                }
                let mut s: String = s.as_str().chars().take(n).collect();
                let pad = n - s.chars().count();
                s.extend(std::iter::repeat_n(' ', pad));
                Ok(string(s))
            }
            None => fail(),
        },
        Type::DateType => match value {
            ValueRef::Date(d) => Ok(ValueRef::Date(d)),
            ValueRef::Timestamp(ts) => Ok(ValueRef::Date(ts.local().0)),
            _ => fail(),
        },
        Type::TimeType => match value {
            ValueRef::Time(t) => Ok(ValueRef::Time(local_time(t))),
            ValueRef::Timestamp(ts) => Ok(ValueRef::Time(local_time(ts.local().1))),
            _ => fail(),
        },
        Type::TimestampType => match value {
            ValueRef::Date(d) => midnight(d, Offset::NONE),
            ValueRef::Timestamp(ts) => {
                let (date, time) = ts.local();
                Timestamp::from_local(date, local_time(time), Offset::NONE, ts.precision())
                    .map(ValueRef::Timestamp)
                    .ok_or_else(|| "the timestamp is out of range".to_string())
            }
            _ => fail(),
        },
        Type::ZonedTimestampType => match value {
            ValueRef::Date(d) => midnight(d, utc()),
            ValueRef::Timestamp(ts) if ts.offset().get().is_some() => Ok(value),
            ValueRef::Timestamp(ts) => {
                let (date, time) = ts.local();
                let time = Time::from_parts(time.micros(), utc(), time.precision())
                    .ok_or_else(|| "the time is out of range".to_string())?;
                Timestamp::from_local(date, time, utc(), ts.precision())
                    .map(ValueRef::Timestamp)
                    .ok_or_else(|| "the timestamp is out of range".to_string())
            }
            _ => fail(),
        },
        Type::ListType => match value {
            ValueRef::List(l) | ValueRef::Bag(l) => Ok(ValueRef::List(l)),
            _ => fail(),
        },
        Type::BagType => match value {
            ValueRef::List(l) | ValueRef::Bag(l) => Ok(ValueRef::Bag(l)),
            _ => fail(),
        },
        Type::StructType | Type::TupleType => match value {
            ValueRef::Tuple(_) => Ok(value),
            _ => fail(),
        },
        other => Err(format!("there is no cast to {other:?}")),
    }
}

fn utc() -> Offset {
    Offset::minutes(0).expect("a zero offset")
}

/// A time without its time zone.
fn local_time(t: Time) -> Time {
    Time::from_parts(t.micros(), Offset::NONE, t.precision()).expect("the same time of day")
}

fn midnight<'a>(d: Date, offset: Offset) -> Result<ValueRef<'a>, String> {
    let time = Time::from_parts(0, offset, 0).expect("midnight");
    Timestamp::from_local(d, time, offset, 0)
        .map(ValueRef::Timestamp)
        .ok_or_else(|| "the timestamp is out of range".to_string())
}

/// The length of a `CHAR` or `VARCHAR`: 1 when none is written.
fn length(n: Option<u32>) -> usize {
    n.map_or(1, |n| n as usize)
}

fn kind(value: &ValueRef<'_>) -> &'static str {
    match value {
        ValueRef::Bool(_) => "a boolean",
        ValueRef::I64(_) | ValueRef::F64(_) | ValueRef::Decimal(_) => "the number",
        ValueRef::Str(_) => "the text",
        ValueRef::Bytes(_) => "a blob",
        ValueRef::Date(_) | ValueRef::Time(_) | ValueRef::Timestamp(_) => "the datetime",
        ValueRef::List(_) => "a list",
        ValueRef::Bag(_) => "a bag",
        ValueRef::Tuple(_) => "a struct",
        _ => "the value",
    }
}

/// A number read from a value.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Num {
    Int(i128),
    Dec(Decimal),
    Float(f64),
}

/// The number a boolean or number is (a boolean is 1 or 0); `None` for other values.
fn number(value: &ValueRef<'_>) -> Option<Num> {
    match *value {
        ValueRef::Bool(b) => Some(Num::Int(i128::from(b))),
        ValueRef::I64(i) => Some(Num::Int(i128::from(i))),
        ValueRef::Decimal(d) => Some(Num::Dec(d)),
        ValueRef::F64(f) => Some(Num::Float(f)),
        _ => None,
    }
}

/// As [`number`], and text read as a number; `None` for other values and for text that is
/// Ion's `null` (see [`text_null`]).
fn number_or_text(value: &ValueRef<'_>) -> Result<Option<Num>, String> {
    match value {
        ValueRef::Str(s) => match parse_number(s) {
            Some(Some(n)) => Ok(Some(n)),
            Some(None) => Ok(None),
            None => Err(format!("the text '{}' is not a number", clip(s))),
        },
        _ => Ok(number(value)),
    }
}

/// NULL for text that reads as Ion's `null`.
fn text_null<'a>(value: &ValueRef<'_>) -> Option<ValueRef<'a>> {
    match value {
        ValueRef::Str(s) if matches!(parse_number(s), Some(None)) => Some(ValueRef::Null),
        _ => None,
    }
}

fn to_int<'a>(value: &ValueRef<'_>, min: i64, max: i64) -> Result<ValueRef<'a>, String> {
    let i: Option<i128> = match number_or_text(value)? {
        Some(Num::Int(i)) => Some(i),
        Some(Num::Dec(d)) => d
            .round_dp_with_strategy(0, RoundingStrategy::MidpointNearestEven)
            .to_i128(),
        Some(Num::Float(f)) => {
            let r = f.round_ties_even();
            (r.is_finite() && r.abs() < 1e30).then_some(r as i128)
        }
        None => {
            return match text_null(value) {
                Some(v) => Ok(v),
                None => Err(format!("{} does not convert", kind(value))),
            }
        }
    };
    match i {
        Some(i) if (i128::from(min)..=i128::from(max)).contains(&i) => Ok(ValueRef::I64(i as i64)),
        _ => Err("the number is out of the range of the type".to_string()),
    }
}

/// The text of a value cast to a character string.
enum Text<'a> {
    Borrowed(&'a str),
    Owned(String),
}

impl Text<'_> {
    fn as_str(&self) -> &str {
        match self {
            Text::Borrowed(s) => s,
            Text::Owned(s) => s,
        }
    }
}

/// The text of a value cast to a character string; `None` for a value that has none.
fn text<'a>(value: &ValueRef<'a>) -> Option<Text<'a>> {
    Some(Text::Owned(match *value {
        ValueRef::Str(s) => return Some(Text::Borrowed(s)),
        ValueRef::Bool(b) => b.to_string(),
        ValueRef::I64(i) => i.to_string(),
        ValueRef::Decimal(d) => d.to_string(),
        ValueRef::F64(f) => float_text(f),
        ValueRef::Date(d) => date_text(d),
        ValueRef::Time(t) => format!("{}{}", time_text(t), offset_text(t.offset())),
        ValueRef::Timestamp(ts) => {
            let (date, time) = ts.local();
            format!(
                "{}T{}{}",
                date_text(date),
                time_text(time),
                offset_text(ts.offset())
            )
        }
        _ => return None,
    }))
}

/// A time zone: nothing for none, `Z` for UTC, else `+HH:MM` or `-HH:MM`.
fn offset_text(offset: Offset) -> String {
    match offset.get() {
        None => String::new(),
        Some(0) => "Z".to_string(),
        Some(minutes) => {
            let sign = if minutes < 0 { '-' } else { '+' };
            let m = minutes.unsigned_abs();
            format!("{sign}{:02}:{:02}", m / 60, m % 60)
        }
    }
}

fn date_text(d: Date) -> String {
    let (year, month, day) = d.ymd();
    format!("{year:04}-{month:02}-{day:02}")
}

/// `HH:MM:SS`, with the fraction of a second when it is not 0, without trailing zeros.
fn time_text(t: Time) -> String {
    let (hour, minute, second, micros) = t.hms_micro();
    let mut s = format!("{hour:02}:{minute:02}:{second:02}");
    if micros != 0 {
        let frac = format!("{micros:06}");
        s.push('.');
        s.push_str(frac.trim_end_matches('0'));
    }
    s
}

/// A float as text that reads back as it (`nan`, `+inf` and `-inf` as in Ion).
fn float_text(f: f64) -> String {
    if f.is_nan() {
        "nan".to_string()
    } else if f.is_infinite() {
        if f > 0.0 { "+inf" } else { "-inf" }.to_string()
    } else {
        format!("{f:?}")
    }
}

/// The longest `CHAR(n)` a cast pads to: a longer one fails, rather than allocate gigabytes
/// for each value.
const MAX_PADDED_LENGTH: usize = 1 << 20;

fn clip(s: &str) -> String {
    const MAX: usize = 32;
    if s.chars().count() > MAX {
        format!("{}...", s.chars().take(MAX).collect::<String>())
    } else {
        s.to_string()
    }
}

/// Text read as a number (see the module documentation): `Some(Some(n))` for a number,
/// `Some(None)` for Ion's `null`, `None` for text that is no number.
fn parse_number(text: &str) -> Option<Option<Num>> {
    let t = text.trim_matches(is_white_space);
    if let Some(suffix) = t.strip_prefix("null") {
        const TYPES: [&str; 14] = [
            "",
            ".null",
            ".bool",
            ".int",
            ".float",
            ".decimal",
            ".timestamp",
            ".string",
            ".symbol",
            ".blob",
            ".clob",
            ".struct",
            ".list",
            ".sexp",
        ];
        return TYPES.contains(&suffix).then_some(None);
    }
    match t {
        "nan" => return Some(Some(Num::Float(f64::NAN))),
        "+inf" => return Some(Some(Num::Float(f64::INFINITY))),
        "-inf" => return Some(Some(Num::Float(f64::NEG_INFINITY))),
        _ => {}
    }
    let (negative, body) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    let radix = |prefix_lower: &str, prefix_upper: &str| {
        body.strip_prefix(prefix_lower)
            .or_else(|| body.strip_prefix(prefix_upper))
    };
    for (lower, upper, base) in [("0x", "0X", 16), ("0b", "0B", 2)] {
        if let Some(digits) = radix(lower, upper) {
            let digits = digit_run(digits, base)?;
            let n = match i128::from_str_radix(&digits, base) {
                Ok(n) => Num::Int(if negative { -n } else { n }),
                // Beyond the range of `i128`: the nearest float, as for decimal digits.
                Err(_) => {
                    let f = radix_float(&digits, base)?;
                    Num::Float(if negative { -f } else { f })
                }
            };
            return Some(Some(n));
        }
    }
    // Integer digits, then an optional fraction, then an optional `d` or `e` exponent.
    let end = body.find(['.', 'd', 'D', 'e', 'E']).unwrap_or(body.len());
    let int = digit_run(&body[..end], 10)?;
    let mut rest = &body[end..];
    let mut frac = None;
    if let Some(r) = rest.strip_prefix('.') {
        let end = r.find(['d', 'D', 'e', 'E']).unwrap_or(r.len());
        frac = Some(if end == 0 {
            String::new()
        } else {
            digit_run(&r[..end], 10)?
        });
        rest = &r[end..];
    }
    let sign = if negative { "-" } else { "" };
    let exponent = |e: &str| -> Option<i64> {
        let digits = e.strip_prefix(['+', '-']).unwrap_or(e);
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        e.parse::<i64>().ok()
    };
    if let Some(e) = rest.strip_prefix(['e', 'E']) {
        exponent(e)?;
        let frac = frac.map(|f| format!(".{f}")).unwrap_or_default();
        return float(&format!("{sign}{int}{frac}e{e}")).map(|f| Some(Num::Float(f)));
    }
    if let Some(e) = rest.strip_prefix(['d', 'D']) {
        let exp = exponent(e)?;
        let frac = frac.unwrap_or_default();
        let scale = i64::try_from(frac.len()).ok()?.checked_sub(exp)?;
        // A decimal beyond the range or the digits of `Decimal` is read as the nearest float.
        return decimal(&format!("{sign}{int}{frac}"), scale)
            .map(Num::Dec)
            .or_else(|| {
                let frac = if frac.is_empty() {
                    frac
                } else {
                    format!(".{frac}")
                };
                float(&format!("{sign}{int}{frac}e{exp}")).map(Num::Float)
            })
            .map(Some);
    }
    if !rest.is_empty() {
        return None;
    }
    // An integer or decimal beyond the range or the digits of `i128` or `Decimal` is read as
    // the nearest float.
    let number = match &frac {
        None => i128::from_str(&format!("{sign}{int}")).ok().map(Num::Int),
        Some(frac) => decimal(&format!("{sign}{int}{frac}"), frac.len() as i64).map(Num::Dec),
    };
    let frac = frac.map(|f| format!(".{f}")).unwrap_or_default();
    number
        .or_else(|| float(&format!("{sign}{int}{frac}")).map(Num::Float))
        .map(Some)
}

/// The float nearest the hexadecimal or binary `digits` (`base` 16 or 2), if it is finite. The
/// digits are written out in decimal for [`float`] to round; digits beyond the range of a
/// float are no number, so at most some 1024 bits are converted.
fn radix_float(digits: &str, base: u32) -> Option<f64> {
    const LIMB: u64 = 1_000_000_000;
    let digits = digits.trim_start_matches('0');
    let bits = if base == 16 { 4 } else { 1 };
    if digits.len().saturating_mul(bits) > 1024 + 4 {
        return None;
    }
    // The value in base 10^9, least significant limb first.
    let mut limbs: Vec<u64> = vec![0];
    for c in digits.chars() {
        let mut carry = u64::from(c.to_digit(base)?);
        for limb in &mut limbs {
            let v = *limb * u64::from(base) + carry;
            *limb = v % LIMB;
            carry = v / LIMB;
        }
        while carry > 0 {
            limbs.push(carry % LIMB);
            carry /= LIMB;
        }
    }
    let mut text = limbs.last().copied().unwrap_or(0).to_string();
    for limb in limbs.iter().rev().skip(1) {
        text.push_str(&format!("{limb:09}"));
    }
    float(&text)
}

/// The float of `text`, if it is finite: text beyond the range of a float is no number.
fn float(text: &str) -> Option<f64> {
    f64::from_str(text).ok().filter(|f| f.is_finite())
}

/// The white space around text read as a boolean or a number: Ion's.
fn is_white_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c')
}

/// The decimal `digits` (a signed integer) times 10 to the power `-scale`.
fn decimal(digits: &str, scale: i64) -> Option<Decimal> {
    let d = Decimal::from_str(digits).ok()?;
    if d.is_zero() {
        return Some(Decimal::ZERO);
    }
    if (0..=28).contains(&scale) {
        let mut d = d;
        d.set_scale(scale as u32).ok()?;
        Some(d)
    } else if (-28..0).contains(&scale) {
        // A non-zero decimal times 10 to the 29th or more is beyond the range of `Decimal`, and
        // one with more than 28 fractional digits beyond its digits: both read as a float.
        let ten = Decimal::from(10);
        (0..-scale).try_fold(d, |acc, _| acc.checked_mul(ten))
    } else {
        None
    }
}

/// The digits of `s` in `base`, without the single `_` that may separate two of them; `None`
/// when `s` is empty or has other characters.
fn digit_run(s: &str, base: u32) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    let mut prev_digit = false;
    for c in s.chars() {
        if c.is_digit(base) {
            out.push(c);
            prev_digit = true;
        } else if c == '_' && prev_digit {
            prev_digit = false;
        } else {
            return None;
        }
    }
    (prev_digit && !out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn number_text() {
        assert_eq!(parse_number("-0x0A"), Some(Some(Num::Int(-10))));
        assert_eq!(
            parse_number("0.5"),
            Some(Some(Num::Dec(Decimal::new(5, 1))))
        );
        assert_eq!(parse_number("null"), Some(None));
        for bad in ["", "00xA", "1__0", ".5", "1e"] {
            assert_eq!(parse_number(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn an_ion_value_the_vm_cannot_hold_fails_with_a_reason() {
        let arena = Arena::default();
        let big = ValueRef::Variant(
            b"170141183460469231731687303715884105727",
            crate::value::variant::ION,
        );
        let why = cast(big, &Type::DoublePrecisionType, &arena).expect_err("fails");
        assert_eq!(why, "the Ion literal has no VM value");
    }

    #[test]
    fn nan_has_no_decimal() {
        let arena = Arena::default();
        let why = cast(ValueRef::F64(f64::NAN), &Type::DecimalType, &arena).expect_err("fails");
        assert_eq!(why, "NaN has no DECIMAL value");
    }

    #[test]
    fn datetimes() {
        let arena = Arena::default();
        let date = Date::from_ymd(2020, 1, 2).unwrap();
        let time = |offset| Time::from_hms_micro(3, 4, 5, 120_000, offset, 6).unwrap();
        let ts = |offset| Timestamp::from_local(date, time(offset), offset, 6).unwrap();
        let utc = utc();
        let ok = |v, t: Type| cast(v, &t, &arena).expect("casts");
        let text = |v: ValueRef<'_>| match v {
            ValueRef::Str(s) => s.to_string(),
            other => panic!("{other:?}"),
        };
        assert!(matches!(ok(ValueRef::Date(date), Type::DateType), ValueRef::Date(d) if d == date));
        assert!(
            matches!(ok(ValueRef::Timestamp(ts(Offset::NONE)), Type::DateType), ValueRef::Date(d) if d == date)
        );
        assert!(
            matches!(ok(ValueRef::Timestamp(ts(utc)), Type::TimeType), ValueRef::Time(t) if t == time(Offset::NONE))
        );
        assert!(
            matches!(ok(ValueRef::Timestamp(ts(utc)), Type::TimestampType), ValueRef::Timestamp(t) if t == ts(Offset::NONE))
        );
        assert!(
            matches!(ok(ValueRef::Timestamp(ts(Offset::NONE)), Type::ZonedTimestampType), ValueRef::Timestamp(t) if t == ts(utc))
        );
        match ok(ValueRef::Date(date), Type::TimestampType) {
            ValueRef::Timestamp(t) => assert_eq!(t.local().1.micros(), 0),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            text(ok(ValueRef::Date(date), Type::StringType)),
            "2020-01-02"
        );
        assert_eq!(
            text(ok(ValueRef::Time(time(Offset::NONE)), Type::StringType)),
            "03:04:05.12"
        );
        assert_eq!(
            text(ok(ValueRef::Timestamp(ts(utc)), Type::StringType)),
            "2020-01-02T03:04:05.12Z"
        );
        assert_eq!(
            text(ok(ValueRef::Timestamp(ts(Offset::NONE)), Type::StringType)),
            "2020-01-02T03:04:05.12"
        );
        for (v, t) in [
            (ValueRef::Time(time(Offset::NONE)), Type::DateType),
            (ValueRef::Date(date), Type::TimeType),
            (ValueRef::Str("2020-13-02"), Type::DateType),
        ] {
            assert!(cast(v, &t, &arena).is_err(), "{v:?} to {t:?}");
        }
    }

    #[test]
    fn fraction_of_text() {
        let arena = Arena::new(1024);
        let text = |s: &'static str, t: Type| {
            let datetime = cast(ValueRef::Str(s), &t, &arena).expect("casts");
            match cast(datetime, &Type::StringType, &arena) {
                Ok(ValueRef::Str(s)) => s,
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(text("03:04:05.1234565", Type::TimeType), "03:04:05.123457");
        assert_eq!(text("03:04:05.1234564", Type::TimeType), "03:04:05.123456");
        assert_eq!(
            text("2020-12-31 23:59:59.9999999", Type::TimestampType),
            "2021-01-01T00:00:00"
        );
        // A time cannot carry into the next day, so it is cut.
        assert_eq!(text("23:59:59.9999999", Type::TimeType), "23:59:59.999999");
    }
}

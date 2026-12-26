//! `CAST(x AS <type>)`.
//!
//! A cast of NULL is NULL and of MISSING is MISSING; a cast to `ANY` is its operand; an Ion
//! literal is cast as the value it holds. Otherwise the operand converts as follows, and a value
//! that does not convert (`CAST('a' AS INT)`, `CAST(40000 AS SMALLINT)`, `CAST([1] AS INT)`)
//! fails: the result is MISSING, and in strict mode an error.
//! - to `BOOL`: a boolean; a number is `true` unless it is 0 (so NaN is `true`); the text
//!   `true` or `false`, in any case, with Ion's white space around it.
//! - to `SMALLINT`, `INT` and `BIGINT`: a number in the range of the type (16, 32 and 64 bits),
//!   rounded half to even (`CAST(2.5 AS INT)` is 2); a boolean is 1 or 0; text is read as a
//!   number first, float text as a float (`CAST('2e1' AS INT)` is 20).
//! - to `DECIMAL` and `NUMERIC`: a number, rounded half away from zero to scale 0. Without a
//!   precision and scale the target is `DECIMAL(38, 0)`, as in the reference cast semantics,
//!   which round a decimal to its scale half away from zero (`CAST(1.5 AS DECIMAL)` is 2);
//!   only the integer types round half to even, as the conformance cases pin. The value must
//!   fit this evaluator's decimal, 96 bits (about 28 digits; ``CAST(`1e29` AS DECIMAL)`` fails),
//!   less than the 38 digits of `DECIMAL(38, 0)`.
//! - to `REAL` (32 bits; `FLOAT` is `REAL`) and `DOUBLE PRECISION`: a number in the range of
//!   the type, rounded to the nearest value of the type.
//! - to `STRING`, `VARCHAR(n)` and `CHAR(n)`: text as is, a boolean, number or datetime as
//!   text (a float that is not finite as `nan`, `+inf` or `-inf`, a datetime in ISO 8601 with
//!   its UTC offset if it has one); `VARCHAR(n)` keeps the first `n` characters, `CHAR(n)` also
//!   pads to `n` with spaces. A `CHAR(n)` with `n` over 1048576 (2^20 characters) fails:
//!   this bounds the text one cast builds, per value (a query that casts many rows to a large
//!   `CHAR` still builds that much text per row). Without a length both have length 1
//!   (`CAST('abc' AS VARCHAR)` is `'a'`; write `STRING` for text of any length). SQL gives an
//!   omitted `CHAR` length as 1 but requires a `VARCHAR` length, so length 1 for `VARCHAR` is an
//!   implementation-defined choice: it is the default length of both types in the reference
//!   typing results.
//! - to `DATE`, `TIME`, `TIMESTAMP` and `TIMESTAMP WITH TIME ZONE`: a datetime that has the
//!   parts of the target (a date as the midnight that starts it); text that is a date, a time or
//!   a timestamp, as described below.
//! - to `LIST` and `BAG`: a list or a bag; to `STRUCT` and `TUPLE`: a struct.
//!
//! SQL leaves casts between zoned and unzoned datetimes to the implementation (using the
//! session time zone). With no session time zone here, these choices are made, as in the
//! reference cast semantics unless said otherwise:
//! - `TIMESTAMP` (and `DATE`) to `TIMESTAMP WITH TIME ZONE` takes the time as UTC;
//! - `TIMESTAMP WITH TIME ZONE` to `TIMESTAMP`, `TIME` or `DATE` keeps the local date and time
//!   and drops the offset;
//! - a zoned datetime to text keeps its offset (`2020-01-02T03:04:05+01:00`). This differs on
//!   purpose from the reference, which writes the local date and time only: the text then
//!   names one instant.
//!
//! Text casts to a datetime by SQL:2023 part 2, 6.13 GR 14, 16, 18 and 19: the spaces around it are
//! trimmed, and it is what the quotes of a literal of the target type can hold, `YYYY-MM-DD`,
//! `hh:mm:ss[.f]` or both with a space between, where a time may have an offset. Text that is not
//! one, such as `'2023-02-29'`, does not convert (22007 in SQL). These are choices made here:
//! - `T` is accepted between the date and the time, and `Z` for `+00:00`. SQL has neither, but a
//!   datetime cast to text has both, so the text casts back.
//! - The years are 1 to 9999, as in SQL, though a literal takes the year 0. The offset can be `-00:00`, which is
//!   `+00:00`, though a literal does not take it. `$.date()` and the like do the same for JSON text.
//! - The fraction of a second is kept to nanoseconds, and later digits are dropped. `partiql-vm`
//!   rounds it to microseconds. SQL leaves the rounding to the implementation (IA002). By 6.1 SR
//!   38, a `TIME` without a precision has no fraction and a `TIMESTAMP` has 6 digits, but these
//!   types keep the fraction in every cast here.
//! - An offset is dropped for a target without a time zone, which keeps the local time (GR 16 c
//!   and 18 f). A `TIMESTAMP WITH TIME ZONE` from text without an offset takes it as UTC, since
//!   there is no session time zone (GR 19 e).
//! - A whole literal as text, `'DATE ''2020-01-02'''`, does not convert.
//!
//! Text reads as a number as Ion number text, with leading zeros allowed, after Ion's white space
//! around it (as for a boolean) is trimmed: an optional sign;
//! digits, `0x` hexadecimal or `0b` binary digits, each run may have single `_` between digits;
//! an optional fraction and `d` exponent (a decimal) or an `e` exponent (a float); `nan`,
//! `+inf`, `-inf`; and Ion's `null`, `null.int`, ... which read as NULL for a number target
//! (to `BOOL` such text fails, and to a text type it stays text). A number beyond the
//! range or the digits of a 128-bit integer or a decimal reads as the nearest float, and one
//! beyond the range of a float is no number.

use crate::error::EvaluationError;
use crate::eval::expr::EvalExpr;
use crate::eval::EvalContext;
use partiql_json::{feature, JsonError};

use partiql_logical::Type;
use partiql_value::datum::{DatumLower, RefTupleView};
use partiql_value::{Bag, DateTime, List, TextForm, Value};
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use rust_decimal::{Decimal, RoundingStrategy};
use std::borrow::Cow;
use std::fmt::Debug;
use std::str::FromStr;

/// Represents a `PartiQL` evaluation `CAST` operator, e.g. `CAST(a AS INT)`.
#[derive(Debug)]
pub(crate) struct EvalCastExpr {
    pub(crate) expr: Box<dyn EvalExpr>,
    pub(crate) as_type: Type,
    pub(crate) strict: bool,
}

impl EvalExpr for EvalCastExpr {
    fn evaluate<'a, 'c, 'o>(
        &'a self,
        bindings: &'a dyn RefTupleView<'a, Value>,
        ctx: &'c dyn EvalContext,
    ) -> Cow<'o, Value>
    where
        'c: 'a,
        'a: 'o,
    {
        let value = self.expr.evaluate(bindings, ctx);
        // RFC 0107's CAST table: only a value of type JSON casts to JSON, unchanged, and a value of type JSON casts
        // to nothing else (SQL:2023 §6.13). Lowering refuses the casts whose types it knows; here the type is known
        // only at runtime. Any other cast into or out of JSON is UNDEFINED_CAST: MISSING in permissive mode and an
        // error in strict mode. An Ion value to JSON is allowed by the RFC, but its mapping is not decided yet, so
        // it is FEATURE_NOT_SUPPORTED, fatal.
        let json_target = self.as_type == Type::JsonType;
        match (value.as_ref(), json_target) {
            (Value::Null | Value::Missing, true) => return value,
            (Value::Json(_), true) => return value,
            (Value::Variant(_), true) => {
                if !ctx.has_fatal_error() {
                    ctx.add_error(EvaluationError::Json(JsonError::not_supported(
                        feature::CAST_ION_TO_JSON,
                    )));
                }
                return Cow::Owned(Value::Missing);
            }
            (_, true) | (Value::Json(_), false) => {
                if self.strict {
                    ctx.add_error(EvaluationError::Json(JsonError::undefined_cast(
                        value_type_name(value.as_ref()),
                        self.as_type.name(),
                    )));
                }
                return Cow::Owned(Value::Missing);
            }
            _ => {}
        }
        match cast(&value, &self.as_type) {
            Ok(v) => Cow::Owned(v),
            Err(why) => {
                if self.strict {
                    // A failed cast of user data is reported as `IllegalState` (shown as
                    // "Illegal State: CAST to INT: ..."), for want of an `EvaluationError`
                    // variant for data errors; such a variant is a follow-up.
                    ctx.add_error(EvaluationError::IllegalState(format!(
                        "CAST to {}: {why}",
                        self.as_type.name()
                    )));
                }
                Cow::Owned(Value::Missing)
            }
        }
    }
}

/// Whether a cast to `t` can be planned: there is no cast to NULL or MISSING.
pub(crate) fn is_cast_target(t: &Type) -> bool {
    !matches!(t, Type::NullType | Type::MissingType)
}

/// The name of `value`'s type, for messages that must not show the value itself. Every error
/// that names a value's type uses it, with the names [`Type::name`] gives the cast targets.
pub(crate) fn value_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "NULL",
        Value::Missing => "MISSING",
        Value::Boolean(_) => "BOOL",
        Value::Integer(_) => "INT",
        Value::Real(_) => "DOUBLE PRECISION",
        Value::Decimal(_) => "DECIMAL",
        Value::String(_) => "STRING",
        Value::Blob(_) => "BLOB",
        Value::DateTime(dt) => datetime_type_name(dt),
        Value::Interval(_) => "INTERVAL",
        Value::List(_) => "LIST",
        Value::Bag(_) => "BAG",
        Value::Tuple(_) => "STRUCT",
        Value::Graph(_) => "GRAPH",
        Value::Variant(_) => "VARIANT",
        Value::Json(_) => "JSON",
        _ => "VALUE",
    }
}

/// As [`value_type_name`], for a datetime.
pub(crate) fn datetime_type_name(dt: &DateTime) -> &'static str {
    match dt {
        DateTime::Date(_) => "DATE",
        DateTime::Time(_) => "TIME",
        DateTime::TimeWithTz(..) => "TIME WITH TIME ZONE",
        DateTime::Timestamp(_) => "TIMESTAMP",
        DateTime::TimestampWithTz(_) => "TIMESTAMP WITH TIME ZONE",
        _ => "DATETIME",
    }
}

/// The value of `value` as a value of `t`; `Err` says why there is none.
fn cast(value: &Value, t: &Type) -> Result<Value, String> {
    let value = value
        .lower()
        .map_err(|e| format!("the Ion literal cannot be read: {e:?}"))?;
    let value = value.as_ref();
    match value {
        Value::Null => return Ok(Value::Null),
        Value::Missing => return Ok(Value::Missing),
        _ => {}
    }
    let fail = || Err(format!("{} does not convert", kind(value)));
    if let Value::String(s) = value {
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
            return datetime.map_or_else(fail, |datetime| cast(&datetime.into(), t));
        }
    }
    match t {
        Type::AnyType => Ok(value.clone()),
        Type::BooleanType => match value {
            Value::Boolean(b) => Ok(Value::Boolean(*b)),
            Value::String(s) => {
                match s.trim_matches(is_white_space).to_ascii_lowercase().as_str() {
                    "true" => Ok(Value::Boolean(true)),
                    "false" => Ok(Value::Boolean(false)),
                    _ => fail(),
                }
            }
            _ => match number(value) {
                Some(Num::Int(i)) => Ok(Value::Boolean(i != 0)),
                Some(Num::Dec(d)) => Ok(Value::Boolean(!d.is_zero())),
                Some(Num::Float(f)) => Ok(Value::Boolean(f != 0.0)),
                None => fail(),
            },
        },
        Type::Integer2Type => to_int(value, i16::MIN.into(), i16::MAX.into()),
        Type::Integer4Type => to_int(value, i32::MIN.into(), i32::MAX.into()),
        Type::Integer8Type => to_int(value, i64::MIN, i64::MAX),
        Type::DecimalType | Type::NumericType => {
            let d = match number_or_text(value)? {
                Some(Num::Int(i)) => Decimal::from_i128(i),
                Some(Num::Dec(d)) => Some(d),
                Some(Num::Float(f)) if f.is_nan() => return Err("NaN has no DECIMAL value".into()),
                Some(Num::Float(f)) => Decimal::from_f64(f),
                None => return text_null(value).map_or_else(fail, Ok),
            };
            let d = d.ok_or_else(|| "the number is out of the range of DECIMAL".to_string())?;
            Ok(Value::from(d.round_dp_with_strategy(
                0,
                RoundingStrategy::MidpointAwayFromZero,
            )))
        }
        Type::RealType | Type::DoublePrecisionType => {
            let f = match number_or_text(value)? {
                Some(Num::Int(i)) => i as f64,
                Some(Num::Dec(d)) => d.to_f64().unwrap_or(f64::NAN),
                Some(Num::Float(f)) => f,
                None => return text_null(value).map_or_else(fail, Ok),
            };
            if matches!(t, Type::RealType) {
                if f.is_finite() && f.abs() > f64::from(f32::MAX) {
                    return Err("the number is out of the range of REAL".to_string());
                }
                Ok(Value::from(f64::from(f as f32)))
            } else {
                Ok(Value::from(f))
            }
        }
        Type::StringType => text(value).map(Value::from).map_or_else(fail, Ok),
        Type::CharacterVaryingType(n) => match text(value) {
            Some(s) => Ok(Value::from(s.chars().take(length(*n)).collect::<String>())),
            None => fail(),
        },
        Type::CharacterType(n) => match text(value) {
            Some(s) => {
                let n = length(*n);
                if n > MAX_PADDED_LENGTH {
                    return Err(format!(
                        "a CHAR longer than {MAX_PADDED_LENGTH} characters is not supported"
                    ));
                }
                let mut s: String = s.chars().take(n).collect();
                let pad = n - s.chars().count();
                s.extend(std::iter::repeat_n(' ', pad));
                Ok(Value::from(s))
            }
            None => fail(),
        },
        Type::DateType => match value {
            Value::DateTime(dt) => match dt.as_ref() {
                DateTime::Date(d) => Ok(DateTime::Date(*d).into()),
                DateTime::Timestamp(ts) => Ok(DateTime::Date(ts.date()).into()),
                DateTime::TimestampWithTz(ts) => Ok(DateTime::Date(ts.date()).into()),
                _ => fail(),
            },
            _ => fail(),
        },
        Type::TimeType => match value {
            Value::DateTime(dt) => match dt.as_ref() {
                DateTime::Time(t) => Ok(DateTime::Time(*t).into()),
                DateTime::TimeWithTz(t, _) => Ok(DateTime::Time(*t).into()),
                DateTime::Timestamp(ts) => Ok(DateTime::Time(ts.time()).into()),
                DateTime::TimestampWithTz(ts) => Ok(DateTime::Time(ts.time()).into()),
                _ => fail(),
            },
            _ => fail(),
        },
        Type::TimestampType => match value {
            Value::DateTime(dt) => match dt.as_ref() {
                DateTime::Date(d) => Ok(DateTime::Timestamp(d.midnight()).into()),
                DateTime::Timestamp(ts) => Ok(DateTime::Timestamp(*ts).into()),
                DateTime::TimestampWithTz(ts) => {
                    Ok(DateTime::Timestamp(ts.date().with_time(ts.time())).into())
                }
                _ => fail(),
            },
            _ => fail(),
        },
        Type::ZonedTimestampType => match value {
            Value::DateTime(dt) => match dt.as_ref() {
                DateTime::Date(d) => {
                    Ok(DateTime::TimestampWithTz(d.midnight().assume_utc()).into())
                }
                DateTime::Timestamp(ts) => Ok(DateTime::TimestampWithTz(ts.assume_utc()).into()),
                DateTime::TimestampWithTz(ts) => Ok(DateTime::TimestampWithTz(*ts).into()),
                _ => fail(),
            },
            _ => fail(),
        },
        Type::ListType => match value {
            Value::List(l) => Ok(Value::List(l.clone())),
            Value::Bag(b) => Ok(Value::from(List::from(
                b.iter().cloned().collect::<Vec<_>>(),
            ))),
            _ => fail(),
        },
        Type::BagType => match value {
            Value::Bag(b) => Ok(Value::Bag(b.clone())),
            Value::List(l) => Ok(Value::from(Bag::from(
                l.iter().cloned().collect::<Vec<_>>(),
            ))),
            _ => fail(),
        },
        Type::StructType | Type::TupleType => match value {
            Value::Tuple(_) => Ok(value.clone()),
            _ => fail(),
        },
        other => Err(format!("there is no cast to {other:?}")),
    }
}

/// The length of a `CHAR` or `VARCHAR`: 1 when none is written.
fn length(n: Option<u32>) -> usize {
    n.map_or(1, |n| n as usize)
}

fn kind(value: &Value) -> &'static str {
    match value {
        Value::Boolean(_) => "a boolean",
        Value::Integer(_) | Value::Real(_) | Value::Decimal(_) => "the number",
        Value::String(_) => "the text",
        Value::Blob(_) => "a blob",
        Value::DateTime(_) => "the datetime",
        Value::List(_) => "a list",
        Value::Bag(_) => "a bag",
        Value::Tuple(_) => "a struct",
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
fn number(value: &Value) -> Option<Num> {
    match value {
        Value::Boolean(b) => Some(Num::Int(i128::from(*b))),
        Value::Integer(i) => Some(Num::Int(i128::from(*i))),
        Value::Decimal(d) => Some(Num::Dec(**d)),
        Value::Real(f) => Some(Num::Float(f.0)),
        _ => None,
    }
}

/// As [`number`], and text read as a number; `None` for other values and for text that is
/// Ion's `null` (see [`text_null`]).
fn number_or_text(value: &Value) -> Result<Option<Num>, String> {
    match value {
        Value::String(s) => match parse_number(s) {
            Some(Some(n)) => Ok(Some(n)),
            Some(None) => Ok(None),
            None => Err(format!("the text '{}' is not a number", clip(s))),
        },
        _ => Ok(number(value)),
    }
}

/// NULL for text that reads as Ion's `null`.
fn text_null(value: &Value) -> Option<Value> {
    match value {
        Value::String(s) if matches!(parse_number(s), Some(None)) => Some(Value::Null),
        _ => None,
    }
}

fn to_int(value: &Value, min: i64, max: i64) -> Result<Value, String> {
    let i: Option<i128> = match number_or_text(value)? {
        Some(Num::Int(i)) => Some(i),
        Some(Num::Dec(d)) => d
            .round_dp_with_strategy(0, RoundingStrategy::MidpointNearestEven)
            .to_i128(),
        Some(Num::Float(f)) => {
            let r = f.round_ties_even();
            // Every value of i64 is in the range of i128; a finite f64 out of it is out of
            // range of every integer type too.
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
        Some(i) if (i128::from(min)..=i128::from(max)).contains(&i) => Ok(Value::Integer(i as i64)),
        _ => Err("the number is out of the range of the type".to_string()),
    }
}

/// The text of a value cast to a character string; `None` for a value that has none.
fn text(value: &Value) -> Option<String> {
    Some(match value {
        Value::String(s) => s.to_string(),
        Value::Boolean(b) => b.to_string(),
        Value::Integer(i) => i.to_string(),
        Value::Decimal(d) => d.to_string(),
        Value::Real(f) => float_text(f.0),
        Value::DateTime(dt) => match dt.as_ref() {
            DateTime::Date(d) => date_text(d.year(), u8::from(d.month()), d.day()),
            DateTime::Time(t) => time_text(t.hour(), t.minute(), t.second(), t.nanosecond()),
            DateTime::TimeWithTz(t, offset) => format!(
                "{}{}",
                time_text(t.hour(), t.minute(), t.second(), t.nanosecond()),
                offset_text(i32::from(offset.whole_minutes()))
            ),
            DateTime::Timestamp(ts) => format!(
                "{}T{}",
                date_text(ts.year(), u8::from(ts.month()), ts.day()),
                time_text(ts.hour(), ts.minute(), ts.second(), ts.nanosecond())
            ),
            DateTime::TimestampWithTz(ts) => format!(
                "{}T{}{}",
                date_text(ts.year(), u8::from(ts.month()), ts.day()),
                time_text(ts.hour(), ts.minute(), ts.second(), ts.nanosecond()),
                offset_text(i32::from(ts.offset().whole_minutes()))
            ),
            _ => return None,
        },
        _ => return None,
    })
}

/// A UTC offset of `minutes`: `Z` for none, else `+HH:MM` or `-HH:MM`.
fn offset_text(minutes: i32) -> String {
    if minutes == 0 {
        return "Z".to_string();
    }
    let sign = if minutes < 0 { '-' } else { '+' };
    let m = minutes.unsigned_abs();
    format!("{sign}{:02}:{:02}", m / 60, m % 60)
}

fn date_text(year: i32, month: u8, day: u8) -> String {
    format!("{year:04}-{month:02}-{day:02}")
}

/// `HH:MM:SS`, with the fraction of a second when it is not 0, without trailing zeros.
fn time_text(hour: u8, minute: u8, second: u8, nanosecond: u32) -> String {
    let mut s = format!("{hour:02}:{minute:02}:{second:02}");
    if nanosecond != 0 {
        let frac = format!("{nanosecond:09}");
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
    use partiql_value::json::{JsonBuilder, JsonItem};
    use partiql_value::{bag, list, tuple, GraphBuilder, Interval};
    use std::num::NonZeroU8;

    fn json_null() -> JsonItem {
        let mut b = JsonBuilder::new();
        b.null().unwrap();
        b.finish().unwrap()
    }

    /// A value's type has the name of its cast target, so that errors name a type one way.
    #[test]
    fn value_type_names() {
        let jan = NonZeroU8::new(1).unwrap();
        let timestamp = |offset| {
            Value::from(DateTime::from_ymdhms_nano_offset_minutes(
                2000, jan, 1, 0, 0, 0, 0, offset,
            ))
        };
        for (value, target) in [
            (Value::Boolean(true), Type::BooleanType),
            (Value::Integer(1), Type::Integer4Type),
            (Value::from(1.0), Type::DoublePrecisionType),
            (Value::from(Decimal::ONE), Type::DecimalType),
            (Value::from("a"), Type::StringType),
            (
                Value::from(DateTime::from_ymd(2000, jan, 1)),
                Type::DateType,
            ),
            (Value::from(DateTime::from_hms(0, 0, 0)), Type::TimeType),
            (timestamp(None), Type::TimestampType),
            (timestamp(Some(0)), Type::ZonedTimestampType),
            (Value::from(list![]), Type::ListType),
            (Value::from(bag![]), Type::BagType),
            (Value::from(tuple![]), Type::StructType),
        ] {
            assert_eq!(value_type_name(&value), target.name(), "{value:?}");
        }
        let zoned_time = DateTime::from_hms_nano_tz(0, 0, 0, 0, Some(0), None);
        for (value, name) in [
            (Value::Missing, "MISSING"),
            (Value::Null, "NULL"),
            (Value::Blob(Box::new(vec![1])), "BLOB"),
            (Value::from(zoned_time), "TIME WITH TIME ZONE"),
            (Value::from(Interval::from_months(1)), "INTERVAL"),
            (
                Value::Graph(Box::new(GraphBuilder::new().build().unwrap().into())),
                "GRAPH",
            ),
            (Value::from(json_null()), "JSON"),
        ] {
            assert_eq!(value_type_name(&value), name, "{value:?}");
        }
    }

    #[test]
    fn number_text() {
        let int = |i| Some(Some(Num::Int(i)));
        assert_eq!(parse_number("01"), int(1));
        assert_eq!(parse_number("-00"), int(0));
        assert_eq!(parse_number("+0x0A"), int(10));
        assert_eq!(parse_number("-0B10"), int(-2));
        assert_eq!(parse_number("1_000"), int(1000));
        assert_eq!(parse_number(" 7\n"), int(7));
        assert_eq!(parse_number("null.int"), Some(None));
        assert_eq!(
            parse_number("1.50"),
            Some(Some(Num::Dec(Decimal::new(150, 2))))
        );
        assert_eq!(
            parse_number("0.5"),
            Some(Some(Num::Dec(Decimal::new(5, 1))))
        );
        assert_eq!(
            parse_number("15d-1"),
            Some(Some(Num::Dec(Decimal::new(15, 1))))
        );
        assert_eq!(
            parse_number("1.5d2"),
            Some(Some(Num::Dec(Decimal::from(150))))
        );
        assert_eq!(parse_number("2."), Some(Some(Num::Dec(Decimal::new(2, 0)))));
        assert_eq!(parse_number("2e10"), Some(Some(Num::Float(2e10))));
        assert_eq!(parse_number("-1.5E-1"), Some(Some(Num::Float(-0.15))));
        for bad in [
            "", "-", "+", "abc", "00xA", "00b10", "0x", "1__0", "_1", "1_", "1.5.5", "1e", "1d+",
            "1 2", ".5", "123456A", "0x1G", "null.foo", "--1", "1e5d",
        ] {
            assert_eq!(parse_number(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn nan_has_no_decimal() {
        let why = cast(&Value::from(f64::NAN), &Type::DecimalType).expect_err("fails");
        assert_eq!(why, "NaN has no DECIMAL value");
    }

    #[test]
    fn datetimes() {
        use std::num::NonZeroU8;
        let date = || Value::from(DateTime::from_ymd(2020, NonZeroU8::new(1).unwrap(), 2));
        let ts = |h, offset| {
            Value::from(DateTime::from_ymdhms_nano_offset_minutes(
                2020,
                NonZeroU8::new(1).unwrap(),
                2,
                h,
                4,
                5,
                120_000_000,
                offset,
            ))
        };
        let time = || Value::from(DateTime::from_hms_nano(3, 4, 5, 120_000_000));
        let midnight = Value::from(DateTime::from_ymdhms_nano_offset_minutes(
            2020,
            NonZeroU8::new(1).unwrap(),
            2,
            0,
            0,
            0,
            0,
            None,
        ));
        let ok = |v: &Value, t: Type| cast(v, &t).expect("casts");
        assert_eq!(ok(&date(), Type::DateType), date());
        assert_eq!(ok(&date(), Type::TimestampType), midnight);
        assert_eq!(ok(&ts(3, None), Type::DateType), date());
        assert_eq!(ok(&ts(3, Some(-60)), Type::DateType), date());
        assert_eq!(ok(&ts(3, None), Type::TimeType), time());
        assert_eq!(ok(&ts(3, Some(-60)), Type::TimestampType), ts(3, None));
        // `==` compares the instant only; Debug also shows the offset.
        assert_eq!(
            format!("{:?}", ok(&ts(3, None), Type::ZonedTimestampType)),
            format!("{:?}", ts(3, Some(0)))
        );
        assert_eq!(ok(&time(), Type::TimeType), time());
        assert_eq!(ok(&date(), Type::StringType), Value::from("2020-01-02"));
        assert_eq!(ok(&time(), Type::StringType), Value::from("03:04:05.12"));
        assert_eq!(
            ok(&ts(3, Some(60)), Type::StringType),
            Value::from("2020-01-02T03:04:05.12+01:00")
        );
        assert_eq!(
            ok(&ts(3, Some(0)), Type::StringType),
            Value::from("2020-01-02T03:04:05.12Z")
        );
        assert_eq!(
            ok(&ts(3, None), Type::StringType),
            Value::from("2020-01-02T03:04:05.12")
        );
        assert_eq!(
            ok(&ts(3, None), Type::CharacterVaryingType(Some(10))),
            Value::from("2020-01-02")
        );
        for (v, t) in [
            (time(), Type::DateType),
            (date(), Type::TimeType),
            (time(), Type::TimestampType),
            (date(), Type::Integer8Type),
            (Value::from("2020-13-02"), Type::DateType),
        ] {
            assert!(cast(&v, &t).is_err(), "{v:?} to {t:?}");
        }
    }

    #[test]
    fn fraction_of_text() {
        let text = |s: &str| {
            let time = cast(&Value::from(s), &Type::TimeType).expect("casts");
            cast(&time, &Type::StringType).expect("casts")
        };
        assert_eq!(
            text("03:04:05.123456789"),
            Value::from("03:04:05.123456789")
        );
        assert_eq!(
            text("23:59:59.9999999999"),
            Value::from("23:59:59.999999999")
        );
    }

    #[test]
    fn strings_of_datetimes() {
        assert_eq!(time_text(3, 4, 5, 0), "03:04:05");
        assert_eq!(time_text(3, 4, 5, 120_000_000), "03:04:05.12");
        assert_eq!(date_text(20, 1, 2), "0020-01-02");
    }
}

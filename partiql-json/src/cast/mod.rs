//! The cast of `JSON_VALUE ... RETURNING`, a port of PLK 1.9.0's `JsonValueCast`
//! (`partiql-spi/src/main/kotlin/org/partiql/spi/internal/value/json/JsonValueCast.kt`).
//!
//! [`json_value_cast`] casts an SQL/JSON scalar to a [`SqlJsonType`], with PLK's results and error codes. PLK's cast
//! is a copy of partiql-eval's `CastTable` with eight fixes, listed in its KDoc (`JsonValueCast.kt:29-42`), and so is
//! this one.
//!
//! # Differences from PLK
//!
//! Where PLK fails in a way that isn't a cast rule, this gives a cast error instead. Each case is in the golden test
//! (`tests/cast_golden.rs`):
//!
//! - A string with no Ion value, or with more than one, such as `''` and `'5 6'`, is
//!   [`CastError::InvalidCharValue`]. PLK throws `IllegalArgumentException`.
//! - A NaN or an infinity cast to DECIMAL is [`CastError::OutOfRange`], as in PostgreSQL. PLK throws
//!   `IllegalArgumentException`.
//! - An exponent that PLK's `setScale` can't apply, such as `'1d2147483647'` cast to INT, is
//!   [`CastError::OutOfRange`], or zero when the number is below one. PLK throws `ArithmeticException`.
//! - A DECIMAL result whose unscaled value needs more than 96 bits is [`CastError::OutOfRange`], because PartiQL
//!   Rust's DECIMAL can't hold it. PLK returns it.
//!
//! One more case can't be in the golden test, because no SQL/JSON item of this version has it. A scalar of a kind
//! this version doesn't know, from a newer `partiql-json-item`, is [`CastError::Internal`] for every type. PLK has
//! a fixed set of kinds, so it has no such case: its `textOf` throws for an unknown source, and its BOOLEAN and
//! numeric branches call it undefined. INTERNAL_ERROR keeps `ON ERROR` from taking a missing implementation for a
//! cast rule.
//!
//! # Known PLK bugs that are ported
//!
//! - The string `'nan'` casts to 0 for TINYINT, SMALLINT, INT and BIGINT, because a NaN passes PLK's range check
//!   (partiql/partiql-lang-kotlin#2072).
//! - A double equal to 2^63, such as `'9223372036854775808e0'`, casts to BIGINT as 9223372036854775807. PLK checks
//!   the range with the bounds as doubles, and `Long.MAX_VALUE` as a double is 2^63, so the check passes and
//!   `toLong` saturates. TINYINT to INTEGER are exact as doubles, so they aren't affected.
//! - The strings `'-'` and `'+'` cast to 0 for every numeric type. PLK's `normalize` drops the sign and finds no
//!   digit left, so it reads `'0'`. The empty string is 22018.
//!
//! # Datetimes
//!
//! - A string casts to a datetime type as PartiQL's `CAST` casts it, because RFC 0107 says that `RETURNING` is an
//!   ordinary `CAST`. Text that is no datetime is [`CastError::InvalidDatetime`], 22007 (SQL:2023 part 2, 6.13).
//!   PLK has no such cast: its `CAST` gives MISSING, and its `RETURNING` sends 2203G to `ON ERROR`.
//! - A datetime casts to STRING, but not to CHAR(n) or VARCHAR(n), which is [`CastError::Undefined`].
//! - `TIME(p)` and `TIMESTAMP(p)` carry no precision here. PLK records the precision but keeps every digit
//!   (`Datum.java:853-892`), so the value is the same.
//!
//! # Error codes of a type
//!
//! [`SqlJsonType::check`] reports `CHAR(0)`, `DECIMAL(0, s)` and a scale above the precision as INTERNAL_ERROR, though
//! they come from the query text. PLK's `RexConverter` does the same, and this keeps its codes, so both can move to a
//! user error together.
//!
//! # Cost
//!
//! PLK's cost grows with a string's exponent, so `'1d99999999'` cast to INT runs for minutes
//! (partiql/partiql-lang-kotlin#2073). Here every cast takes time linear in the length of the input and of the
//! result, whatever the exponent: the number of digits a result keeps is known from the digit count and the
//! exponent before any value is built, and a result that is too large fails at once.

use std::borrow::Cow;
use std::fmt;

use partiql_json_item::{
    parse_date, parse_time, parse_timestamp, JsonDate, JsonDecimal, JsonScalar, JsonTime, TextForm,
};

use crate::error::JsonErrorCode;
use crate::num::Dec;

mod exact;
mod ion;
mod text;

#[cfg(test)]
mod tests;

use exact::{Exact, Rounding};

/// The largest precision of a `RETURNING DECIMAL`. PLK accepts more, but PartiQL Rust's DECIMAL can't hold it.
pub const MAX_RETURNING_PRECISION: u32 = 38;

/// The largest scale of a `RETURNING DECIMAL`, the most digits after the point PartiQL Rust's DECIMAL holds.
pub const MAX_RETURNING_SCALE: u32 = 28;

/// The longest `CHAR(n)` or `VARCHAR(n)` of a `RETURNING` clause, the limit on JSON text
/// ([`MAX_TEXT_LENGTH`](crate::MAX_TEXT_LENGTH)). A `CHAR(n)` result is padded to `n`, so without it one row could
/// allocate gigabytes.
// The assert below makes the cast exact.
#[allow(clippy::cast_possible_truncation)]
pub const MAX_RETURNING_LENGTH: u32 = crate::MAX_TEXT_LENGTH as u32;

const _: () = assert!(crate::MAX_TEXT_LENGTH <= u32::MAX as usize);

/// The largest unscaled value of a DECIMAL result, `2^96 - 1`, the most PartiQL Rust's DECIMAL holds.
const MAX_DECIMAL_UNSCALED: u128 = (1 << 96) - 1;

/// EXPERIMENTAL: the type of a `RETURNING` clause. It is its own type, not the plan's `CAST` type, which has no
/// precision, scale, TINYINT or TIME WITH TIME ZONE.
///
/// A datetime type has no precision: PLK keeps every digit of a datetime whatever its precision
/// (`Datum.java:853-892`). `CLOB` is not here, because PartiQL Rust has no CLOB value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[non_exhaustive]
pub enum SqlJsonType {
    /// STRING.
    String,
    /// CHAR(n). `CHAR` without a length is `CHAR(1)`.
    Char(u32),
    /// VARCHAR(n), or VARCHAR without a length, which has no limit.
    Varchar(Option<u32>),
    /// TINYINT, from -128 to 127.
    TinyInt,
    /// SMALLINT.
    SmallInt,
    /// INTEGER, and INT.
    Integer,
    /// BIGINT.
    BigInt,
    /// DECIMAL(p, s), and NUMERIC. DECIMAL without a precision is DECIMAL(38, 0).
    Decimal {
        /// The most digits the value has, from 1 to [`MAX_RETURNING_PRECISION`].
        precision: u32,
        /// The digits after the point, from 0 to the precision and to [`MAX_RETURNING_SCALE`].
        scale: u32,
    },
    /// REAL, and FLOAT.
    Real,
    /// DOUBLE PRECISION.
    Double,
    /// BOOLEAN.
    Boolean,
    /// DATE.
    Date,
    /// TIME, with or without a precision.
    Time,
    /// TIME WITH TIME ZONE.
    TimeTz,
    /// TIMESTAMP, with or without a precision.
    Timestamp,
    /// TIMESTAMP WITH TIME ZONE.
    TimestampTz,
}

impl SqlJsonType {
    /// Checks the type's parameters, as lowering does before it builds a plan, and before a plan it didn't build
    /// runs:
    ///
    /// - A length or a precision of 0, or a scale above the precision, is INTERNAL_ERROR, as in PLK
    ///   (`RexConverter.kt:1408-1416`).
    /// - A precision above [`MAX_RETURNING_PRECISION`] or a scale above [`MAX_RETURNING_SCALE`] is
    ///   FEATURE_NOT_SUPPORTED. PLK accepts both.
    /// - A length above [`MAX_RETURNING_LENGTH`] is JSON_LIMIT_EXCEEDED.
    pub fn check(&self) -> Result<(), SqlJsonTypeError> {
        match *self {
            SqlJsonType::Char(n) | SqlJsonType::Varchar(Some(n)) => {
                if n == 0 {
                    Err(SqlJsonTypeError::ZeroLength)
                } else if n > MAX_RETURNING_LENGTH {
                    Err(SqlJsonTypeError::LengthTooLarge)
                } else {
                    Ok(())
                }
            }
            SqlJsonType::Decimal { precision, scale } => {
                if precision == 0 {
                    Err(SqlJsonTypeError::ZeroPrecision)
                } else if scale > precision {
                    Err(SqlJsonTypeError::ScaleAbovePrecision)
                } else if precision > MAX_RETURNING_PRECISION {
                    Err(SqlJsonTypeError::PrecisionTooLarge)
                } else if scale > MAX_RETURNING_SCALE {
                    Err(SqlJsonTypeError::ScaleTooLarge)
                } else {
                    Ok(())
                }
            }
            _ => Ok(()),
        }
    }
}

/// EXPERIMENTAL: a `DEFAULT` of `JSON_VALUE`, which lowering casts to the `RETURNING` type, as the engine keeps it.
/// Lowering keeps a `CHAR(n)` default unpadded, so this pads it with spaces to `n` code points, as the cast does.
/// Any other type keeps `text`. The type is checked first, so `n` is at most [`MAX_RETURNING_LENGTH`] and the
/// padding is bounded: a plan that didn't come from lowering can't make an engine allocate more.
pub fn padded_default(text: String, ty: &SqlJsonType) -> Result<String, SqlJsonTypeError> {
    ty.check()?;
    Ok(match *ty {
        SqlJsonType::Char(n) => text::padded(Cow::Owned(text), n).into_owned(),
        _ => text,
    })
}

/// EXPERIMENTAL: why a [`SqlJsonType`] is refused. [`code`](Self::code) gives the error code. INTERNAL_ERROR is kept
/// for parity with PLK, as the module docs explain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SqlJsonTypeError {
    /// `CHAR(0)` or `VARCHAR(0)`. INTERNAL_ERROR.
    ZeroLength,
    /// A length above [`MAX_RETURNING_LENGTH`]. JSON_LIMIT_EXCEEDED.
    LengthTooLarge,
    /// `DECIMAL(0, s)`. INTERNAL_ERROR.
    ZeroPrecision,
    /// A scale above the precision. INTERNAL_ERROR.
    ScaleAbovePrecision,
    /// A precision above [`MAX_RETURNING_PRECISION`]. FEATURE_NOT_SUPPORTED.
    PrecisionTooLarge,
    /// A scale above [`MAX_RETURNING_SCALE`]. FEATURE_NOT_SUPPORTED.
    ScaleTooLarge,
}

impl SqlJsonTypeError {
    /// The error code.
    pub fn code(&self) -> JsonErrorCode {
        match self {
            SqlJsonTypeError::ZeroLength
            | SqlJsonTypeError::ZeroPrecision
            | SqlJsonTypeError::ScaleAbovePrecision => JsonErrorCode::InternalError,
            SqlJsonTypeError::LengthTooLarge => JsonErrorCode::JsonLimitExceeded,
            SqlJsonTypeError::PrecisionTooLarge | SqlJsonTypeError::ScaleTooLarge => {
                JsonErrorCode::FeatureNotSupported
            }
        }
    }
}

impl fmt::Display for SqlJsonTypeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SqlJsonTypeError::ZeroLength => write!(f, "a character string length must be above 0"),
            SqlJsonTypeError::LengthTooLarge => write!(
                f,
                "a character string length cannot be above {MAX_RETURNING_LENGTH}"
            ),
            SqlJsonTypeError::ZeroPrecision => write!(f, "a DECIMAL precision must be above 0"),
            SqlJsonTypeError::ScaleAbovePrecision => {
                write!(f, "a DECIMAL scale cannot be greater than its precision")
            }
            SqlJsonTypeError::PrecisionTooLarge => write!(
                f,
                "a DECIMAL precision cannot be above {MAX_RETURNING_PRECISION}"
            ),
            SqlJsonTypeError::ScaleTooLarge => {
                write!(f, "a DECIMAL scale cannot be above {MAX_RETURNING_SCALE}")
            }
        }
    }
}

impl std::error::Error for SqlJsonTypeError {}

/// EXPERIMENTAL: why a cast failed. Each is PLK's error code, and `JSON_VALUE` sends it to `ON ERROR` with its
/// SQLSTATE (`JsonQueryOperators.kt:188-205`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum CastError {
    /// The cast is not defined, such as a number to DATE. UNDEFINED_CAST, SQLSTATE 2203G.
    Undefined,
    /// A string that isn't a value of the type, such as `'abc'` to INT. INVALID_CHAR_VALUE_FOR_CAST, SQLSTATE 22018.
    InvalidCharValue,
    /// A string that isn't a datetime of the type, such as `'abc'` to DATE. SQLSTATE 22007. PLK has no code of its
    /// own for it, so the code is INVALID_CHAR_VALUE_FOR_CAST.
    InvalidDatetime,
    /// A number outside the type's range. NUMERIC_VALUE_OUT_OF_RANGE, SQLSTATE 22003.
    OutOfRange,
    /// The type fails [`SqlJsonType::check`]. Lowering refuses such a type, so a cast never sees one from a checked
    /// plan.
    Type(SqlJsonTypeError),
    /// A broken invariant: for example, a scalar of a kind this version doesn't know, from a newer
    /// `partiql-json-item`, or a numeric cast to a type that isn't numeric. It is a missing implementation, not a
    /// cast rule, so `ON ERROR` should not treat it as one. INTERNAL_ERROR.
    Internal,
}

impl CastError {
    /// The error code.
    pub fn code(&self) -> JsonErrorCode {
        match self {
            CastError::Undefined => JsonErrorCode::UndefinedCast,
            CastError::InvalidCharValue | CastError::InvalidDatetime => {
                JsonErrorCode::InvalidCharValueForCast
            }
            CastError::OutOfRange => JsonErrorCode::NumericValueOutOfRange,
            CastError::Type(e) => e.code(),
            CastError::Internal => JsonErrorCode::InternalError,
        }
    }

    /// The SQLSTATE `JSON_VALUE` reports, or `None` for a type that fails its check and for an internal error.
    pub fn sqlstate(&self) -> Option<&'static str> {
        match self {
            CastError::Undefined => Some("2203G"),
            CastError::InvalidCharValue => Some("22018"),
            CastError::InvalidDatetime => Some("22007"),
            CastError::OutOfRange => Some("22003"),
            CastError::Type(_) | CastError::Internal => None,
        }
    }
}

impl fmt::Display for CastError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CastError::Undefined => f.write_str("the cast is not defined"),
            CastError::InvalidCharValue => f.write_str("an invalid character value for the cast"),
            CastError::InvalidDatetime => f.write_str("an invalid datetime format"),
            CastError::OutOfRange => f.write_str("a numeric value is out of range"),
            CastError::Type(e) => write!(f, "an invalid RETURNING type: {e}"),
            CastError::Internal => f.write_str("an internal error in the cast"),
        }
    }
}

impl std::error::Error for CastError {}

/// EXPERIMENTAL: the result of a cast, a value of the [`SqlJsonType`] asked for.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum CastValue<'a> {
    /// SQL NULL of the type: a string that reads as an Ion null, such as `'null.int'`, cast to a numeric type.
    Null,
    /// STRING, CHAR(n) or VARCHAR(n). It borrows the scalar's string when the cast keeps all of it.
    String(Cow<'a, str>),
    /// BOOLEAN.
    Boolean(bool),
    /// TINYINT, SMALLINT, INTEGER or BIGINT, in the type's range.
    Integer(i64),
    /// DECIMAL(p, s): `unscaled` times 10^-`scale`. `scale` is the type's, and the value has at most `p` digits.
    Decimal { unscaled: i128, scale: u32 },
    /// REAL. Never `-0.0` or infinite, but may be NaN, as in PLK: the string `'nan'` gives NaN.
    Real(f32),
    /// DOUBLE PRECISION. Never `-0.0`, but may be infinite or NaN, as in PLK: the string `'1e400'` gives
    /// infinity, and `'nan'` gives NaN.
    Double(f64),
    /// DATE.
    Date(JsonDate),
    /// TIME.
    Time(JsonTime),
    /// TIME WITH TIME ZONE, with the offset in minutes east of UTC.
    TimeTz(JsonTime, i16),
    /// TIMESTAMP.
    Timestamp(JsonDate, JsonTime),
    /// TIMESTAMP WITH TIME ZONE, with the offset in minutes east of UTC.
    TimestampTz(JsonDate, JsonTime, i16),
}

impl CastValue<'_> {
    /// The same value, owning its string.
    pub fn into_owned(self) -> CastValue<'static> {
        match self {
            CastValue::Null => CastValue::Null,
            CastValue::String(s) => CastValue::String(Cow::Owned(s.into_owned())),
            CastValue::Boolean(b) => CastValue::Boolean(b),
            CastValue::Integer(i) => CastValue::Integer(i),
            CastValue::Decimal { unscaled, scale } => CastValue::Decimal { unscaled, scale },
            CastValue::Real(f) => CastValue::Real(f),
            CastValue::Double(f) => CastValue::Double(f),
            CastValue::Date(d) => CastValue::Date(d),
            CastValue::Time(t) => CastValue::Time(t),
            CastValue::TimeTz(t, o) => CastValue::TimeTz(t, o),
            CastValue::Timestamp(d, t) => CastValue::Timestamp(d, t),
            CastValue::TimestampTz(d, t, o) => CastValue::TimestampTz(d, t, o),
        }
    }
}

/// EXPERIMENTAL: `CAST(v AS ty)` for `JSON_VALUE ... RETURNING ty` and its `DEFAULT` literals, as PLK's
/// `JsonValueCast.cast` (`JsonValueCast.kt:47-97`). `today` is the date a TIME takes when cast to a TIMESTAMP. PLK
/// takes it from the JVM's clock, and the caller passes the engine's.
///
/// SQL/JSON null is not a scalar, and `JSON_VALUE` makes it SQL NULL before it casts. A scalar of a kind this
/// version doesn't know is [`CastError::Internal`].
pub fn json_value_cast<'a>(
    v: &JsonScalar<'a>,
    ty: &SqlJsonType,
    today: JsonDate,
) -> Result<CastValue<'a>, CastError> {
    // Only a guard: lowering checks the type once, so a checked plan never fails here. The check is a few
    // comparisons, and it keeps a plan built without lowering from casting to a type that can't hold a value.
    ty.check().map_err(CastError::Type)?;
    if let JsonScalar::String(s) = v {
        if let Some(datetime) = datetime_of(s, ty) {
            // The datetime casts on, to drop or add the time zone
            return json_value_cast(&datetime?, ty, today);
        }
    }
    match *ty {
        SqlJsonType::String => Ok(CastValue::String(text_of(v)?)),
        SqlJsonType::Varchar(n) => {
            if is_datetime(v) {
                return Err(CastError::Undefined);
            }
            Ok(CastValue::String(text::first_code_points(text_of(v)?, n)))
        }
        SqlJsonType::Char(n) => {
            if is_datetime(v) {
                return Err(CastError::Undefined);
            }
            Ok(CastValue::String(text::padded(text_of(v)?, n)))
        }
        SqlJsonType::Boolean => to_bool(v),
        SqlJsonType::TinyInt
        | SqlJsonType::SmallInt
        | SqlJsonType::Integer
        | SqlJsonType::BigInt
        | SqlJsonType::Decimal { .. }
        | SqlJsonType::Real
        | SqlJsonType::Double => {
            let n = match v {
                JsonScalar::String(s) => match ion::read_number(&ion::normalize(s)) {
                    Some(ion::IonNumber::Null) => return Ok(CastValue::Null),
                    Some(ion::IonNumber::Exact(e)) => Number::Exact(e),
                    Some(ion::IonNumber::Wide(w)) => Number::Wide(w),
                    Some(ion::IonNumber::Float(x)) => Number::Double(x),
                    None => return Err(CastError::InvalidCharValue),
                },
                _ => Number::from_scalar(v)?,
            };
            n.cast(ty)
        }
        SqlJsonType::Date => match *v {
            JsonScalar::Date(d)
            | JsonScalar::Timestamp(d, _)
            | JsonScalar::TimestampTz(d, _, _) => Ok(CastValue::Date(d)),
            _ => Err(unhandled(v)),
        },
        SqlJsonType::Time => match *v {
            JsonScalar::Time(t)
            | JsonScalar::TimeTz(t, _)
            | JsonScalar::Timestamp(_, t)
            | JsonScalar::TimestampTz(_, t, _) => Ok(CastValue::Time(t)),
            _ => Err(unhandled(v)),
        },
        SqlJsonType::TimeTz => match *v {
            JsonScalar::Time(t) => Ok(CastValue::TimeTz(t, 0)),
            JsonScalar::TimeTz(t, o) => Ok(CastValue::TimeTz(t, o)),
            _ => Err(unhandled(v)),
        },
        SqlJsonType::Timestamp => match *v {
            JsonScalar::Date(d) => Ok(CastValue::Timestamp(d, MIDNIGHT)),
            JsonScalar::Time(t) | JsonScalar::TimeTz(t, _) => Ok(CastValue::Timestamp(today, t)),
            JsonScalar::Timestamp(d, t) | JsonScalar::TimestampTz(d, t, _) => {
                Ok(CastValue::Timestamp(d, t))
            }
            _ => Err(unhandled(v)),
        },
        SqlJsonType::TimestampTz => match *v {
            JsonScalar::Date(d) => Ok(CastValue::TimestampTz(d, MIDNIGHT, 0)),
            JsonScalar::Time(t) => Ok(CastValue::TimestampTz(today, t, 0)),
            JsonScalar::TimeTz(t, o) => Ok(CastValue::TimestampTz(today, t, o)),
            JsonScalar::Timestamp(d, t) => Ok(CastValue::TimestampTz(d, t, 0)),
            JsonScalar::TimestampTz(d, t, o) => Ok(CastValue::TimestampTz(d, t, o)),
            _ => Err(unhandled(v)),
        },
    }
}

/// The datetime that the text `s` is, if `ty` is a datetime type.
fn datetime_of(s: &str, ty: &SqlJsonType) -> Option<Result<JsonScalar<'static>, CastError>> {
    let s = s.trim_matches(' ');
    let datetime = match ty {
        SqlJsonType::Date => parse_date(s, TextForm::Cast).map(JsonScalar::Date),
        SqlJsonType::Time | SqlJsonType::TimeTz => {
            parse_time(s, TextForm::Cast).map(|(t, offset)| match offset {
                None => JsonScalar::Time(t),
                Some(offset) => JsonScalar::TimeTz(t, offset),
            })
        }
        SqlJsonType::Timestamp | SqlJsonType::TimestampTz => parse_timestamp(s, TextForm::Cast)
            .map(|(d, t, offset)| match offset {
                None => JsonScalar::Timestamp(d, t),
                Some(offset) => JsonScalar::TimestampTz(d, t, offset),
            }),
        _ => return None,
    };
    Some(datetime.ok_or(CastError::InvalidDatetime))
}

const MIDNIGHT: JsonTime = JsonTime {
    hour: 0,
    minute: 0,
    second: 0,
    nanosecond: 0,
};

fn is_datetime(v: &JsonScalar<'_>) -> bool {
    matches!(
        v,
        JsonScalar::Date(_)
            | JsonScalar::Time(_)
            | JsonScalar::TimeTz(..)
            | JsonScalar::Timestamp(..)
            | JsonScalar::TimestampTz(..)
    )
}

/// The error for a scalar a cast has no rule for: [`CastError::Undefined`] for a kind this version knows, and
/// [`CastError::Internal`] for one from a newer `partiql-json-item`.
fn unhandled(v: &JsonScalar<'_>) -> CastError {
    match v {
        JsonScalar::String(_)
        | JsonScalar::Bool(_)
        | JsonScalar::Int(_)
        | JsonScalar::BigInt(_)
        | JsonScalar::Decimal(_)
        | JsonScalar::Double(_)
        | JsonScalar::Date(_)
        | JsonScalar::Time(_)
        | JsonScalar::TimeTz(..)
        | JsonScalar::Timestamp(..)
        | JsonScalar::TimestampTz(..) => CastError::Undefined,
        _ => CastError::Internal,
    }
}

/// The text `CAST(v AS STRING)` writes (`JsonValueCast.kt:100-112`).
fn text_of<'a>(v: &JsonScalar<'a>) -> Result<Cow<'a, str>, CastError> {
    Ok(match *v {
        JsonScalar::String(s) => Cow::Borrowed(s),
        JsonScalar::Bool(b) => Cow::Borrowed(if b { "true" } else { "false" }),
        JsonScalar::Int(i) => Cow::Owned(i.to_string()),
        JsonScalar::BigInt(i) => Cow::Owned(i.to_string()),
        JsonScalar::Decimal(d) => {
            let e = Exact::from_json_decimal(&d).ok_or(CastError::Internal)?;
            Cow::Owned(text::big_decimal(&e))
        }
        JsonScalar::Double(x) => Cow::Owned(text::double(x)),
        JsonScalar::Date(d) => Cow::Owned(text::date(d)),
        JsonScalar::Time(t) => Cow::Owned(text::time(t)),
        JsonScalar::TimeTz(t, o) => Cow::Owned(format!("{}{}", text::time(t), text::offset(o))),
        JsonScalar::Timestamp(d, t) | JsonScalar::TimestampTz(d, t, _) => {
            Cow::Owned(format!("{}T{}", text::date(d), text::time(t)))
        }
        _ => return Err(CastError::Internal),
    })
}

/// `CAST(v AS BOOLEAN)` (`JsonValueCast.kt:53-64`). A string is lowercased and trimmed of Kotlin's whitespace,
/// then must be `true` or `false`.
fn to_bool<'a>(v: &JsonScalar<'a>) -> Result<CastValue<'a>, CastError> {
    let b = match *v {
        JsonScalar::Bool(b) => b,
        JsonScalar::Int(i) => i != 0,
        JsonScalar::BigInt(i) => i != 0,
        JsonScalar::Decimal(d) => !Exact::from_json_decimal(&d)
            .ok_or(CastError::Internal)?
            .is_zero(),
        JsonScalar::Double(x) => x != 0.0,
        JsonScalar::String(s) => {
            // No character outside ASCII lowercases to a letter of `true` or `false`, so comparing without ASCII
            // case is Kotlin's `lowercase()` then `==`.
            let t = s.trim_matches(text::is_kotlin_whitespace);
            if t.eq_ignore_ascii_case("true") {
                true
            } else if t.eq_ignore_ascii_case("false") {
                false
            } else {
                return Err(CastError::InvalidCharValue);
            }
        }
        _ => return Err(unhandled(v)),
    };
    Ok(CastValue::Boolean(b))
}

/// A number, or a boolean, about to be cast to a numeric type (`JsonValueCast.kt:142-184`).
enum Number<'a> {
    Bool(bool),
    /// INTEGER or BIGINT.
    Long(i64),
    /// DECIMAL, or an Ion integer or decimal from a string.
    Exact(Exact<'a>),
    /// An Ion integer from a string, written in hex or binary, of more than 127 bits.
    Wide(ion::Wide),
    /// DOUBLE PRECISION. One read from a string may be infinite or NaN.
    Double(f64),
}

impl<'a> Number<'a> {
    fn from_scalar(v: &JsonScalar<'a>) -> Result<Number<'a>, CastError> {
        Ok(match *v {
            JsonScalar::Bool(b) => Number::Bool(b),
            JsonScalar::Int(i) => Number::Long(i64::from(i)),
            JsonScalar::BigInt(i) => Number::Long(i),
            JsonScalar::Decimal(d) => {
                Number::Exact(Exact::from_json_decimal(&d).ok_or(CastError::Internal)?)
            }
            JsonScalar::Double(x) => Number::Double(x),
            // `json_value_cast` reads a string itself, so one here is a broken invariant.
            JsonScalar::String(_) => return Err(CastError::Internal),
            _ => return Err(unhandled(v)),
        })
    }

    fn cast(self, ty: &SqlJsonType) -> Result<CastValue<'a>, CastError> {
        match *ty {
            SqlJsonType::TinyInt => self.whole(i64::from(i8::MIN), i64::from(i8::MAX)),
            SqlJsonType::SmallInt => self.whole(i64::from(i16::MIN), i64::from(i16::MAX)),
            SqlJsonType::Integer => self.whole(i64::from(i32::MIN), i64::from(i32::MAX)),
            SqlJsonType::BigInt => self.whole(i64::MIN, i64::MAX),
            SqlJsonType::Decimal { precision, scale } => self.decimal(precision, scale),
            SqlJsonType::Real => self.real(),
            SqlJsonType::Double => Ok(CastValue::Double(normal_f64(self.to_f64()))),
            // `json_value_cast` sends only the numeric types here, so another type is a broken invariant. PLK's
            // `cast` throws for a type it doesn't know (`JsonValueCast.kt:95`).
            _ => Err(CastError::Internal),
        }
    }

    /// An integer in `min..=max` (`JsonValueCast.kt:190-203`): an exact number rounds half to even, a double
    /// truncates toward zero after its range is checked, and a boolean is 1 or 0.
    fn whole(self, min: i64, max: i64) -> Result<CastValue<'a>, CastError> {
        let v = match self {
            Number::Bool(b) => i64::from(b),
            Number::Long(v) => v,
            // PLK compares the double with the bounds as doubles. A NaN passes and truncates to 0, a PLK bug
            // (partiql/partiql-lang-kotlin#2072), which this ports. So does 2^63 for BIGINT: `i64::MAX as f64`
            // rounds up to 2^63, the check passes, and the cast saturates to `i64::MAX`.
            #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
            Number::Double(d) => {
                if d > max as f64 || d < min as f64 {
                    return Err(CastError::OutOfRange);
                }
                // Kotlin's `toLong` saturates and makes NaN 0, as Rust's `as` does.
                d as i64
            }
            Number::Exact(e) => {
                let r = e
                    .round(0, Rounding::HalfEven)
                    .ok_or(CastError::OutOfRange)?;
                i64::try_from(r).map_err(|_| CastError::OutOfRange)?
            }
            Number::Wide(_) => return Err(CastError::OutOfRange),
        };
        if v < min || v > max {
            return Err(CastError::OutOfRange);
        }
        Ok(CastValue::Integer(v))
    }

    /// DECIMAL(p, s): rounded once, half up, to the scale, then at most `p` digits (`JsonValueCast.kt:151-162`).
    fn decimal(self, precision: u32, scale: u32) -> Result<CastValue<'a>, CastError> {
        let e = match self {
            Number::Bool(b) => Exact::from_i128(i128::from(b)),
            Number::Long(v) => Exact::from_i128(i128::from(v)),
            Number::Exact(e) => e,
            // The shortest decimal that reads back as the double (`NumberUtils.decimalOf`). PLK throws for a NaN
            // or an infinity; neither has a DECIMAL value.
            Number::Double(d) => {
                let dec = Dec::from_f64(d).ok_or(CastError::OutOfRange)?;
                Exact::from_dec(&dec).ok_or(CastError::OutOfRange)?
            }
            Number::Wide(_) => return Err(CastError::OutOfRange),
        };
        let r = e
            .round(i64::from(scale), Rounding::HalfUp)
            .ok_or(CastError::OutOfRange)?;
        if exact::digit_count(r.unsigned_abs()) > u64::from(precision)
            || r.unsigned_abs() > MAX_DECIMAL_UNSCALED
        {
            return Err(CastError::OutOfRange);
        }
        Ok(CastValue::Decimal { unscaled: r, scale })
    }

    /// REAL (`JsonValueCast.kt:163-174`). A double beyond REAL's range, or a decimal that rounds to infinity, is out
    /// of range. A NaN passes PLK's check and stays NaN.
    #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
    fn real(self) -> Result<CastValue<'a>, CastError> {
        let f = match self {
            Number::Bool(b) => f32::from(u8::from(b)),
            Number::Double(d) => {
                if d.abs() > f64::from(f32::MAX) {
                    return Err(CastError::OutOfRange);
                }
                // Rounds to the nearest float, as Kotlin's `toFloat` does.
                d as f32
            }
            Number::Long(v) => v as f32,
            Number::Exact(e) => e.to_f32(),
            Number::Wide(w) => w.to_f32(),
        };
        if f.is_infinite() {
            return Err(CastError::OutOfRange);
        }
        Ok(CastValue::Real(if f == 0.0 { 0.0 } else { f }))
    }

    /// The nearest double, with no range check, as PLK's DOUBLE PRECISION branch (`JsonValueCast.kt:175-182`).
    #[allow(clippy::cast_precision_loss)]
    fn to_f64(&self) -> f64 {
        match self {
            Number::Bool(b) => f64::from(u8::from(*b)),
            Number::Long(v) => *v as f64,
            Number::Exact(e) => e.to_f64(),
            Number::Wide(w) => w.to_f64(),
            Number::Double(d) => *d,
        }
    }
}

/// PLK's `DatumDouble` stores `-0.0` as `0.0`.
fn normal_f64(x: f64) -> f64 {
    if x == 0.0 {
        0.0
    } else {
        x
    }
}

impl<'a> Exact<'a> {
    /// `None` for a kind of decimal this version doesn't know, or for digits a validated item never holds.
    fn from_json_decimal(d: &JsonDecimal<'a>) -> Option<Exact<'a>> {
        match *d {
            JsonDecimal::Small {
                mantissa, scale, ..
            } => Some(Exact::from_i128(mantissa).with_scale(i64::from(scale))),
            JsonDecimal::Exact {
                negative,
                digits,
                scale,
                ..
            } => Exact::new(negative, Cow::Borrowed(digits), 0)
                .map(|e| e.with_scale(i64::from(scale))),
            _ => None,
        }
    }

    fn from_dec(d: &Dec) -> Option<Exact<'static>> {
        let s = d.unscaled_string();
        let (negative, digits) = match s.strip_prefix('-') {
            Some(digits) => (true, digits.to_string()),
            None => (false, s),
        };
        Exact::new(negative, Cow::Owned(digits), 0).map(|e| e.with_scale(d.scale()))
    }
}

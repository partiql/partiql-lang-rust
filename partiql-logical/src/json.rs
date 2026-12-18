//! The plan nodes of `JSON_VALUE`, `JSON_QUERY` and `JSON_EXISTS` (EXPERIMENTAL).

use std::fmt;
use std::num::NonZeroU8;

use partiql_json::cast::{json_value_cast, CastError, CastValue, SqlJsonTypeError};
use partiql_json::path::PathError;
use partiql_json::JsonErrorCode;
use partiql_json_item::{JsonBuilder, JsonDate, JsonItem, JsonTime};
use partiql_value::DateTime;
use rust_decimal::Decimal as RustDecimal;

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

pub use partiql_json::ops::{IntWidth, JsonExistsOn, JsonQueryOn, JsonQuotes, JsonWrapper};
pub use partiql_json::path::JsonPath;
pub use partiql_json::SqlJsonType;

use crate::{Lit, ValueExpr};

/// The input, path and `PASSING` arguments that `JSON_VALUE`, `JSON_QUERY` and `JSON_EXISTS` share.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct JsonApiExpr {
    /// The context item: a string of JSON text, or a value of type JSON.
    pub input: Box<ValueExpr>,
    /// Whether lowering knows the input has type JSON: `JSON(...)`, or `JSON_QUERY` over such an input with no
    /// `RETURNING`.
    pub input_json: bool,
    /// The compiled path, with the `PASSING` argument of each of its variables.
    pub path: JsonPathPlan,
    /// The `PASSING` arguments, in order.
    pub passing: Vec<JsonPassingExpr>,
}

impl JsonApiExpr {
    /// The input, the path and the `PASSING` arguments.
    pub fn new(
        input: Box<ValueExpr>,
        input_json: bool,
        path: JsonPathPlan,
        passing: Vec<JsonPassingExpr>,
    ) -> Self {
        JsonApiExpr {
            input,
            input_json,
            path,
            passing,
        }
    }
}

/// A compiled path, and for each of its variable slots the position of the `PASSING` argument that binds it.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct JsonPathPlan {
    pub path: JsonPath,
    /// The position in `passing` of the argument of each slot, in slot order.
    pub slots: Vec<usize>,
}

impl JsonPathPlan {
    /// Compiles `path` with the `PASSING` names `names`, and binds its slots to them.
    pub fn compile(path: &str, names: &[&str]) -> Result<Self, PathError> {
        let path = partiql_json::path::compile(path, names)?;
        let bound = path.bind(names)?;
        let slots = (0..bound.slot_count())
            .filter_map(|i| {
                path.variables()
                    .get(i)
                    .and_then(|v| names.iter().position(|n| **n == **v))
            })
            .collect();
        Ok(JsonPathPlan { path, slots })
    }
}

/// One `PASSING` argument.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct JsonPassingExpr {
    pub value: ValueExpr,
    /// The name, as written, which binds the path variable spelled the same.
    pub name: String,
    /// `value FORMAT JSON`: a string value is JSON text, and SQL NULL is the empty sequence.
    pub format_json: bool,
    /// Whether lowering knows the value has type JSON, so that its SQL NULL is the empty sequence rather than
    /// SQL/JSON null.
    pub typed_json: bool,
    /// The integer type of the value, where lowering knows it. Otherwise it comes from the value's magnitude.
    pub int_width: Option<IntWidth>,
}

impl JsonPassingExpr {
    /// `value [FORMAT JSON] AS name`, with what lowering knows of its type.
    pub fn new(
        value: ValueExpr,
        name: String,
        format_json: bool,
        typed_json: bool,
        int_width: Option<IntWidth>,
    ) -> Self {
        JsonPassingExpr {
            value,
            name,
            format_json,
            typed_json,
            int_width,
        }
    }
}

/// What `JSON_VALUE` returns for an empty result (`ON EMPTY`) or an error (`ON ERROR`).
#[derive(Debug, Clone, Eq, PartialEq, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum JsonValueOn {
    /// `NULL ON ...`, or no clause.
    #[default]
    Null,
    /// `DEFAULT literal ON ...`: the literal, already cast to the `RETURNING` type.
    Default(Lit),
}

/// `JSON_VALUE(...)`, SQL:2023's `<JSON value function>` (Subclause 6.28).
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct JsonValueExpr {
    pub api: JsonApiExpr,
    /// The `RETURNING` type. It is STRING without the clause.
    pub returning: SqlJsonType,
    pub on_empty: JsonValueOn,
    pub on_error: JsonValueOn,
}

impl JsonValueExpr {
    /// `JSON_VALUE` with `RETURNING returning` and `NULL` for both behaviors.
    pub fn new(api: JsonApiExpr, returning: SqlJsonType) -> Self {
        JsonValueExpr {
            api,
            returning,
            on_empty: JsonValueOn::Null,
            on_error: JsonValueOn::Null,
        }
    }
}

/// `JSON_QUERY(...)`, SQL:2023's `<JSON query>` (Subclause 6.35).
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct JsonQueryExpr {
    pub api: JsonApiExpr,
    /// The `RETURNING` type, a character string type, or `None` without the clause.
    pub returning: Option<SqlJsonType>,
    pub wrapper: JsonWrapper,
    pub quotes: JsonQuotes,
    pub on_empty: JsonQueryOn,
    pub on_error: JsonQueryOn,
}

impl JsonQueryExpr {
    /// `JSON_QUERY` with the default clauses: no `RETURNING`, `WITHOUT WRAPPER`, `KEEP QUOTES` and `NULL` for both
    /// behaviors.
    pub fn new(api: JsonApiExpr) -> Self {
        JsonQueryExpr {
            api,
            returning: None,
            wrapper: JsonWrapper::default(),
            quotes: JsonQuotes::default(),
            on_empty: JsonQueryOn::default(),
            on_error: JsonQueryOn::default(),
        }
    }
}

/// `JSON_EXISTS(...)`, SQL:2023's `<JSON exists predicate>` (Subclause 8.23).
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct JsonExistsExpr {
    pub api: JsonApiExpr,
    pub on_error: JsonExistsOn,
}

impl JsonExistsExpr {
    /// `JSON_EXISTS` with `FALSE ON ERROR`.
    pub fn new(api: JsonApiExpr) -> Self {
        JsonExistsExpr {
            api,
            on_error: JsonExistsOn::default(),
        }
    }
}

/// Why a JSON plan node, or a `DEFAULT` literal, is refused (EXPERIMENTAL). [`code`](Self::code) is PLK's error
/// code. A message names the code's cause, never a literal's text.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum JsonPlanError {
    /// The path, or its `PASSING` names.
    Path(PathError),
    /// The `RETURNING` type's parameters.
    Type(SqlJsonTypeError),
    /// A `DEFAULT` literal that fails its cast to the `RETURNING` type.
    Cast(CastError),
    /// FEATURE_NOT_SUPPORTED, naming the feature.
    NotSupported(String),
    /// A plan that lowering would not build, such as one whose stored path IR or `DEFAULT` differs from what its
    /// text gives. INTERNAL_ERROR.
    Invalid(&'static str),
}

impl JsonPlanError {
    /// PLK's error code.
    pub fn code(&self) -> JsonErrorCode {
        match self {
            JsonPlanError::Path(e) => match e.code() {
                partiql_json::path::PathErrorCode::InvalidJsonPath => {
                    JsonErrorCode::InvalidJsonPath
                }
                partiql_json::path::PathErrorCode::JsonLimitExceeded => {
                    JsonErrorCode::JsonLimitExceeded
                }
                partiql_json::path::PathErrorCode::FeatureNotSupported => {
                    JsonErrorCode::FeatureNotSupported
                }
                _ => JsonErrorCode::InternalError,
            },
            JsonPlanError::Type(e) => e.code(),
            JsonPlanError::Cast(e) => e.code(),
            JsonPlanError::NotSupported(_) => JsonErrorCode::FeatureNotSupported,
            JsonPlanError::Invalid(_) => JsonErrorCode::InternalError,
        }
    }
}

impl fmt::Display for JsonPlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            JsonPlanError::Path(e) => write!(f, "{e}"),
            JsonPlanError::Type(e) => write!(f, "{e}"),
            JsonPlanError::Cast(e) => write!(f, "the DEFAULT literal: {e}"),
            JsonPlanError::NotSupported(feature) => write!(f, "Feature not supported: {feature}."),
            JsonPlanError::Invalid(reason) => write!(f, "an invalid JSON plan node: {reason}"),
        }
    }
}

impl std::error::Error for JsonPlanError {}

/// Casts the `DEFAULT` literal `lit` to `ty`, as PLK's hidden `json_value_default` does when a query compiles.
/// `today` is the date a TIME takes when cast to a TIMESTAMP.
///
/// NULL, and a string that casts to SQL NULL, give [`JsonValueOn::Null`]. MISSING, a collection, a tuple and an
/// embedded Ion literal are FEATURE_NOT_SUPPORTED. A cast that fails is the cast's error.
pub fn cast_default(
    lit: &Lit,
    ty: &SqlJsonType,
    today: JsonDate,
) -> Result<JsonValueOn, JsonPlanError> {
    ty.check().map_err(JsonPlanError::Type)?;
    let item = match lit {
        Lit::Null => return Ok(JsonValueOn::Null),
        Lit::Missing => return Err(not_supported("DEFAULT MISSING in JSON_VALUE")),
        Lit::Struct(_) | Lit::Bag(_) | Lit::List(_) => {
            return Err(not_supported(
                "a DEFAULT collection or tuple literal in JSON_VALUE",
            ))
        }
        Lit::Variant(..) => {
            return Err(not_supported(
                "a DEFAULT embedded Ion literal in JSON_VALUE",
            ))
        }
        Lit::Interval(_) => return Err(JsonPlanError::Cast(CastError::Undefined)),
        _ => scalar_item(lit)?,
    };
    let scalar = item
        .scalar()
        .ok_or(JsonPlanError::Invalid("a DEFAULT literal is not a scalar"))?;
    let value = json_value_cast(&scalar, ty, today).map_err(JsonPlanError::Cast)?;
    Ok(match lit_of(value)? {
        Lit::Null => JsonValueOn::Null,
        lit => JsonValueOn::Default(lit),
    })
}

fn not_supported(feature: &str) -> JsonPlanError {
    JsonPlanError::NotSupported(feature.to_string())
}

/// A scalar literal as an SQL/JSON item that holds it.
fn scalar_item(lit: &Lit) -> Result<JsonItem, JsonPlanError> {
    let invalid = |_| JsonPlanError::Invalid("a DEFAULT literal can't be held in an SQL/JSON item");
    let mut b = JsonBuilder::new();
    let int = |b: &mut JsonBuilder, i: i64| match i32::try_from(i) {
        Ok(i) => b.int(i),
        Err(_) => b.bigint(i),
    };
    match lit {
        Lit::Int8(i) => int(&mut b, i64::from(*i)),
        Lit::Int16(i) => int(&mut b, i64::from(*i)),
        Lit::Int32(i) => int(&mut b, i64::from(*i)),
        Lit::Int64(i) => int(&mut b, *i),
        Lit::Decimal(d) => {
            let scale = u16::try_from(d.scale()).map_err(|_| {
                JsonPlanError::Invalid("a DEFAULT literal can't be held in an SQL/JSON item")
            })?;
            b.decimal_i128(d.mantissa(), scale)
        }
        Lit::Double(d) => b.double(d.0),
        Lit::Bool(v) => b.bool(*v),
        Lit::String(s) => b.string(s),
        Lit::DateTime(dt) => datetime(&mut b, dt),
        _ => return Err(not_supported("this DEFAULT literal in JSON_VALUE")),
    }
    .map_err(invalid)?;
    b.finish().map_err(invalid)
}

fn datetime(b: &mut JsonBuilder, dt: &DateTime) -> Result<(), partiql_json_item::BuildError> {
    let date = |d: &time::Date| JsonDate {
        year: i16::try_from(d.year()).unwrap_or(i16::MAX),
        month: u8::from(d.month()),
        day: d.day(),
    };
    let time = |t: &time::Time| {
        let (hour, minute, second, nanosecond) = t.as_hms_nano();
        JsonTime {
            hour,
            minute,
            second,
            nanosecond,
        }
    };
    let minutes = |o: &time::UtcOffset| o.whole_minutes();
    match dt {
        DateTime::Date(d) => b.date(date(d)),
        DateTime::Time(t) => b.time(time(t), None),
        DateTime::TimeWithTz(t, o) => b.time(time(t), Some(minutes(o))),
        DateTime::Timestamp(ts) => b.timestamp(date(&ts.date()), time(&ts.time()), None),
        DateTime::TimestampWithTz(ts) => b.timestamp(
            date(&ts.date()),
            time(&ts.time()),
            Some(minutes(&ts.offset())),
        ),
        _ => b.null(),
    }
}

/// The literal of a cast's result.
fn lit_of(v: CastValue<'_>) -> Result<Lit, JsonPlanError> {
    let month =
        |m: u8| NonZeroU8::new(m).ok_or(JsonPlanError::Invalid("a DEFAULT has an invalid month"));
    Ok(match v {
        CastValue::Null => Lit::Null,
        CastValue::String(s) => Lit::String(s.into_owned()),
        CastValue::Boolean(b) => Lit::Bool(b),
        CastValue::Integer(i) => Lit::Int64(i),
        CastValue::Decimal { unscaled, scale } => Lit::Decimal(
            RustDecimal::try_from_i128_with_scale(unscaled, scale)
                .map_err(|_| JsonPlanError::Cast(CastError::OutOfRange))?,
        ),
        CastValue::Real(f) => Lit::Double(f64::from(f).into()),
        CastValue::Double(f) => Lit::Double(f.into()),
        CastValue::Date(d) => Lit::DateTime(DateTime::from_ymd(
            i32::from(d.year),
            month(d.month)?,
            d.day,
        )),
        CastValue::Time(t) => Lit::DateTime(DateTime::from_hms_nano(
            t.hour,
            t.minute,
            t.second,
            t.nanosecond,
        )),
        CastValue::TimeTz(t, offset) => {
            let h = i8::try_from(offset / 60).unwrap_or(0);
            let m = i8::try_from(offset % 60).unwrap_or(0);
            Lit::DateTime(DateTime::from_hms_nano_tz(
                t.hour,
                t.minute,
                t.second,
                t.nanosecond,
                Some(h),
                Some(m),
            ))
        }
        CastValue::Timestamp(d, t) => Lit::DateTime(DateTime::from_ymdhms_nano_offset_minutes(
            i32::from(d.year),
            month(d.month)?,
            d.day,
            t.hour,
            t.minute,
            t.second,
            t.nanosecond,
            None,
        )),
        CastValue::TimestampTz(d, t, offset) => {
            Lit::DateTime(DateTime::from_ymdhms_nano_offset_minutes(
                i32::from(d.year),
                month(d.month)?,
                d.day,
                t.hour,
                t.minute,
                t.second,
                t.nanosecond,
                Some(i32::from(offset)),
            ))
        }
        _ => return Err(JsonPlanError::Invalid("a cast result of an unknown kind")),
    })
}

impl crate::JsonExpr {
    /// Checks the node as lowering does, for a plan that lowering did not build, such as a deserialized one. It
    /// recompiles the path from its text and requires the same variables and slots, checks the `RETURNING` type,
    /// and requires each `DEFAULT` to be a value of that type, which it casts to itself. Both engines call it
    /// before they compile such a plan.
    pub fn validate(&self) -> Result<(), JsonPlanError> {
        use crate::JsonExpr;
        let (api, returning) = match self {
            JsonExpr::Parse(_) => return Ok(()),
            JsonExpr::Value(v) => {
                v.returning.check().map_err(JsonPlanError::Type)?;
                for on in [&v.on_empty, &v.on_error] {
                    if let JsonValueOn::Default(lit) = on {
                        if lit == &Lit::Null
                            || cast_default(lit, &v.returning, VALIDATE_TODAY)? != *on
                        {
                            return Err(JsonPlanError::Invalid(
                                "a DEFAULT is not a value of the RETURNING type",
                            ));
                        }
                    }
                }
                (&v.api, Some(v.returning))
            }
            JsonExpr::Query(q) => (&q.api, q.returning),
            JsonExpr::Exists(e) => (&e.api, None),
        };
        if let Some(ty) = returning {
            ty.check().map_err(JsonPlanError::Type)?;
        }
        let names: Vec<&str> = api.passing.iter().map(|p| p.name.as_str()).collect();
        let compiled =
            JsonPathPlan::compile(api.path.path.source(), &names).map_err(JsonPlanError::Path)?;
        if compiled != api.path {
            return Err(JsonPlanError::Invalid(
                "the path IR or its slots are not those of its text",
            ));
        }
        Ok(())
    }
}

/// The date a validation casts with. A `DEFAULT` is already of the `RETURNING` type, so its cast to that type
/// never reads it.
const VALIDATE_TODAY: JsonDate = JsonDate {
    year: 1970,
    month: 1,
    day: 1,
};

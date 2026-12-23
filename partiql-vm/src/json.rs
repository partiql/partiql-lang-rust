//! `JSON(...)`, `JSON_VALUE`, `JSON_QUERY` and `JSON_EXISTS` in the VM (EXPERIMENTAL).
//!
//! The semantics are `partiql_json::ops`, which the legacy engine runs too. This module converts VM values at the
//! edge:
//! - A value of type JSON is the bytes of one SQL/JSON item's node (`ValueRef::Json`). The operators read it in
//!   place, and a result that is a node of the input or of a `PASSING` argument stays a sub-slice of it.
//! - A result the operator builds, such as a wrapper array or a string, is copied into the scratch bank.
//! - An Ion value is lowered first, as in the legacy engine. One that can't be lowered is a value of another type.
//!
//! An error that [`JsonError::is_fatal`] stops the query in both modes. The others, such as TYPE_UNEXPECTED for an
//! input that is neither a string nor JSON, stop it in strict mode and give MISSING in permissive mode.
//!
//! One result differs from the legacy engine on purpose: a `RETURNING TIME` or `TIMESTAMP` result is rounded to
//! microseconds, as the VM rounds every datetime it takes in, where the legacy engine keeps nanoseconds.

use crate::arena::Arena;
use crate::compare::type_name;
use crate::error::{EngineError, Result};
use crate::expr::Expr;
use crate::value::{variant, Date, Offset, Time, Timestamp, ValueOwned, ValueRef, MAX_PRECISION};
use partiql_json::cast::{padded_default, CastValue, SqlJsonType};
use partiql_json::ops::{
    json_exists, json_query, json_value, today_utc, ClockDate, ExistsOutcome, JsonExistsOn,
    JsonOpSite, JsonOut, JsonQueryOptions, JsonValueOptions, OpCx, OpScratch, PassingSpec,
    QueryOutcome, SqlIn, ValueOutcome,
};
use partiql_json::{JsonError, JsonTextParser};
use partiql_json_item::{JsonDate, JsonItem, JsonTime, JsonView, TAPE_VERSION};
use partiql_logical::{JsonExpr, JsonValueOn, ValueExpr};
use rust_decimal::Decimal as RustDecimal;

/// The item a node's bytes hold, copied out of the VM.
pub(crate) fn item_of(node: &[u8]) -> Result<JsonItem> {
    let mut stored = Vec::with_capacity(node.len() + 1);
    stored.push(TAPE_VERSION);
    stored.extend_from_slice(node);
    JsonItem::from_stored(&stored).map_err(|e| {
        EngineError::IllegalState(format!("a value of type JSON that is not an item: {e}"))
    })
}

/// Which JSON operator a call runs, with its clauses.
#[derive(Clone, Debug)]
pub(crate) enum JsonOp {
    /// `JSON(...)`.
    Parse { unique_keys: bool },
    /// `JSON_VALUE`, with its `DEFAULT ... ON EMPTY` and `DEFAULT ... ON ERROR` values, cast and padded.
    Value {
        site: JsonOpSite,
        options: JsonValueOptions,
        on_empty: ValueOwned,
        on_error: ValueOwned,
    },
    Query {
        site: JsonOpSite,
        options: JsonQueryOptions,
    },
    Exists {
        site: JsonOpSite,
        on_error: JsonExistsOn,
    },
}

impl JsonOp {
    /// Whether a cast of this operator may read today's date: `JSON_VALUE ... RETURNING TIMESTAMP`.
    pub(crate) fn reads_today(&self) -> bool {
        matches!(
            self,
            JsonOp::Value { options, .. }
                if matches!(options.returning, SqlJsonType::Timestamp | SqlJsonType::TimestampTz)
        )
    }
}

/// One JSON operator call in an expression: the operator, its input and its `PASSING` arguments.
#[derive(Clone, Debug)]
pub struct JsonCall {
    pub(crate) op: JsonOp,
    pub(crate) input: Expr,
    pub(crate) passing: Vec<Expr>,
}

/// The buffers of one call site, kept from row to row within one execution.
pub(crate) enum SiteScratch {
    Parse(JsonTextParser),
    Op(OpScratch),
}

impl SiteScratch {
    pub(crate) fn new(op: &JsonOp) -> Self {
        match op {
            JsonOp::Parse { .. } => SiteScratch::Parse(JsonTextParser::new()),
            _ => SiteScratch::Op(OpScratch::new()),
        }
    }

    /// The buffers of a query operator's site. A site whose buffers are a parser's breaks the compiler's
    /// invariant, so it is an internal error, not a fresh set of buffers.
    fn op(&mut self) -> std::result::Result<&mut OpScratch, JsonError> {
        match self {
            SiteScratch::Op(s) => Ok(s),
            SiteScratch::Parse(_) => Err(scratch_mismatch()),
        }
    }

    /// The parser of a `JSON(...)` site, with the same check as [`SiteScratch::op`].
    fn parser(&mut self) -> std::result::Result<&mut JsonTextParser, JsonError> {
        match self {
            SiteScratch::Parse(p) => Ok(p),
            SiteScratch::Op(_) => Err(scratch_mismatch()),
        }
    }
}

fn scratch_mismatch() -> JsonError {
    JsonError::internal("a JSON operator site whose buffers are for another operator")
}

/// The expressions a JSON operator reads: its input, then its `PASSING` values.
pub(crate) fn operands(json: &JsonExpr) -> Vec<&ValueExpr> {
    let api = match json {
        JsonExpr::Parse(parse) => return vec![&*parse.input],
        JsonExpr::Value(v) => &v.api,
        JsonExpr::Query(q) => &q.api,
        JsonExpr::Exists(e) => &e.api,
        _ => return vec![],
    };
    std::iter::once(&*api.input)
        .chain(api.passing.iter().map(|p| &p.value))
        .collect()
}

/// `json` as a call, its operands lowered with `lower`. The node is checked again first, as lowering checks it,
/// since the plan may not come from `partiql-logical-planner`: a deserialized plan is untrusted.
pub(crate) fn lower_call(
    json: &JsonExpr,
    lower: impl Fn(&ValueExpr) -> Result<Expr>,
) -> Result<Expr> {
    json.validate()
        .map_err(|e| EngineError::InvalidPlan(format!("{}: {e}", e.code().name())))?;
    let api = match json {
        JsonExpr::Parse(parse) => {
            return Ok(Expr::Json(Box::new(JsonCall {
                op: JsonOp::Parse {
                    unique_keys: parse.unique_keys,
                },
                input: lower(&parse.input)?,
                passing: vec![],
            })))
        }
        JsonExpr::Value(v) => &v.api,
        JsonExpr::Query(q) => &q.api,
        JsonExpr::Exists(e) => &e.api,
        _ => return Err(EngineError::UnsupportedExpr(format!("{json:?}"))),
    };
    let names: Vec<&str> = api.passing.iter().map(|p| p.name.as_str()).collect();
    let specs = api
        .passing
        .iter()
        .map(|p| PassingSpec::new(p.format_json, p.typed_json, p.int_width))
        .collect();
    let site = JsonOpSite::new(&api.path.path, &names, specs)
        .map_err(|e| EngineError::InvalidPlan(e.to_string()))?;
    let op = match json {
        JsonExpr::Value(v) => JsonOp::Value {
            site,
            options: JsonValueOptions::new(
                v.returning,
                matches!(v.on_empty, JsonValueOn::Default(_)),
                matches!(v.on_error, JsonValueOn::Default(_)),
            ),
            on_empty: default_value(&v.on_empty, &v.returning)?,
            on_error: default_value(&v.on_error, &v.returning)?,
        },
        JsonExpr::Query(q) => JsonOp::Query {
            site,
            options: JsonQueryOptions::new(
                q.returning,
                q.wrapper,
                q.quotes,
                q.on_empty,
                q.on_error,
            ),
        },
        JsonExpr::Exists(e) => JsonOp::Exists {
            site,
            on_error: e.on_error,
        },
        _ => return Err(EngineError::UnsupportedExpr(format!("{json:?}"))),
    };
    Ok(Expr::Json(Box::new(JsonCall {
        op,
        input: lower(&api.input)?,
        passing: api
            .passing
            .iter()
            .map(|p| lower(&p.value))
            .collect::<Result<_>>()?,
    })))
}

/// A `DEFAULT` of `JSON_VALUE` as a VM value. Lowering has cast it to the `RETURNING` type, and keeps a CHAR(n)
/// one unpadded, so it is padded here, once, with the bound [`padded_default`] checks.
fn default_value(on: &JsonValueOn, returning: &SqlJsonType) -> Result<ValueOwned> {
    let lit = match on {
        JsonValueOn::Default(lit) => lit,
        _ => return Ok(ValueOwned::Null),
    };
    Ok(match crate::expr::lit_to_value(lit)? {
        ValueOwned::String(s) => ValueOwned::String(
            padded_default(s, returning).map_err(|e| EngineError::InvalidPlan(e.to_string()))?,
        ),
        value => value,
    })
}

/// Runs one call on `input` and `passing`, its results made in `arena`.
pub(crate) fn run<'a>(
    op: &JsonOp,
    scratch: &mut SiteScratch,
    input: ValueRef<'a>,
    passing: &[ValueRef<'a>],
    arena: &'a Arena,
    cx: &OpCx,
) -> std::result::Result<ValueRef<'a>, JsonError> {
    let input = lowered(input, arena);
    // One vector per row, and none without `PASSING`: an empty `Vec` doesn't allocate. It can't be kept on the
    // site, since it borrows this row's values.
    let args: Vec<SqlIn<'a>> = passing.iter().map(|v| sql_in(lowered(*v, arena))).collect();
    match op {
        JsonOp::Parse { unique_keys } => parse(input, *unique_keys, scratch.parser()?, arena),
        JsonOp::Value {
            site,
            options,
            on_empty,
            on_error,
        } => Ok(
            match json_value(site, options, sql_in(input), &args, scratch.op()?, cx)? {
                ValueOutcome::Missing => ValueRef::Missing,
                ValueOutcome::Null => ValueRef::Null,
                ValueOutcome::EmptyDefault => owned_in(on_empty, arena),
                ValueOutcome::ErrorDefault => owned_in(on_error, arena),
                ValueOutcome::Value(v) => cast_value(v, arena)?,
                _ => {
                    return Err(JsonError::internal(
                        "a JSON_VALUE outcome of an unknown kind",
                    ))
                }
            },
        ),
        JsonOp::Query { site, options } => Ok(
            match json_query(site, options, sql_in(input), &args, scratch.op()?, cx)? {
                QueryOutcome::Missing => ValueRef::Missing,
                QueryOutcome::Null => ValueRef::Null,
                QueryOutcome::Text(s) => ValueRef::Str(variant::alloc_str(arena, &s)),
                QueryOutcome::Json(out) => ValueRef::Json(json_out(out, arena)?),
                _ => {
                    return Err(JsonError::internal(
                        "a JSON_QUERY outcome of an unknown kind",
                    ))
                }
            },
        ),
        JsonOp::Exists { site, on_error } => Ok(
            match json_exists(site, *on_error, sql_in(input), &args, scratch.op()?, cx)? {
                ExistsOutcome::Missing => ValueRef::Missing,
                ExistsOutcome::Null => ValueRef::Null,
                ExistsOutcome::Bool(b) => ValueRef::Bool(b),
                _ => {
                    return Err(JsonError::internal(
                        "a JSON_EXISTS outcome of an unknown kind",
                    ))
                }
            },
        ),
    }
}

/// `JSON(...)`, as PLK runs it: MISSING gives MISSING, NULL gives NULL, a string is parsed, and any other value
/// is FUNCTION_TYPE_MISMATCH.
fn parse<'a>(
    input: ValueRef<'a>,
    unique_keys: bool,
    parser: &mut JsonTextParser,
    arena: &'a Arena,
) -> std::result::Result<ValueRef<'a>, JsonError> {
    let text = match input {
        ValueRef::Missing => return Ok(ValueRef::Missing),
        ValueRef::Null => return Ok(ValueRef::Null),
        ValueRef::Str(text) => text,
        other => return Err(JsonError::function_type_mismatch(type_name(&other))),
    };
    let item = parser.parse(text, unique_keys)?;
    Ok(ValueRef::Json(arena.alloc_slice(item.view().as_bytes())))
}

/// A value as an operator argument sees it: an Ion value lowered, or kept when it can't be.
fn lowered<'a>(value: ValueRef<'a>, arena: &'a Arena) -> ValueRef<'a> {
    variant::lower(value, arena).unwrap_or(value)
}

/// A VM value as an operator argument.
fn sql_in(value: ValueRef<'_>) -> SqlIn<'_> {
    match value {
        ValueRef::Missing => SqlIn::Missing,
        ValueRef::Null => SqlIn::Null,
        ValueRef::Bool(b) => SqlIn::Bool(b),
        ValueRef::I64(i) => SqlIn::Int(i),
        ValueRef::F64(f) => SqlIn::Double(f),
        ValueRef::Decimal(d) => SqlIn::Decimal {
            mantissa: d.mantissa(),
            scale: d.scale(),
        },
        ValueRef::Str(s) => SqlIn::String(s),
        ValueRef::Date(d) => json_date(d).map_or(SqlIn::UnsupportedDatetime("DATE"), SqlIn::Date),
        ValueRef::Time(t) => SqlIn::Time(json_time(t), t.offset().get()),
        ValueRef::Timestamp(ts) => {
            let (date, time) = ts.local();
            match json_date(date) {
                Some(date) => SqlIn::Timestamp(date, json_time(time), ts.offset().get()),
                None => SqlIn::UnsupportedDatetime(type_name(&value)),
            }
        }
        ValueRef::Json(node) => SqlIn::Json(JsonView::from_trusted(node)),
        other => SqlIn::Other(type_name(&other)),
    }
}

fn json_date(d: Date) -> Option<JsonDate> {
    let (year, month, day) = d.ymd();
    Some(JsonDate {
        year: i16::try_from(year).ok()?,
        month,
        day,
    })
}

fn json_time(t: Time) -> JsonTime {
    let (hour, minute, second, micros) = t.hms_micro();
    JsonTime {
        hour,
        minute,
        second,
        nanosecond: micros * 1_000,
    }
}

/// A `DEFAULT` value, copied into `arena`.
fn owned_in<'a>(value: &ValueOwned, arena: &'a Arena) -> ValueRef<'a> {
    crate::plan::copy_value_ref_to_bank(ValueRef::from_owned(value, arena), arena)
}

/// A JSON result's bytes: a node of the input or an argument as it is, or a built item copied into `arena`.
fn json_out<'a>(out: JsonOut<'a>, arena: &'a Arena) -> std::result::Result<&'a [u8], JsonError> {
    Ok(match out {
        JsonOut::Input(view) | JsonOut::Passing(_, view) => view.as_bytes(),
        JsonOut::Item(item) => arena.alloc_slice(item.view().as_bytes()),
        _ => {
            return Err(JsonError::internal(
                "a JSON_QUERY result of an unknown kind",
            ))
        }
    })
}

/// The fractional digits of `nanos`, written without trailing zeros, at most the VM's.
fn precision(nanos: u32) -> u8 {
    let digits = format!("{nanos:09}").trim_end_matches('0').len();
    u8::try_from(digits)
        .unwrap_or(MAX_PRECISION)
        .min(MAX_PRECISION)
}

/// A `RETURNING` cast's result as a VM value. A REAL is its `f32` value widened, since the VM has no 32-bit
/// float. A datetime is rounded to microseconds, as the VM rounds every datetime it takes in.
fn cast_value<'a>(
    v: CastValue<'static>,
    arena: &'a Arena,
) -> std::result::Result<ValueRef<'a>, JsonError> {
    let bad = || JsonError::internal("a RETURNING cast result that is not a VM value");
    let date = |d: JsonDate| Date::from_ymd(i32::from(d.year), d.month, d.day).ok_or_else(bad);
    let offset = |minutes: Option<i16>| match minutes {
        Some(m) => Offset::minutes(i32::from(m)).ok_or_else(bad),
        None => Ok(Offset::NONE),
    };
    let time = |t: JsonTime, o: Option<i16>| {
        Time::from_hms_nano(
            t.hour,
            t.minute,
            t.second,
            t.nanosecond,
            offset(o)?,
            precision(t.nanosecond),
        )
        .ok_or_else(bad)
    };
    let timestamp = |d: JsonDate, t: JsonTime, o: Option<i16>| {
        Timestamp::from_local_nano(
            date(d)?,
            (t.hour, t.minute, t.second),
            t.nanosecond,
            offset(o)?,
            precision(t.nanosecond),
        )
        .ok_or_else(bad)
    };
    Ok(match v {
        CastValue::Null => ValueRef::Null,
        CastValue::String(s) => ValueRef::Str(variant::alloc_str(arena, &s)),
        CastValue::Boolean(b) => ValueRef::Bool(b),
        CastValue::Integer(i) => ValueRef::I64(i),
        CastValue::Decimal { unscaled, scale } => ValueRef::Decimal(
            RustDecimal::try_from_i128_with_scale(unscaled, scale).map_err(|_| bad())?,
        ),
        CastValue::Real(f) => ValueRef::F64(f64::from(f)),
        CastValue::Double(f) => ValueRef::F64(f),
        CastValue::Date(d) => ValueRef::Date(date(d)?),
        CastValue::Time(t) => ValueRef::Time(time(t, None)?),
        CastValue::TimeTz(t, o) => ValueRef::Time(time(t, Some(o))?),
        CastValue::Timestamp(d, t) => ValueRef::Timestamp(timestamp(d, t, None)?),
        CastValue::TimestampTz(d, t, o) => ValueRef::Timestamp(timestamp(d, t, Some(o))?),
        _ => return Err(bad()),
    })
}

/// Today's date in UTC from a clock, for a TIME that `RETURNING TIMESTAMP` casts. A clock that holds no date, or
/// whose date in UTC is out of range, is an internal error ([`today_utc`]).
pub(crate) fn today(now: &partiql_value::DateTime) -> std::result::Result<JsonDate, JsonError> {
    today_utc(clock_date(now))
}

/// The UTC date of a clock. A TIMESTAMP WITH TIME ZONE is converted with `checked_to_offset`, so a clock at the
/// edge of the supported range is an error, not a panic.
pub(crate) fn clock_date(now: &partiql_value::DateTime) -> ClockDate {
    use partiql_value::DateTime as D;
    let date = match now {
        D::TimestampWithTz(ts) => match ts.checked_to_offset(time::UtcOffset::UTC) {
            Some(utc) => utc.date(),
            None => return ClockDate::OutOfRange,
        },
        D::Timestamp(ts) => ts.date(),
        D::Date(d) => *d,
        _ => return ClockDate::NoDate,
    };
    ClockDate::Date {
        year: date.year(),
        month: u8::from(date.month()),
        day: date.day(),
    }
}

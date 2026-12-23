//! `JSON(text [FORMAT JSON] [WITH | WITHOUT UNIQUE [KEYS]])`, and `JSON_VALUE`, `JSON_QUERY` and `JSON_EXISTS`
//! (EXPERIMENTAL).

use crate::error::EvaluationError;
use crate::eval::expr::{value_type_name, EvalExpr};
use crate::eval::EvalContext;
use partiql_json::cast::{CastValue, SqlJsonType};
use partiql_json::ops::{
    json_exists, json_query, json_value, today_utc, ClockDate, ExistsOutcome, JsonExistsOn,
    JsonOpSite, JsonOut, JsonQueryOptions, JsonValueOptions, OpCx, OpScratch, QueryOutcome, SqlIn,
    ValueOutcome, UNUSED_DATE,
};
use partiql_json::path::PathLimits;
use partiql_json::{JsonError, JsonTextParser};
use partiql_value::datum::{DatumLower, RefTupleView};
use partiql_value::json::{JsonBuilder, JsonDate, JsonItem, JsonTime};
use partiql_value::{DateTime, Value};
use rust_decimal::Decimal as RustDecimal;
use std::borrow::Cow;
use std::cell::RefCell;
use std::fmt::{Debug, Formatter};

/// Parses its input, JSON text, into a value of type JSON, as PLK's `JSON(...)` does.
///
/// | Input | Result | Error added |
/// |---|---|---|
/// | MISSING | MISSING | None |
/// | NULL | NULL | None |
/// | A string that is JSON text | The value of type JSON | None |
/// | A string that is not, or repeats a key `WITH UNIQUE KEYS`, or holds a number too large | MISSING | In strict mode |
/// | A string over a limit, or with a lone surrogate | MISSING | Always. It is fatal in both modes |
/// | Any other value | MISSING | FUNCTION_TYPE_MISMATCH, in strict mode |
///
/// An Ion value is lowered first, so an Ion string parses. The node doesn't go through `ArgCheckEvalExpr`, which
/// would report MISSING as an error in strict mode.
pub(crate) struct EvalJsonParse {
    input: Box<dyn EvalExpr>,
    unique_keys: bool,
    strict: bool,
    /// Kept from row to row, so its buffers are reused.
    parser: RefCell<JsonTextParser>,
}

impl EvalJsonParse {
    pub(crate) fn new(input: Box<dyn EvalExpr>, unique_keys: bool, strict: bool) -> Self {
        EvalJsonParse {
            input,
            unique_keys,
            strict,
            parser: RefCell::new(JsonTextParser::new()),
        }
    }

    fn parse(&self, text: &str) -> Result<Value, JsonError> {
        let item = match self.parser.try_borrow_mut() {
            Ok(mut parser) => parser.parse(text, self.unique_keys),
            // Defensive: nothing else is evaluated while the parser is borrowed, so the borrow always succeeds. If
            // a later change breaks that, a fresh parser gives the same result.
            Err(_) => partiql_json::parse(text, self.unique_keys),
        }?;
        Ok(Value::from(item))
    }

    fn fail<'o>(&self, error: JsonError, ctx: &dyn EvalContext) -> Cow<'o, Value> {
        if self.strict || error.is_fatal() {
            ctx.add_error(EvaluationError::Json(error));
        }
        Cow::Owned(Value::Missing)
    }
}

impl Debug for EvalJsonParse {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EvalJsonParse")
            .field("input", &self.input)
            .field("unique_keys", &self.unique_keys)
            .field("strict", &self.strict)
            .finish_non_exhaustive()
    }
}

impl EvalExpr for EvalJsonParse {
    fn evaluate<'a, 'c, 'o>(
        &'a self,
        bindings: &'a dyn RefTupleView<'a, Value>,
        ctx: &'c dyn EvalContext,
    ) -> Cow<'o, Value>
    where
        'c: 'a,
        'a: 'o,
    {
        // The evaluator checks for errors only after a whole operator. Once the query has failed, don't parse the
        // texts of its other rows.
        if ctx.has_errors() && (self.strict || ctx.has_fatal_error()) {
            return Cow::Owned(Value::Missing);
        }
        let input = self.input.evaluate(bindings, ctx);
        // An Ion value that fails to lower can come from data, and it isn't a string, so it is FUNCTION_TYPE_MISMATCH
        // like any other value that isn't one.
        let input = match input.as_ref().lower() {
            Ok(lowered) => lowered,
            Err(_) => {
                return self.fail(
                    JsonError::function_type_mismatch(value_type_name(input.as_ref())),
                    ctx,
                )
            }
        };
        match input.as_ref() {
            Value::Missing => Cow::Owned(Value::Missing),
            Value::Null => Cow::Owned(Value::Null),
            Value::String(text) => match self.parse(text) {
                Ok(value) => Cow::Owned(value),
                Err(error) => self.fail(error, ctx),
            },
            other => self.fail(
                JsonError::function_type_mismatch(value_type_name(other)),
                ctx,
            ),
        }
    }
}

/// Which query operator an [`EvalJsonOp`] runs, with its clauses.
pub(crate) enum JsonOpKind {
    /// `JSON_VALUE`, with its `DEFAULT ... ON EMPTY` and `DEFAULT ... ON ERROR` values, already cast and padded.
    Value {
        options: JsonValueOptions,
        on_empty: Value,
        on_error: Value,
    },
    Query(JsonQueryOptions),
    Exists(JsonExistsOn),
}

/// `JSON_VALUE`, `JSON_QUERY` or `JSON_EXISTS` on the legacy engine. The semantics are `partiql_json::ops`; this
/// node converts values at the edge.
///
/// - It evaluates the input and every `PASSING` argument first, as PLK does, so an argument's error comes even on a
///   NULL input. An Ion value is lowered to a PartiQL value first.
/// - A value of type JSON is handed to the operator by reference, and a result that is a node of it shares its
///   tape.
/// - TYPE_UNEXPECTED, for an input that is neither a string nor JSON, is MISSING in permissive mode and an error in
///   strict mode. Every other error the operator returns is fatal in both modes.
/// - Once the query has a fatal error, or any error in strict mode, it returns MISSING without running, so a
///   large scan doesn't run the rest of its rows.
pub(crate) struct EvalJsonOp {
    kind: JsonOpKind,
    site: JsonOpSite,
    input: Box<dyn EvalExpr>,
    passing: Vec<Box<dyn EvalExpr>>,
    strict: bool,
    /// Kept from row to row, so its buffers are reused.
    scratch: RefCell<OpScratch>,
}

impl EvalJsonOp {
    pub(crate) fn new(
        kind: JsonOpKind,
        site: JsonOpSite,
        input: Box<dyn EvalExpr>,
        passing: Vec<Box<dyn EvalExpr>>,
        strict: bool,
    ) -> Self {
        EvalJsonOp {
            kind,
            site,
            input,
            passing,
            strict,
            scratch: RefCell::new(OpScratch::new()),
        }
    }

    /// Whether a cast of this operator may read today's date: `JSON_VALUE ... RETURNING TIMESTAMP`.
    fn reads_today(&self) -> bool {
        matches!(
            self.kind,
            JsonOpKind::Value { options, .. }
                if matches!(options.returning, SqlJsonType::Timestamp | SqlJsonType::TimestampTz)
        )
    }

    fn name(&self) -> &'static str {
        match self.kind {
            JsonOpKind::Value { .. } => "JSON_VALUE",
            JsonOpKind::Query(_) => "JSON_QUERY",
            JsonOpKind::Exists(_) => "JSON_EXISTS",
        }
    }

    fn run<'v>(
        &self,
        input: &'v Value,
        passing: &'v [Cow<'_, Value>],
        cx: &OpCx,
        scratch: &mut OpScratch,
    ) -> Result<Value, JsonError> {
        let sql_input = sql_in(input);
        let args: Vec<SqlIn<'_>> = passing.iter().map(|v| sql_in(v.as_ref())).collect();
        match &self.kind {
            JsonOpKind::Value {
                options,
                on_empty,
                on_error,
            } => Ok(
                match json_value(&self.site, options, sql_input, &args, scratch, cx)? {
                    ValueOutcome::Missing => Value::Missing,
                    ValueOutcome::Null => Value::Null,
                    ValueOutcome::EmptyDefault => on_empty.clone(),
                    ValueOutcome::ErrorDefault => on_error.clone(),
                    ValueOutcome::Value(v) => cast_value(v)?,
                    _ => {
                        return Err(JsonError::internal(
                            "a JSON_VALUE outcome of an unknown kind",
                        ))
                    }
                },
            ),
            JsonOpKind::Query(options) => Ok(
                match json_query(&self.site, options, sql_input, &args, scratch, cx)? {
                    QueryOutcome::Missing => Value::Missing,
                    QueryOutcome::Null => Value::Null,
                    QueryOutcome::Text(s) => Value::from(s),
                    QueryOutcome::Json(out) => Value::from(json_out(out, input, passing)?),
                    _ => {
                        return Err(JsonError::internal(
                            "a JSON_QUERY outcome of an unknown kind",
                        ))
                    }
                },
            ),
            JsonOpKind::Exists(on_error) => Ok(
                match json_exists(&self.site, *on_error, sql_input, &args, scratch, cx)? {
                    ExistsOutcome::Missing => Value::Missing,
                    ExistsOutcome::Null => Value::Null,
                    ExistsOutcome::Bool(b) => Value::Boolean(b),
                    _ => {
                        return Err(JsonError::internal(
                            "a JSON_EXISTS outcome of an unknown kind",
                        ))
                    }
                },
            ),
        }
    }
}

/// A value as an operator argument. An Ion value is lowered first; one that can't be lowered is a value of
/// another type.
fn lowered(v: Cow<'_, Value>) -> Cow<'_, Value> {
    if !matches!(v.as_ref(), Value::Variant(_)) {
        return v;
    }
    let lowered = match v.as_ref().lower() {
        Ok(l) => Some(l.into_owned()),
        Err(_) => None,
    };
    match lowered {
        Some(l) => Cow::Owned(l),
        None => v,
    }
}

/// A PartiQL value as an operator argument.
fn sql_in(v: &Value) -> SqlIn<'_> {
    match v {
        Value::Missing => SqlIn::Missing,
        Value::Null => SqlIn::Null,
        Value::Boolean(b) => SqlIn::Bool(*b),
        Value::Integer(i) => SqlIn::Int(*i),
        Value::Real(f) => SqlIn::Double(f.0),
        Value::Decimal(d) => SqlIn::Decimal {
            mantissa: d.mantissa(),
            scale: d.scale(),
        },
        Value::String(s) => SqlIn::String(s.as_str()),
        Value::DateTime(dt) => datetime_in(dt).unwrap_or(SqlIn::UnsupportedDatetime("DATETIME")),
        Value::Json(item) => SqlIn::Json(item.view()),
        other => SqlIn::Other(value_type_name(other)),
    }
}

fn json_date(d: &time::Date) -> Option<JsonDate> {
    Some(JsonDate {
        year: i16::try_from(d.year()).ok()?,
        month: u8::from(d.month()),
        day: d.day(),
    })
}

fn json_time(t: &time::Time) -> JsonTime {
    let (hour, minute, second, nanosecond) = t.as_hms_nano();
    JsonTime {
        hour,
        minute,
        second,
        nanosecond,
    }
}

/// The offset in minutes, or `None` for one with seconds, which an SQL/JSON item can't hold.
fn offset_minutes(o: time::UtcOffset) -> Option<i16> {
    (o.seconds_past_minute() == 0).then(|| o.whole_minutes())
}

/// A datetime as an operator argument, or `None` for one that an SQL/JSON item can't hold.
fn datetime_in(dt: &DateTime) -> Option<SqlIn<'static>> {
    Some(match dt {
        DateTime::Date(d) => SqlIn::Date(json_date(d)?),
        DateTime::Time(t) => SqlIn::Time(json_time(t), None),
        DateTime::TimeWithTz(t, o) => SqlIn::Time(json_time(t), Some(offset_minutes(*o)?)),
        DateTime::Timestamp(ts) => {
            SqlIn::Timestamp(json_date(&ts.date())?, json_time(&ts.time()), None)
        }
        DateTime::TimestampWithTz(ts) => SqlIn::Timestamp(
            json_date(&ts.date())?,
            json_time(&ts.time()),
            Some(offset_minutes(ts.offset())?),
        ),
        _ => return None,
    })
}

fn date_of(d: JsonDate) -> Option<time::Date> {
    let month = time::Month::try_from(d.month).ok()?;
    time::Date::from_calendar_date(i32::from(d.year), month, d.day).ok()
}

fn time_of(t: JsonTime) -> Option<time::Time> {
    time::Time::from_hms_nano(t.hour, t.minute, t.second, t.nanosecond).ok()
}

fn offset_of(minutes: i16) -> Option<time::UtcOffset> {
    time::UtcOffset::from_whole_seconds(i32::from(minutes) * 60).ok()
}

/// A `RETURNING` cast's result as a PartiQL value. A REAL is its `f32` value widened, since PartiQL Rust has no
/// 32-bit float.
fn cast_value(v: CastValue<'static>) -> Result<Value, JsonError> {
    let bad = || JsonError::internal("a RETURNING cast result that is not a PartiQL value");
    Ok(match v {
        CastValue::Null => Value::Null,
        CastValue::String(s) => Value::from(s.into_owned()),
        CastValue::Boolean(b) => Value::Boolean(b),
        CastValue::Integer(i) => Value::Integer(i),
        CastValue::Decimal { unscaled, scale } => {
            Value::from(RustDecimal::try_from_i128_with_scale(unscaled, scale).map_err(|_| bad())?)
        }
        CastValue::Real(f) => Value::from(f64::from(f)),
        CastValue::Double(f) => Value::from(f),
        CastValue::Date(d) => Value::from(DateTime::Date(date_of(d).ok_or_else(bad)?)),
        CastValue::Time(t) => Value::from(DateTime::Time(time_of(t).ok_or_else(bad)?)),
        CastValue::TimeTz(t, o) => Value::from(DateTime::TimeWithTz(
            time_of(t).ok_or_else(bad)?,
            offset_of(o).ok_or_else(bad)?,
        )),
        CastValue::Timestamp(d, t) => Value::from(DateTime::Timestamp(
            time::PrimitiveDateTime::new(date_of(d).ok_or_else(bad)?, time_of(t).ok_or_else(bad)?),
        )),
        CastValue::TimestampTz(d, t, o) => Value::from(DateTime::TimestampWithTz(
            time::PrimitiveDateTime::new(date_of(d).ok_or_else(bad)?, time_of(t).ok_or_else(bad)?)
                .assume_offset(offset_of(o).ok_or_else(bad)?),
        )),
        _ => return Err(bad()),
    })
}

/// A JSON result as an item, sharing the tape of the input or argument it is a node of.
fn json_out(
    out: JsonOut<'_>,
    input: &Value,
    passing: &[Cow<'_, Value>],
) -> Result<JsonItem, JsonError> {
    let shared = |owner: Option<&Value>, view| match owner {
        Some(Value::Json(item)) => item.sub_item(view),
        _ => None,
    };
    let (owner, view) = match out {
        JsonOut::Item(item) => return Ok(item),
        JsonOut::Input(view) => (Some(input), view),
        JsonOut::Passing(i, view) => (passing.get(i).map(|v| v.as_ref()), view),
        _ => {
            return Err(JsonError::internal(
                "a JSON_QUERY result of an unknown kind",
            ))
        }
    };
    if let Some(item) = shared(owner, view) {
        return Ok(item);
    }
    // Not reached: the operator names the value the node is in. Copy it rather than fail.
    let mut b = JsonBuilder::new();
    b.item(view)
        .and_then(|()| b.finish())
        .map_err(|e| JsonError::internal(format!("copying a JSON_QUERY result: {e}")))
}

/// Today's date in UTC, from the query's clock, for a TIME that `RETURNING TIMESTAMP` casts. A clock that holds
/// no date, or whose date in UTC is out of range, is an internal error ([`today_utc`]). A TIMESTAMP WITH TIME ZONE
/// is converted with `checked_to_offset`, so a clock at the edge of the supported range is an error, not a panic.
fn today(ctx: &dyn EvalContext) -> Result<JsonDate, JsonError> {
    let date = match &ctx.system_context().now {
        DateTime::TimestampWithTz(ts) => match ts.checked_to_offset(time::UtcOffset::UTC) {
            Some(utc) => utc.date(),
            None => return today_utc(ClockDate::OutOfRange),
        },
        DateTime::Timestamp(ts) => ts.date(),
        DateTime::Date(d) => *d,
        _ => return today_utc(ClockDate::NoDate),
    };
    today_utc(ClockDate::Date {
        year: date.year(),
        month: u8::from(date.month()),
        day: date.day(),
    })
}

impl Debug for EvalJsonOp {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EvalJsonOp")
            .field("operator", &self.name())
            .field("path", &self.site.path().source())
            .field("input", &self.input)
            .field("passing", &self.passing)
            .field("strict", &self.strict)
            .finish_non_exhaustive()
    }
}

impl EvalExpr for EvalJsonOp {
    fn evaluate<'a, 'c, 'o>(
        &'a self,
        bindings: &'a dyn RefTupleView<'a, Value>,
        ctx: &'c dyn EvalContext,
    ) -> Cow<'o, Value>
    where
        'c: 'a,
        'a: 'o,
    {
        // The evaluator checks for errors only after a whole operator. Once the query has failed, don't run the
        // paths of its other rows.
        if ctx.has_errors() && (self.strict || ctx.has_fatal_error()) {
            return Cow::Owned(Value::Missing);
        }
        let input = lowered(self.input.evaluate(bindings, ctx));
        let passing: Vec<Cow<'_, Value>> = self
            .passing
            .iter()
            .map(|p| lowered(p.evaluate(bindings, ctx)))
            .collect();
        let today = if self.reads_today() {
            today(ctx)
        } else {
            Ok(UNUSED_DATE)
        };
        let result = today.and_then(|today| {
            let cx = OpCx::new(
                PathLimits::default().with_max_steps(ctx.max_json_steps()),
                today,
            );
            match self.scratch.try_borrow_mut() {
                Ok(mut scratch) => self.run(input.as_ref(), &passing, &cx, &mut scratch),
                // Defensive: the arguments are evaluated before the borrow, so nothing else holds it. If a later
                // change breaks that, fresh buffers give the same result.
                Err(_) => self.run(input.as_ref(), &passing, &cx, &mut OpScratch::new()),
            }
        });
        match result {
            Ok(v) => Cow::Owned(v),
            Err(error) => {
                if self.strict || error.is_fatal() {
                    ctx.add_error(EvaluationError::Json(error));
                }
                Cow::Owned(Value::Missing)
            }
        }
    }
}

/// Records PLK 1.9.0's refusal of `feature` on a value of type JSON, one of [`partiql_json::feature`]: a fatal
/// FEATURE_NOT_SUPPORTED, in both modes. After a fatal error the query stops at the end of the operator, so a
/// refusal on every row of a large input records only the first.
pub(crate) fn refuse_json(ctx: &dyn EvalContext, feature: &'static str) {
    if !ctx.has_fatal_error() {
        ctx.add_error(EvaluationError::Json(JsonError::not_supported(feature)));
    }
}

/// The elements of `value` if it is an SQL/JSON array, each a value of type JSON that shares the array's tape, or
/// `None` for any other value. `FROM` and a set operation's operand iterate an SQL/JSON array, one row per element
/// (the RFC's "`FROM`: iterating an SQL/JSON array", PLK's `JsonValues.isArray`).
pub(crate) fn json_array_elements(value: &Value) -> Option<Vec<Value>> {
    let Value::Json(item) = value else {
        return None;
    };
    if !item.view().is_array() {
        return None;
    }
    Some(
        item.view()
            .elements()
            .map(|element| match item.sub_item(element) {
                Some(sub) => Value::from(sub),
                // Not reached: an element is a node of the array's own tape. Copy it rather than fail.
                None => {
                    let mut b = JsonBuilder::new();
                    match b.item(element).and_then(|()| b.finish()) {
                        Ok(copy) => Value::from(copy),
                        Err(_) => Value::Missing,
                    }
                }
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::expr::EvalLitExpr;

    fn node() -> EvalJsonParse {
        EvalJsonParse::new(
            Box::new(EvalLitExpr {
                val: Value::from("[1]"),
            }),
            true,
            false,
        )
    }

    #[test]
    fn debug_shows_the_input_and_the_options() {
        let debug = format!("{:?}", node());
        assert!(debug.starts_with("EvalJsonParse"), "{debug}");
        assert!(debug.contains("unique_keys: true"), "{debug}");
        assert!(debug.contains("strict: false"), "{debug}");
    }

    // The defensive branch: a parser in use falls back to a fresh one.
    #[test]
    fn a_parser_in_use_falls_back_to_a_fresh_one() {
        let node = node();
        let expected = node.parse("[1]").expect("JSON text");
        let _held = node.parser.borrow_mut();
        assert_eq!(node.parse("[1]").expect("JSON text"), expected);
    }
}

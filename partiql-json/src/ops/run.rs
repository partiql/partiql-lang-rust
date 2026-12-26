//! The semantics of `JSON_VALUE`, `JSON_QUERY` and `JSON_EXISTS`: a port of PLK 1.9.0's `JsonQueryOperators`
//! (`partiql-spi/src/main/kotlin/org/partiql/spi/internal/value/json/JsonQueryOperators.kt:64-328`) onto engine
//! values that each engine converts at its edge.

use std::borrow::Cow;

use partiql_json_item::{
    BuildError, ClockDate, JsonBuilder, JsonDate, JsonItem, JsonKind, JsonScalar, JsonTime,
    JsonView,
};

use super::{IntWidth, JsonExistsOn, JsonQueryOn, JsonQuotes, JsonWrapper};
use crate::cast::{json_value_cast, CastError, CastValue, SqlJsonType};
use crate::error::{JsonError, JsonLimit};
use crate::num::Dec;
use crate::parse::{Member, Want};
use crate::path::eval::{
    member_steps_bound, Datetime, EvalError, ItemRef, KeyValue, PassingValue, PathScratch,
};
use crate::path::ir::{PathExpr, PathMode};
use crate::path::{
    Bound, JsonPath, PathError, PathLimits, PathResult, SqlState, DEFAULT_MAX_PATH_SEQUENCE_BYTES,
};
use crate::{JsonTextParser, MAX_TEXT_LENGTH};

/// What lowering knows of one `PASSING` argument. EXPERIMENTAL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub struct PassingSpec {
    /// `value FORMAT JSON`: a string is JSON text, and SQL NULL is the empty sequence.
    pub format_json: bool,
    /// The value has type JSON, so its SQL NULL is the empty sequence.
    pub typed_json: bool,
    /// The SQL integer type of the value, where lowering knows it.
    pub int_width: Option<IntWidth>,
}

impl PassingSpec {
    /// An argument with these flags.
    pub fn new(format_json: bool, typed_json: bool, int_width: Option<IntWidth>) -> Self {
        PassingSpec {
            format_json,
            typed_json,
            int_width,
        }
    }
}

/// A compiled call site: the path, bound to its `PASSING` arguments, and what lowering knows of each argument. It
/// is built once per plan node, and is immutable, so engines can share it across threads. EXPERIMENTAL.
#[derive(Debug, Clone)]
pub struct JsonOpSite {
    path: JsonPath,
    bound: Bound,
    passing: Box<[PassingSpec]>,
    /// The keys of a path of member steps only, such as `$.a.b`, when [`text_member`] can read it.
    members: Option<Box<[Box<str>]>>,
}

/// The keys of a path of one or more member steps from `$`, or `None` for any other path.
fn members_of(path: &JsonPath) -> Option<Box<[Box<str>]>> {
    let mut keys = Vec::new();
    let mut e = path.root();
    while let PathExpr::Member { base, key } = e {
        keys.push(key.clone());
        e = base;
    }
    keys.reverse();
    (matches!(e, PathExpr::Context) && !keys.is_empty()).then(|| keys.into_boxed_slice())
}

impl JsonOpSite {
    /// The site of `path`, with the `PASSING` names `names` and their flags `passing`, in the same order. It fails
    /// as [`JsonPath::bind`] does, and with INTERNAL_ERROR when `names` and `passing` differ in length.
    pub fn new(
        path: &JsonPath,
        names: &[&str],
        passing: Vec<PassingSpec>,
    ) -> Result<Self, JsonError> {
        if names.len() != passing.len() {
            return Err(JsonError::internal(
                "a site has a flag for each PASSING name",
            ));
        }
        let bound = path.bind(names).map_err(|e: PathError| {
            JsonError::internal(format!(
                "a site whose path doesn't bind its PASSING names: {e}"
            ))
        })?;
        Ok(JsonOpSite {
            path: path.clone(),
            bound,
            members: if passing.is_empty() {
                members_of(path)
            } else {
                None
            },
            passing: passing.into_boxed_slice(),
        })
    }

    /// The compiled path.
    pub fn path(&self) -> &JsonPath {
        &self.path
    }

    /// The number of `PASSING` arguments a call takes.
    pub fn passing_len(&self) -> usize {
        self.passing.len()
    }
}

/// An SQL value handed to a query operator, as the context item or a `PASSING` argument. An engine lowers an Ion
/// value to a PartiQL value before it builds one. EXPERIMENTAL.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum SqlIn<'a> {
    Missing,
    /// SQL NULL.
    Null,
    Bool(bool),
    /// An integer, of the type `PassingSpec::int_width` names, or else of its magnitude.
    Int(i64),
    /// DOUBLE PRECISION, or REAL widened.
    Double(f64),
    /// DECIMAL: `mantissa` times 10^-`scale`.
    Decimal {
        mantissa: i128,
        scale: u32,
    },
    /// A character string.
    String(&'a str),
    Date(JsonDate),
    /// TIME, with an offset in minutes for TIME WITH TIME ZONE.
    Time(JsonTime, Option<i16>),
    /// TIMESTAMP, with an offset in minutes for TIMESTAMP WITH TIME ZONE.
    Timestamp(JsonDate, JsonTime, Option<i16>),
    /// A value of type JSON.
    Json(JsonView<'a>),
    /// A datetime that an SQL/JSON item can't hold, such as one whose time zone offset has seconds, by its type name.
    UnsupportedDatetime(&'static str),
    /// A value of another type, such as an interval, a tuple or a collection, by its type name.
    Other(&'static str),
}

impl SqlIn<'_> {
    /// The name of the value's type, for TYPE_UNEXPECTED.
    fn type_name(&self) -> &'static str {
        match self {
            SqlIn::Missing => "MISSING",
            SqlIn::Null => "NULL",
            SqlIn::Bool(_) => "BOOL",
            SqlIn::Int(_) => "INT",
            SqlIn::Double(_) => "DOUBLE PRECISION",
            SqlIn::Decimal { .. } => "DECIMAL",
            SqlIn::String(_) => "STRING",
            SqlIn::Date(_) => "DATE",
            SqlIn::Time(_, None) => "TIME",
            SqlIn::Time(_, Some(_)) => "TIME WITH TIME ZONE",
            SqlIn::Timestamp(_, _, None) => "TIMESTAMP",
            SqlIn::Timestamp(_, _, Some(_)) => "TIMESTAMP WITH TIME ZONE",
            SqlIn::Json(_) => "JSON",
            SqlIn::UnsupportedDatetime(name) | SqlIn::Other(name) => name,
        }
    }
}

/// The buffers of one call site, kept from one row to the next. Keep one per site and per execution, so a nested
/// operator never shares its caller's. EXPERIMENTAL.
#[derive(Default)]
pub struct OpScratch {
    path: PathScratch,
    parser: JsonTextParser,
    members: MemberReads,
}

/// Whether the next call tries [`text_member`].
#[derive(Default)]
enum MemberReads {
    #[default]
    Try,
    /// Not for this many calls, because it gave up on an earlier row.
    Skip(u32),
    Always,
    Never,
}

/// The calls that skip [`text_member`] after it gives up. A column whose rows it can't read, such as one where
/// `$.a.b` steps on an array, then wastes one partial read in 16 rows.
const SKIP_AFTER_GIVING_UP: u32 = 15;

impl std::fmt::Debug for OpScratch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpScratch").finish_non_exhaustive()
    }
}

impl OpScratch {
    /// Empty buffers.
    pub fn new() -> Self {
        OpScratch::default()
    }

    /// Empty buffers that never read a member without building the text's item. The two ways must agree. For tests
    /// and fuzz targets: it is slower, and not part of the API.
    #[doc(hidden)]
    pub fn without_member_reads() -> Self {
        OpScratch {
            members: MemberReads::Never,
            ..OpScratch::default()
        }
    }

    /// Empty buffers that try to read a member that way on every call, even after a row it can't read. For tests and
    /// fuzz targets, and not part of the API.
    #[doc(hidden)]
    pub fn always_reading_members() -> Self {
        OpScratch {
            members: MemberReads::Always,
            ..OpScratch::default()
        }
    }
}

/// What a call takes from its engine: the path limits, with the work budget of each path call, and today's date,
/// which a TIME takes when `RETURNING TIMESTAMP` casts it. EXPERIMENTAL.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct OpCx {
    pub limits: PathLimits,
    pub today: JsonDate,
}

impl OpCx {
    /// A call with `limits` and the date `today`.
    pub fn new(limits: PathLimits, today: JsonDate) -> Self {
        OpCx { limits, today }
    }
}

/// The date an engine passes in [`OpCx::today`] when no cast of the call reads it. Only `JSON_VALUE ... RETURNING
/// TIMESTAMP` of a TIME reads the date. EXPERIMENTAL.
pub const UNUSED_DATE: JsonDate = JsonDate {
    year: 1970,
    month: 1,
    day: 1,
};

/// Today's date in UTC for a TIME that `RETURNING TIMESTAMP` casts, from the query clock. A clock with no date,
/// and a date out of range, including a year an SQL/JSON item can't hold, are INTERNAL_ERROR: the clock is the
/// host's, never the query's. EXPERIMENTAL.
pub fn today_utc(clock: ClockDate) -> Result<JsonDate, JsonError> {
    match clock {
        ClockDate::Date { year, month, day } => Ok(JsonDate {
            year: i16::try_from(year).map_err(|_| clock_out_of_range())?,
            month,
            day,
        }),
        ClockDate::NoDate => Err(JsonError::internal("the query clock holds no date")),
        ClockDate::OutOfRange => Err(clock_out_of_range()),
        _ => Err(JsonError::internal("a query clock of an unknown kind")),
    }
}

fn clock_out_of_range() -> JsonError {
    JsonError::internal("the query clock's date is out of range")
}

/// The clauses of `JSON_VALUE` the operator reads. A `DEFAULT` is the engine's: the outcome says when to use it.
/// EXPERIMENTAL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct JsonValueOptions {
    /// The `RETURNING` type, STRING without the clause.
    pub returning: SqlJsonType,
    /// `DEFAULT ... ON EMPTY`. Otherwise `NULL ON EMPTY`.
    pub default_on_empty: bool,
    /// `DEFAULT ... ON ERROR`. Otherwise `NULL ON ERROR`.
    pub default_on_error: bool,
}

impl JsonValueOptions {
    /// `RETURNING returning`, with `DEFAULT` behaviors where the flags are set and `NULL` ones otherwise.
    pub fn new(returning: SqlJsonType, default_on_empty: bool, default_on_error: bool) -> Self {
        JsonValueOptions {
            returning,
            default_on_empty,
            default_on_error,
        }
    }
}

/// The clauses of `JSON_QUERY`. EXPERIMENTAL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct JsonQueryOptions {
    /// The `RETURNING` type, a character string type, or `None` without the clause.
    pub returning: Option<SqlJsonType>,
    pub wrapper: JsonWrapper,
    pub quotes: JsonQuotes,
    pub on_empty: JsonQueryOn,
    pub on_error: JsonQueryOn,
}

impl JsonQueryOptions {
    /// The clauses of one `JSON_QUERY`.
    pub fn new(
        returning: Option<SqlJsonType>,
        wrapper: JsonWrapper,
        quotes: JsonQuotes,
        on_empty: JsonQueryOn,
        on_error: JsonQueryOn,
    ) -> Self {
        JsonQueryOptions {
            returning,
            wrapper,
            quotes,
            on_empty,
            on_error,
        }
    }
}

/// The result of `JSON_VALUE`. EXPERIMENTAL.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum ValueOutcome {
    Missing,
    /// SQL NULL.
    Null,
    /// The item cast to the `RETURNING` type.
    Value(CastValue<'static>),
    /// The `DEFAULT ... ON EMPTY` literal.
    EmptyDefault,
    /// The `DEFAULT ... ON ERROR` literal.
    ErrorDefault,
}

/// The result of `JSON_QUERY`. EXPERIMENTAL.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum QueryOutcome<'a> {
    Missing,
    /// SQL NULL.
    Null,
    /// A character string result: JSON text, or with `OMIT QUOTES` a string scalar's text.
    Text(String),
    /// A value of type JSON.
    Json(JsonOut<'a>),
}

/// Where a `JSON_QUERY` result of type JSON is, so an engine can share the buffer it already holds. EXPERIMENTAL.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum JsonOut<'a> {
    /// A node of the context item, which had type JSON.
    Input(JsonView<'a>),
    /// A node of the `PASSING` argument at this position, which had type JSON.
    Passing(usize, JsonView<'a>),
    /// An item of its own: a wrapper array, an `EMPTY ARRAY` or `EMPTY OBJECT`, a computed item, or a node of a
    /// `FORMAT JSON` argument, which it shares.
    Item(JsonItem),
}

/// The result of `JSON_EXISTS`. EXPERIMENTAL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ExistsOutcome {
    Missing,
    /// SQL NULL: a NULL input, or `UNKNOWN ON ERROR`.
    Null,
    Bool(bool),
}

/// A failure inside an operator: a status, which goes to `ON EMPTY` or `ON ERROR`, or an error raised as it is.
enum Fail {
    /// An exception condition (§9.47), by its SQLSTATE. The behaviors don't read it; the unit tests check it.
    Status(#[cfg_attr(not(test), allow(dead_code))] &'static str),
    Raise(JsonError),
}

type R<T> = Result<T, Fail>;

/// The types a context item may have, as PLK's TYPE_UNEXPECTED names them.
const CONTEXT_ITEM_TYPES: &[&str] = &["CHAR", "VARCHAR", "CLOB", "STRING", "JSON"];

/// 2203F, SQL/JSON scalar required.
const SCALAR_REQUIRED: &str = "2203F";
/// 22034, more than one SQL/JSON item.
const MORE_THAN_ONE_ITEM: &str = "22034";
/// 22032, invalid JSON text.
const INVALID_JSON_TEXT: &str = "22032";

fn not_supported(feature: &'static str) -> Fail {
    Fail::Raise(JsonError::FeatureNotSupported { feature })
}

/// A datetime past what an SQL/JSON item holds.
const DATETIME_RANGE: &str = "a datetime or a time zone offset that an SQL/JSON item can't hold";

/// A builder error for an item this module builds. The tape cap and the depth cap are limits. A DECIMAL past the
/// tape's 1,000 digits, or a datetime past its range, such as a time zone offset past 18 hours, is not supported. A
/// date or a time that is not a real one is a bug of the engine that passed it.
fn build_error(e: BuildError) -> Fail {
    Fail::Raise(match e {
        BuildError::TapeSize { max } => JsonError::JsonLimitExceeded {
            limit: JsonLimit::TapeSize,
            max: max as u64,
        },
        BuildError::Depth { max } => JsonError::JsonLimitExceeded {
            limit: JsonLimit::NestingDepth,
            max: max as u64,
        },
        BuildError::DecimalSize { .. } => JsonError::FeatureNotSupported {
            feature: "a DECIMAL of more than 1,000 digits or scale in an SQL/JSON item",
        },
        BuildError::DatetimeRange(_) => JsonError::FeatureNotSupported {
            feature: DATETIME_RANGE,
        },
        other => JsonError::internal(format!(
            "an SQL/JSON query operator made an invalid builder call: {other}"
        )),
    })
}

/// Parses JSON text. A data exception is status 22032 (§9.47 GR 4b), and a limit, a lone surrogate or an internal
/// error is raised as it is (`JsonQueryOperators.kt:93-100`).
fn parse(parser: &mut JsonTextParser, text: &str) -> R<JsonItem> {
    parser.parse(text, false).map_err(|e| {
        if e.is_fatal() {
            Fail::Raise(e)
        } else {
            Fail::Status(INVALID_JSON_TEXT)
        }
    })
}

/// The offset of `inner` in `outer`, when `inner`'s bytes are inside `outer`.
fn offset_in(outer: &[u8], inner: &[u8]) -> Option<usize> {
    let start = (inner.as_ptr() as usize).checked_sub(outer.as_ptr() as usize)?;
    let end = start.checked_add(inner.len())?;
    (!inner.is_empty() && end <= outer.len()).then_some(start)
}

/// `inner`, re-borrowed from `outer` for `outer`'s lifetime, when its bytes are inside `outer`.
fn reborrow<'a>(outer: JsonView<'a>, inner: JsonView<'_>) -> Option<JsonView<'a>> {
    let bytes = outer.as_bytes();
    let start = offset_in(bytes, inner.as_bytes())?;
    let end = start.checked_add(inner.as_bytes().len())?;
    // The bytes are a node of `outer`, which is valid.
    Some(JsonView::from_trusted(bytes.get(start..end)?))
}

/// A `PASSING` argument after conversion (`JsonQueryOperators.kt:114-123`).
enum Arg<'a> {
    Json(JsonView<'a>),
    Empty,
    Parsed(JsonItem),
    /// Element `i` of the call's array of scalars.
    Scalar(usize),
}

/// The items of a sequence.
enum Items<'r> {
    Path(&'r PathResult<'r>),
    /// What [`text_member`] read.
    Member(Option<ItemRef<'r>>),
}

/// The SQL/JSON sequence of a call, and the buffers its items point into.
struct Seq<'r, 'a> {
    result: Items<'r>,
    input: Option<JsonView<'a>>,
    args: &'r [Arg<'a>],
}

impl<'a> Seq<'_, 'a> {
    fn len(&self) -> usize {
        match &self.result {
            Items::Path(r) => r.len(),
            Items::Member(m) => usize::from(m.is_some()),
        }
    }

    fn get(&self, i: usize) -> Option<ItemRef<'_>> {
        match &self.result {
            Items::Path(r) => r.get(i),
            Items::Member(m) => m.filter(|_| i == 0),
        }
    }

    fn items(&self) -> impl Iterator<Item = ItemRef<'_>> + '_ {
        (0..self.len()).filter_map(|i| self.get(i))
    }

    fn first(&self) -> R<ItemRef<'_>> {
        self.get(0).ok_or_else(|| {
            Fail::Raise(JsonError::internal("a path result shorter than its length"))
        })
    }

    /// One item as a value of type JSON, shared with the buffer it is in when the engine holds that buffer.
    fn json_out(&self, item: ItemRef<'_>) -> R<JsonOut<'a>> {
        if let ItemRef::View(v) = item {
            if let Some(input) = self.input.and_then(|i| reborrow(i, v)) {
                return Ok(JsonOut::Input(input));
            }
            for (i, arg) in self.args.iter().enumerate() {
                match arg {
                    Arg::Json(p) => {
                        if let Some(p) = reborrow(*p, v) {
                            return Ok(JsonOut::Passing(i, p));
                        }
                    }
                    Arg::Parsed(p) => {
                        if let Some(p) = p.sub_item(v) {
                            return Ok(JsonOut::Item(p));
                        }
                    }
                    Arg::Empty | Arg::Scalar(_) => {}
                }
            }
        }
        // A literal of the path, a scalar argument or a computed item: copy it.
        let mut b = JsonBuilder::new();
        push(&mut b, item)?;
        Ok(JsonOut::Item(b.finish().map_err(build_error)?))
    }
}

/// Writes one item of a path result.
fn push(b: &mut JsonBuilder, item: ItemRef<'_>) -> R<()> {
    match item {
        ItemRef::View(v) => b.item(v),
        ItemRef::Int(i) => b.int(i),
        ItemRef::BigInt(i) => b.bigint(i),
        ItemRef::Double(d) => b.double(d),
        ItemRef::Bool(v) => b.bool(v),
        ItemRef::String(s) => b.string(s),
        ItemRef::Decimal(d) => return push_decimal(b, d),
        ItemRef::Datetime(d) => return push_datetime(b, &d),
        ItemRef::KeyValue(kv) => return push_key_value(b, &kv),
    }
    .map_err(build_error)
}

fn push_key_value(b: &mut JsonBuilder, kv: &KeyValue<'_>) -> R<()> {
    let value = kv
        .value()
        .ok_or_else(|| Fail::Raise(JsonError::internal("a .keyvalue() item with no value")))?;
    b.begin_object().map_err(build_error)?;
    b.key("key")
        .and_then(|()| b.string(kv.key()))
        .map_err(build_error)?;
    b.key("value").map_err(build_error)?;
    push(b, value)?;
    b.key("id")
        .and_then(|()| b.int(kv.id()))
        .and_then(|()| b.end())
        .map_err(build_error)
}

/// A DECIMAL with its declared precision. A negative scale, as in the decimal of `1e23`, is made 0: the tape
/// holds scales from 0, and the value is the same.
fn push_decimal(b: &mut JsonBuilder, d: &Dec) -> R<()> {
    let too_large = || {
        build_error(BuildError::DecimalSize {
            what: "scale",
            max: 0,
        })
    };
    let (digits, scale) = if d.scale() < 0 {
        let zeros = usize::try_from(d.scale().unsigned_abs()).map_err(|_| too_large())?;
        if zeros > partiql_json_item::MAX_DECIMAL_DIGITS {
            return Err(too_large());
        }
        let mut s = d.unscaled_string();
        if !d.is_zero() {
            s.extend(std::iter::repeat_n('0', zeros));
        }
        (s, 0u16)
    } else {
        (
            d.unscaled_string(),
            u16::try_from(d.scale()).map_err(|_| too_large())?,
        )
    };
    let (negative, digits) = match digits.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, digits.as_str()),
    };
    let count = digits.trim_start_matches('0').len().max(1);
    let precision = usize::try_from(d.precision())
        .unwrap_or(usize::MAX)
        .max(count);
    let precision = u16::try_from(precision).map_err(|_| too_large())?;
    b.decimal_digits_with_precision(negative, digits, scale, precision)
        .map_err(build_error)
}

fn push_datetime(b: &mut JsonBuilder, d: &Datetime) -> R<()> {
    match *d {
        Datetime::Date(date) => b.date(date),
        Datetime::Time { time, .. } => b.time(time, None),
        Datetime::TimeTz {
            time,
            offset_minutes,
            ..
        } => b.time(time, Some(offset_minutes)),
        Datetime::Timestamp { date, time, .. } => b.timestamp(date, time, None),
        Datetime::TimestampTz {
            date,
            time,
            offset_minutes,
            ..
        } => b.timestamp(date, time, Some(offset_minutes)),
    }
    .map_err(build_error)
}

/// Writes an SQL value as an SQL/JSON scalar (`scalarOf`, `JsonQueryOperators.kt:133-147`), or returns `false`
/// for a value that has none.
fn push_scalar(b: &mut JsonBuilder, v: &SqlIn<'_>, width: Option<IntWidth>) -> R<bool> {
    match *v {
        SqlIn::String(s) => b.string(s),
        SqlIn::Bool(x) => b.bool(x),
        SqlIn::Int(i) => match (width, i32::try_from(i)) {
            (Some(IntWidth::BigInt), _) | (_, Err(_)) => b.bigint(i),
            (_, Ok(i)) => b.int(i),
        },
        SqlIn::Double(d) => {
            if !d.is_finite() {
                return Err(not_supported("Infinity or NaN as an SQL/JSON item"));
            }
            b.double(d)
        }
        SqlIn::Decimal { mantissa, scale } => {
            let scale = u16::try_from(scale).map_err(|_| {
                build_error(BuildError::DecimalSize {
                    what: "scale",
                    max: 0,
                })
            })?;
            b.decimal_i128(mantissa, scale)
        }
        SqlIn::Date(d) => b.date(d),
        SqlIn::Time(t, offset) => b.time(t, offset),
        SqlIn::Timestamp(d, t, offset) => b.timestamp(d, t, offset),
        SqlIn::UnsupportedDatetime(_) => return Err(not_supported(DATETIME_RANGE)),
        SqlIn::Missing | SqlIn::Null | SqlIn::Json(_) | SqlIn::Other(_) => return Ok(false),
    }
    .map_err(build_error)?;
    Ok(true)
}

/// Reads the result of a path of member steps over a JSON text in one pass over the text, with no tape for the rest
/// of it. `None` when [`run`] must do the call: for any other path or input, a text the reader gives up on, and a
/// path limit that the call could reach. So a `Some` is always what [`run`] would give.
fn text_member<'a>(
    site: &JsonOpSite,
    input: &SqlIn<'a>,
    passing: &[SqlIn<'a>],
    scratch: &mut OpScratch,
    cx: &OpCx,
    want: Want,
) -> Option<R<Member<'a>>> {
    let (Some(keys), SqlIn::String(text), []) = (&site.members, *input, passing) else {
        return None;
    };
    match scratch.members {
        MemberReads::Try | MemberReads::Always => {}
        MemberReads::Never => return None,
        MemberReads::Skip(n) => {
            scratch.members = match n.saturating_sub(1) {
                0 => MemberReads::Try,
                n => MemberReads::Skip(n),
            };
            return None;
        }
    }
    // The evaluator's sequences hold one item each here, so they can't reach the default byte limit. Whether they reach
    // a lower one depends on the buffers earlier rows left in the scratch, so a call with a lower limit runs the
    // evaluator.
    let steps = member_steps_bound(text.len(), keys.len());
    if u64::try_from(steps).unwrap_or(u64::MAX) > cx.limits.max_steps()
        || cx.limits.max_sequence_length() == 0
        || cx.limits.max_sequence_bytes() < DEFAULT_MAX_PATH_SEQUENCE_BYTES
    {
        return None;
    }
    let strict = matches!(site.path.mode(), PathMode::Strict);
    match scratch.parser.member(text, keys, strict, want) {
        // A strict member step fails on an object with no such member, and on any other item.
        Some(Member::Absent) if strict => Some(Err(Fail::Status(SqlState::MemberNotFound.code()))),
        Some(m) => Some(Ok(m)),
        None => {
            if let MemberReads::Try = scratch.members {
                scratch.members = MemberReads::Skip(SKIP_AFTER_GIVING_UP);
            }
            None
        }
    }
}

/// §9.47: makes the context item and the `PASSING` arguments SQL/JSON items, runs the path, and hands the sequence
/// to `then`. The context item comes first, then each argument in order, used by the path or not, as in PLK
/// (`JsonQueryOperators.kt:64-74`). `input` is neither MISSING nor NULL.
fn run<'a, T>(
    site: &JsonOpSite,
    input: &SqlIn<'a>,
    passing: &[SqlIn<'a>],
    scratch: &mut OpScratch,
    cx: &OpCx,
    then: impl FnOnce(&Seq<'_, 'a>) -> R<T>,
) -> R<T> {
    if passing.len() != site.passing.len() {
        return Err(Fail::Raise(JsonError::internal(
            "a call has a value for each PASSING argument of its site",
        )));
    }
    // The context item: a value of type JSON as it is, and a string parsed. Any other type is TYPE_UNEXPECTED,
    // which is raised (`:82-86`).
    let (input_json, parsed_input) = match *input {
        SqlIn::Json(v) => (Some(v), None),
        SqlIn::String(s) => (None, Some(parse(&mut scratch.parser, s)?)),
        ref other => {
            return Err(Fail::Raise(JsonError::type_unexpected(
                other.type_name(),
                CONTEXT_ITEM_TYPES,
            )));
        }
    };

    let mut scalars = JsonBuilder::new();
    let mut scalar_count = 0usize;
    let mut args: Vec<Arg<'a>> = Vec::with_capacity(passing.len());
    for (value, spec) in passing.iter().zip(site.passing.iter()) {
        let arg = match *value {
            SqlIn::Missing => return Err(not_supported("PASSING MISSING to an SQL/JSON path")),
            SqlIn::Json(v) => Arg::Json(v),
            SqlIn::Null if spec.typed_json || spec.format_json => Arg::Empty,
            SqlIn::String(s) if spec.format_json => Arg::Parsed(parse(&mut scratch.parser, s)?),
            SqlIn::Other(_) => {
                return Err(not_supported(
                    "PASSING a value that is not a string, number, boolean, datetime or JSON to an SQL/JSON path",
                ))
            }
            ref v => {
                if scalar_count == 0 {
                    scalars.begin_array().map_err(build_error)?;
                }
                if let SqlIn::Null = v {
                    scalars.null().map_err(build_error)?;
                } else if !push_scalar(&mut scalars, v, spec.int_width)? {
                    return Err(Fail::Raise(JsonError::internal("a PASSING scalar with no SQL/JSON scalar")));
                }
                scalar_count = scalar_count.saturating_add(1);
                Arg::Scalar(scalar_count.saturating_sub(1))
            }
        };
        args.push(arg);
    }
    let scalars = if scalar_count > 0 {
        scalars.end().map_err(build_error)?;
        Some(scalars.finish().map_err(build_error)?)
    } else {
        None
    };
    let scalar_view = scalars.as_ref().map(|s| s.view());

    let mut variables: Vec<PassingValue<'_>> = Vec::with_capacity(site.bound.slot_count());
    for &i in site.bound.passing_indexes() {
        let missing = || {
            Fail::Raise(JsonError::internal(
                "a variable slot with no PASSING argument",
            ))
        };
        variables.push(match args.get(i).ok_or_else(missing)? {
            Arg::Json(v) => PassingValue::Json(*v),
            Arg::Empty => PassingValue::Empty,
            Arg::Parsed(item) => PassingValue::Json(item.view()),
            Arg::Scalar(k) => {
                PassingValue::Json(scalar_view.and_then(|s| s.get(*k)).ok_or_else(missing)?)
            }
        });
    }

    let context = match (&parsed_input, input_json) {
        (Some(item), _) => item.view(),
        (None, Some(v)) => v,
        (None, None) => {
            return Err(Fail::Raise(JsonError::internal(
                "a call with no context item",
            )))
        }
    };
    let result = site
        .path
        .evaluate(
            &site.bound,
            &mut scratch.path,
            context,
            &variables,
            &cx.limits,
        )
        .map_err(|e| match e {
            EvalError::Status(s) => Fail::Status(s.state().code()),
            EvalError::Fatal(e) => Fail::Raise(e),
        })?;
    then(&Seq {
        result: Items::Path(&result),
        input: input_json,
        args: &args,
    })
}

// -----------------------------------------------------------------------------------------------------------------
// JSON_VALUE (§6.28, §9.48)

/// `JSON_VALUE` (`JsonQueryOperators.kt:169-205`). EXPERIMENTAL.
///
/// MISSING input is MISSING and NULL input is NULL, before anything else. An empty sequence is the `ON EMPTY`
/// behavior. One item is cast to the `RETURNING` type: SQL/JSON null is NULL, an array or an object is 2203F, and a
/// failed cast is its SQLSTATE. More than one item is 22034. Every status goes to `ON ERROR`, in both typing modes.
///
/// The error is TYPE_UNEXPECTED for a context item that is neither a string nor a value of type JSON, which gives
/// MISSING in permissive mode, or a fatal JSON_LIMIT_EXCEEDED, FEATURE_NOT_SUPPORTED or INTERNAL_ERROR.
pub fn json_value<'a>(
    site: &JsonOpSite,
    options: &JsonValueOptions,
    input: SqlIn<'a>,
    passing: &[SqlIn<'a>],
    scratch: &mut OpScratch,
    cx: &OpCx,
) -> Result<ValueOutcome, JsonError> {
    match input {
        SqlIn::Missing => return Ok(ValueOutcome::Missing),
        SqlIn::Null => return Ok(ValueOutcome::Null),
        _ => {}
    }
    let outcome = match text_member(site, &input, passing, scratch, cx, Want::Scalar) {
        Some(member) => member.and_then(|m| value_of_member(&m, options, cx.today)),
        None => run(site, &input, passing, scratch, cx, |seq| {
            value_of(seq, options, cx.today)
        }),
    };
    match outcome {
        Ok(v) => Ok(v),
        Err(Fail::Status(_)) if options.default_on_error => Ok(ValueOutcome::ErrorDefault),
        Err(Fail::Status(_)) => Ok(ValueOutcome::Null),
        Err(Fail::Raise(e)) => Err(e),
    }
}

/// `JSON_VALUE`'s result from the sequence (`JsonQueryOperators.kt:169-180`), or a status for `ON ERROR`.
fn value_of(seq: &Seq<'_, '_>, options: &JsonValueOptions, today: JsonDate) -> R<ValueOutcome> {
    match seq.len() {
        0 => Ok(value_on_empty(options)),
        1 => cast(seq.first()?, &options.returning, today),
        _ => Err(Fail::Status(MORE_THAN_ONE_ITEM)),
    }
}

fn value_on_empty(options: &JsonValueOptions) -> ValueOutcome {
    if options.default_on_empty {
        ValueOutcome::EmptyDefault
    } else {
        ValueOutcome::Null
    }
}

/// [`value_of`] for what [`text_member`] read.
fn value_of_member(m: &Member<'_>, options: &JsonValueOptions, today: JsonDate) -> R<ValueOutcome> {
    match m {
        Member::Absent => Ok(value_on_empty(options)),
        Member::Container => Err(Fail::Status(SCALAR_REQUIRED)),
        Member::Str(s) => cast(ItemRef::String(s), &options.returning, today),
        Member::Item(i) => cast(ItemRef::View(i.view()), &options.returning, today),
        Member::Present => Err(member_without_value()),
    }
}

fn member_without_value() -> Fail {
    Fail::Raise(JsonError::internal("a member read without its value"))
}

/// §9.48 GR 4b: one item cast to `ty` (`JsonQueryOperators.kt:188-205`).
fn cast(item: ItemRef<'_>, ty: &SqlJsonType, today: JsonDate) -> R<ValueOutcome> {
    let cast_scalar = |s: &JsonScalar<'_>| match json_value_cast(s, ty, today) {
        Ok(CastValue::Null) => Ok(ValueOutcome::Null),
        Ok(v) => Ok(ValueOutcome::Value(v.into_owned())),
        Err(
            e @ (CastError::Undefined
            | CastError::InvalidCharValue
            | CastError::InvalidDatetime
            | CastError::OutOfRange),
        ) => Err(Fail::Status(e.sqlstate().unwrap_or(INVALID_JSON_TEXT))),
        Err(e) => Err(Fail::Raise(JsonError::internal(format!(
            "the RETURNING cast failed: {e}"
        )))),
    };
    let built;
    let view = match item {
        ItemRef::View(v) => v,
        ItemRef::Int(i) => return cast_scalar(&JsonScalar::Int(i)),
        ItemRef::BigInt(i) => return cast_scalar(&JsonScalar::BigInt(i)),
        ItemRef::Double(d) => return cast_scalar(&JsonScalar::Double(d)),
        ItemRef::Bool(b) => return cast_scalar(&JsonScalar::Bool(b)),
        ItemRef::String(s) => return cast_scalar(&JsonScalar::String(s)),
        ItemRef::KeyValue(_) => return Err(Fail::Status(SCALAR_REQUIRED)),
        other => {
            // A DECIMAL or a datetime the path computed: hold it in an item, whose scalar the cast reads.
            let mut b = JsonBuilder::new();
            push(&mut b, other)?;
            built = b.finish().map_err(build_error)?;
            built.view()
        }
    };
    match view.kind() {
        JsonKind::Null => Ok(ValueOutcome::Null),
        JsonKind::Array | JsonKind::Object => Err(Fail::Status(SCALAR_REQUIRED)),
        _ => match view.scalar() {
            Some(s) => cast_scalar(&s),
            None => Err(Fail::Raise(JsonError::internal(
                "a scalar node with no scalar",
            ))),
        },
    }
}

// -----------------------------------------------------------------------------------------------------------------
// JSON_QUERY (§6.35, §9.44, §9.49)

/// `JSON_QUERY` (`JsonQueryOperators.kt:231-309`). EXPERIMENTAL.
///
/// The result has type JSON when there is no `RETURNING` and the context item has type JSON, and is a character
/// string otherwise: the `RETURNING` type, or STRING for a string context item. MISSING input is MISSING and NULL
/// input is NULL, before anything else. `OMIT QUOTES` with a JSON result, which lowering can't see when the input's
/// type is not known, is FEATURE_NOT_SUPPORTED.
///
/// - **Wrappers.** An empty sequence is never wrapped. `CONDITIONAL` leaves any single item unwrapped for a JSON
///   result, and only a single array or object for a string result.
/// - **Quotes.** With `OMIT QUOTES`, a single string scalar is its string, cast to the result type, so `VARCHAR(n)`
///   cuts it. Otherwise a string result is the item's JSON text, which must fit the type: text that doesn't, and
///   an item that holds a datetime, are 22032. A STRING result past [`MAX_TEXT_LENGTH`] is JSON_LIMIT_EXCEEDED.
/// - **Behaviors.** Several items without a wrapper are 22034. Every status goes to `ON ERROR`, in both typing
///   modes. An `ON ERROR` result whose text doesn't fit the type is FEATURE_NOT_SUPPORTED.
pub fn json_query<'a>(
    site: &JsonOpSite,
    options: &JsonQueryOptions,
    input: SqlIn<'a>,
    passing: &[SqlIn<'a>],
    scratch: &mut OpScratch,
    cx: &OpCx,
) -> Result<QueryOutcome<'a>, JsonError> {
    match input {
        SqlIn::Missing => return Ok(QueryOutcome::Missing),
        SqlIn::Null => return Ok(QueryOutcome::Null),
        _ => {}
    }
    // The result type: JSON, or a character string type (`FnJsonQueryOperators.kt:107-135`).
    let text_type = match (options.returning, &input) {
        (Some(ty), _) => Some(ty),
        (None, SqlIn::Json(_)) => None,
        (None, _) => Some(SqlJsonType::String),
    };
    if text_type.is_none() && options.quotes == JsonQuotes::Omit {
        return Err(JsonError::FeatureNotSupported {
            feature: "OMIT QUOTES in JSON_QUERY of a value of type JSON without RETURNING",
        });
    }
    let outcome = match text_member(site, &input, passing, scratch, cx, Want::Item) {
        Some(member) => {
            member.and_then(|m| query_of(&member_seq(&m)?, options, text_type, cx.today))
        }
        None => run(site, &input, passing, scratch, cx, |seq| {
            query_of(seq, options, text_type, cx.today)
        }),
    };
    match outcome {
        Ok(v) => Ok(v),
        Err(Fail::Raise(e)) => Err(e),
        Err(Fail::Status(_)) => {
            let v = match empty(options.on_error) {
                Ok(Some(v)) => v,
                Ok(None) => return Ok(QueryOutcome::Null),
                Err(Fail::Raise(e)) => return Err(e),
                Err(Fail::Status(_)) => {
                    return Err(JsonError::internal("an empty item failed to build"))
                }
            };
            match text_type {
                None => Ok(QueryOutcome::Json(JsonOut::Item(v))),
                // §9.49 GR 6a.iii: the empty array or object is serialized. `[]` and `{}` don't fit only CHAR(1)
                // and VARCHAR(1), and raising a status isn't built yet (`:257-265`).
                Some(ty) => match serialize(
                    ItemRef::View(v.view()),
                    JsonQuotes::Keep,
                    &ty,
                    cx.today,
                ) {
                    Ok(v) => Ok(v),
                    Err(Fail::Raise(e)) => Err(e),
                    Err(Fail::Status(_)) => Err(JsonError::FeatureNotSupported {
                        feature:
                            "an ON ERROR result of JSON_QUERY that doesn't fit the RETURNING type",
                    }),
                },
            }
        }
    }
}

/// The sequence of what [`text_member`] read.
fn member_seq<'r, 'a>(m: &'r Member<'_>) -> R<Seq<'r, 'a>> {
    let item = match m {
        Member::Absent => None,
        Member::Str(s) => Some(ItemRef::String(s)),
        Member::Item(i) => Some(ItemRef::View(i.view())),
        Member::Present | Member::Container => return Err(member_without_value()),
    };
    Ok(Seq {
        result: Items::Member(item),
        input: None,
        args: &[],
    })
}

/// `JSON_QUERY`'s result from the sequence (`JsonQueryOperators.kt:235-251`), or a status for `ON ERROR`.
/// `text_type` is the character string result type, or `None` for a JSON result.
fn query_of<'a>(
    seq: &Seq<'_, 'a>,
    options: &JsonQueryOptions,
    text_type: Option<SqlJsonType>,
    today: JsonDate,
) -> R<QueryOutcome<'a>> {
    let n = seq.len();
    let wrap = n > 0
        && match options.wrapper {
            JsonWrapper::Without => false,
            JsonWrapper::Unconditional => true,
            JsonWrapper::Conditional => match text_type {
                None => n != 1,
                Some(_) => !(n == 1 && is_container(seq.first()?)),
            },
        };
    if wrap {
        let mut b = JsonBuilder::new();
        b.begin_array().map_err(build_error)?;
        for item in seq.items() {
            push(&mut b, item)?;
        }
        b.end().map_err(build_error)?;
        let array = b.finish().map_err(build_error)?;
        return match text_type {
            None => Ok(QueryOutcome::Json(JsonOut::Item(array))),
            Some(ty) => serialize(ItemRef::View(array.view()), options.quotes, &ty, today),
        };
    }
    match n {
        0 => match empty(options.on_empty)? {
            None => Ok(QueryOutcome::Null),
            Some(v) => match text_type {
                None => Ok(QueryOutcome::Json(JsonOut::Item(v))),
                Some(ty) => serialize(ItemRef::View(v.view()), options.quotes, &ty, today),
            },
        },
        1 => {
            let item = seq.first()?;
            match text_type {
                None => Ok(QueryOutcome::Json(seq.json_out(item)?)),
                Some(ty) => serialize(item, options.quotes, &ty, today),
            }
        }
        _ => Err(Fail::Status(MORE_THAN_ONE_ITEM)),
    }
}

fn is_container(item: ItemRef<'_>) -> bool {
    match item {
        ItemRef::View(v) => matches!(v.kind(), JsonKind::Array | JsonKind::Object),
        ItemRef::KeyValue(_) => true,
        _ => false,
    }
}

/// The item of `EMPTY ARRAY` or `EMPTY OBJECT`, or `None` for `NULL`.
fn empty(behavior: JsonQueryOn) -> R<Option<JsonItem>> {
    let mut b = JsonBuilder::new();
    match behavior {
        JsonQueryOn::Null => return Ok(None),
        JsonQueryOn::EmptyArray => b.begin_array(),
        JsonQueryOn::EmptyObject => b.begin_object(),
    }
    .and_then(|()| b.end())
    .map_err(build_error)?;
    b.finish().map(Some).map_err(build_error)
}

/// §9.49 GR 5: an item as a value of the character string type `ty` (`JsonQueryOperators.kt:286-309`).
fn serialize<'a>(
    item: ItemRef<'_>,
    quotes: JsonQuotes,
    ty: &SqlJsonType,
    today: JsonDate,
) -> R<QueryOutcome<'a>> {
    let as_text = |s: &str| match json_value_cast(&JsonScalar::String(s), ty, today) {
        Ok(CastValue::String(s)) => Ok(QueryOutcome::Text(s.into_owned())),
        _ => Err(Fail::Raise(JsonError::internal(
            "a JSON_QUERY RETURNING type that is not a string type",
        ))),
    };
    if quotes == JsonQuotes::Omit {
        let string = match item {
            ItemRef::String(s) => Some(Cow::Borrowed(s)),
            ItemRef::View(v) => match v.scalar() {
                Some(JsonScalar::String(s)) => Some(Cow::Borrowed(s)),
                _ => None,
            },
            _ => None,
        };
        if let Some(s) = string {
            return as_text(&s);
        }
    }
    // The text's length in UTF-16 units past which it can't fit: a code point is one or two units.
    let bound = match *ty {
        SqlJsonType::Char(n) | SqlJsonType::Varchar(Some(n)) => {
            usize::try_from(n).unwrap_or(usize::MAX).saturating_mul(2)
        }
        _ => usize::MAX,
    };
    let max = bound.min(MAX_TEXT_LENGTH);
    let built;
    let view = match item {
        ItemRef::View(v) => v,
        other => {
            let mut b = JsonBuilder::new();
            push(&mut b, other)?;
            built = b.finish().map_err(build_error)?;
            built.view()
        }
    };
    let text = crate::write(view, max).map_err(|e| {
        if e.is_fatal() {
            Fail::Raise(e)
        } else {
            Fail::Status(INVALID_JSON_TEXT)
        }
    })?;
    let Some(text) = text else {
        if bound > max {
            return Err(Fail::Raise(JsonError::limit(JsonLimit::TextLength)));
        }
        return Err(Fail::Status(INVALID_JSON_TEXT));
    };
    if !fits(&text, ty) {
        return Err(Fail::Status(INVALID_JSON_TEXT));
    }
    as_text(&text)
}

/// Whether text fits `ty`: at most `n` code points for CHAR(n) and VARCHAR(n) (`JsonValueCast.kt:135-139`).
fn fits(s: &str, ty: &SqlJsonType) -> bool {
    match *ty {
        SqlJsonType::Char(n) | SqlJsonType::Varchar(Some(n)) => {
            let n = usize::try_from(n).unwrap_or(usize::MAX);
            s.len() <= n || s.chars().nth(n).is_none()
        }
        _ => true,
    }
}

// -----------------------------------------------------------------------------------------------------------------
// JSON_EXISTS (§8.23)

/// `JSON_EXISTS` (`JsonQueryOperators.kt:319-328`). EXPERIMENTAL.
///
/// MISSING input is MISSING and NULL input is NULL. Otherwise it is true when the path finds an item, SQL/JSON
/// null included, false when it finds none, and the `ON ERROR` behavior on a status, in both typing modes.
pub fn json_exists<'a>(
    site: &JsonOpSite,
    on_error: JsonExistsOn,
    input: SqlIn<'a>,
    passing: &[SqlIn<'a>],
    scratch: &mut OpScratch,
    cx: &OpCx,
) -> Result<ExistsOutcome, JsonError> {
    match input {
        SqlIn::Missing => return Ok(ExistsOutcome::Missing),
        SqlIn::Null => return Ok(ExistsOutcome::Null),
        _ => {}
    }
    let found = match text_member(site, &input, passing, scratch, cx, Want::Existence) {
        Some(member) => member.map(|m| !matches!(m, Member::Absent)),
        None => run(site, &input, passing, scratch, cx, |seq| Ok(seq.len() > 0)),
    };
    match found {
        Ok(found) => Ok(ExistsOutcome::Bool(found)),
        Err(Fail::Raise(e)) => Err(e),
        Err(Fail::Status(_)) => Ok(match on_error {
            JsonExistsOn::True => ExistsOutcome::Bool(true),
            JsonExistsOn::False => ExistsOutcome::Bool(false),
            JsonExistsOn::Unknown => ExistsOutcome::Null,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path::compile;

    #[test]
    fn offsets_are_inside_or_none() {
        let outer = [1u8, 2, 3, 4];
        assert_eq!(offset_in(&outer, &outer[1..3]), Some(1));
        assert_eq!(offset_in(&outer, &outer[..]), Some(0));
        assert_eq!(offset_in(&outer[1..], &outer[..2]), None);
        assert_eq!(offset_in(&outer[..2], &outer[1..3]), None);
        assert_eq!(offset_in(&outer, &outer[2..2]), None);
    }

    #[test]
    fn a_site_skips_member_reads_after_a_row_it_gives_up_on() {
        let path = compile("lax $.a", &[]).expect("a path");
        let site = JsonOpSite::new(&path, &[], vec![]).expect("a site");
        let cx = OpCx::new(PathLimits::default(), UNUSED_DATE);
        let mut scratch = OpScratch::new();
        let mut read = |input: SqlIn<'_>| {
            text_member(&site, &input, &[], &mut scratch, &cx, Want::Existence).is_some()
        };
        assert!(read(SqlIn::String(r#"{"a":1}"#)));
        // A lax member step on an array.
        assert!(!read(SqlIn::String(r#"[{"a":1}]"#)));
        for _ in 0..SKIP_AFTER_GIVING_UP {
            // An input that isn't text is not a skipped read.
            assert!(!read(SqlIn::Null));
            assert!(!read(SqlIn::String(r#"{"a":1}"#)));
        }
        assert!(read(SqlIn::String(r#"{"a":1}"#)));
    }

    #[test]
    fn the_evaluator_stays_within_the_member_step_bound() {
        // The most steps for each byte of text: a member of 5 bytes, the shortest, and keys as long as the one asked
        // for, which cost steps to compare.
        for len in [1, 63, 64, 128, 1_000] {
            let key = "a".repeat(len);
            let others = format!(r#""{}":0,"#, "b".repeat(len)).repeat(50);
            let empty = r#""":0,"#.repeat(200);
            for text in [
                format!(r#"{{{others}"{key}":1}}"#),
                format!(r#"{{{empty}"{key}":1}}"#),
            ] {
                let path = compile(&format!("lax $.\"{key}\""), &[]).expect("a path");
                let site = JsonOpSite::new(&path, &[], vec![]).expect("a site");
                let bound = u64::try_from(member_steps_bound(text.len(), 1)).expect("a u64");
                let reads = |limit| {
                    let cx = OpCx::new(PathLimits::default().with_max_steps(limit), UNUSED_DATE);
                    let mut scratch = OpScratch::new();
                    let input = SqlIn::String(&text);
                    text_member(&site, &input, &[], &mut scratch, &cx, Want::Existence).is_some()
                };
                assert!(reads(bound) && !reads(bound - 1), "{text}");
                // So at every limit where the member read answers, the evaluator has enough steps.
                let found = json_exists(
                    &site,
                    JsonExistsOn::Unknown,
                    SqlIn::String(&text),
                    &[],
                    &mut OpScratch::without_member_reads(),
                    &OpCx::new(PathLimits::default().with_max_steps(bound), UNUSED_DATE),
                );
                assert_eq!(found, Ok(ExistsOutcome::Bool(true)), "{text}");
            }
        }
    }

    #[test]
    fn today_utc_checks_the_clock() {
        let date = today_utc(ClockDate::Date {
            year: 2024,
            month: 3,
            day: 16,
        })
        .expect("a date");
        assert_eq!((date.year, date.month, date.day), (2024, 3, 16));
        for (clock, message) in [
            (ClockDate::NoDate, "the query clock holds no date"),
            (
                ClockDate::OutOfRange,
                "the query clock's date is out of range",
            ),
            (
                ClockDate::Date {
                    year: 40_000,
                    month: 1,
                    day: 1,
                },
                "the query clock's date is out of range",
            ),
        ] {
            assert_eq!(today_utc(clock), Err(JsonError::internal(message)));
        }
    }

    const TODAY: JsonDate = JsonDate {
        year: 2026,
        month: 12,
        day: 21,
    };

    fn status<T>(r: R<T>) -> Option<&'static str> {
        match r {
            Err(Fail::Status(s)) => Some(s),
            _ => None,
        }
    }

    /// The status `JSON_VALUE` sends to `ON ERROR` for `path` over the JSON text `doc`, if any.
    fn value_status(path: &str, doc: &str, ty: SqlJsonType) -> Option<&'static str> {
        let p = crate::path::compile(path, &[]).expect("a path");
        let site = JsonOpSite::new(&p, &[], vec![]).expect("a site");
        let options = JsonValueOptions::new(ty, false, false);
        let cx = OpCx::new(PathLimits::default(), TODAY);
        status(run(
            &site,
            &SqlIn::String(doc),
            &[],
            &mut OpScratch::new(),
            &cx,
            |seq| value_of(seq, &options, TODAY),
        ))
    }

    fn query_status(path: &str, doc: &str, ty: SqlJsonType) -> Option<&'static str> {
        let p = crate::path::compile(path, &[]).expect("a path");
        let site = JsonOpSite::new(&p, &[], vec![]).expect("a site");
        let options = JsonQueryOptions::new(
            Some(ty),
            JsonWrapper::Without,
            JsonQuotes::Keep,
            JsonQueryOn::Null,
            JsonQueryOn::Null,
        );
        let cx = OpCx::new(PathLimits::default(), TODAY);
        status(run(
            &site,
            &SqlIn::String(doc),
            &[],
            &mut OpScratch::new(),
            &cx,
            |seq| query_of(seq, &options, Some(ty), TODAY),
        ))
    }

    #[test]
    fn each_failure_has_its_sqlstate() {
        use SqlJsonType::*;
        assert_eq!(
            value_status("lax $.a", r#"{"a": {}}"#, String),
            Some("2203F")
        );
        assert_eq!(
            value_status("lax $.a", r#"{"a": []}"#, String),
            Some("2203F")
        );
        assert_eq!(
            value_status("lax $.keyvalue()", r#"{"a": 1}"#, String),
            Some("2203F")
        );
        assert_eq!(value_status("lax $[*]", "[1, 2]", String), Some("22034"));
        assert_eq!(value_status("lax $", "abc", String), Some("22032"));
        assert_eq!(value_status("lax $", "1e400", String), Some("22032"));
        assert_eq!(value_status("lax $", "3000000000", Integer), Some("22003"));
        assert_eq!(value_status("lax $", r#""x""#, Integer), Some("22018"));
        assert_eq!(value_status("lax $", r#""2024-01-31""#, Date), None);
        assert_eq!(
            value_status("lax $", r#""2024-02-30""#, Date),
            Some("22007")
        );
        assert_eq!(value_status("lax $", "1", Date), Some("2203G"));
        assert_eq!(value_status("strict $.a", "{}", String), Some("2203A"));
        assert_eq!(value_status("lax $", "null", Integer), None);
        assert_eq!(query_status("lax $[*]", "[1, 2]", String), Some("22034"));
        assert_eq!(
            query_status("lax $", "[1, 2]", Varchar(Some(4))),
            Some("22032")
        );
        assert_eq!(query_status("lax $", "[1]", Varchar(Some(3))), None);
    }

    #[test]
    fn fits_counts_code_points() {
        assert!(fits("\"\u{1f600}\"", &SqlJsonType::Varchar(Some(3))));
        assert!(!fits(
            "\"\u{1f600}\u{1f600}\"",
            &SqlJsonType::Varchar(Some(3))
        ));
        assert!(fits("anything", &SqlJsonType::String));
        assert!(fits("anything", &SqlJsonType::Varchar(None)));
    }
}

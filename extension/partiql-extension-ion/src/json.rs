//! Values of type JSON in PartiQL-encoded Ion: a value annotated `$json`, as partiql-tests'
//! `docs/partiql-tests-schema-proposal.md` defines it. EXPERIMENTAL.
//!
//! The reader follows PLK's CLI reader (`partiql-cli/src/main/kotlin/org/partiql/cli/io/DatumIonReader.kt`,
//! `readJson`), with its rules, its limits and its messages. The writer writes the form the reader reads, as PLK's
//! test runner does (`test/partiql-tests-runner/src/test/kotlin/org/partiql/runner/util/DatumUtil.kt`).

use bigdecimal::{BigDecimal, Signed, ToPrimitive};
use ion_rs_old::{Decimal, Int, IonReader, IonType, IonWriter, StreamItem, Symbol};
use partiql_value::json::{
    BuildError, JsonBuilder, JsonDate, JsonDecimal, JsonItem, JsonKind, JsonScalar, JsonTime,
    JsonView, MAX_DECIMAL_DIGITS, MAX_OFFSET_MINUTES,
};
use partiql_value::{DateTime, Value};
use std::num::NonZeroU8;
use std::str::FromStr;

use crate::common::{DATE_ANNOT, JSON_ANNOT, TIMESTAMP_ANNOT, TIME_ANNOT};
use crate::decode::{IonDecodeError, IonDecodeResult};
use crate::encode::{IonEncodeError, IonEncodeResult};

/// An error message names at most this many annotations, so a value with many annotations gives a short message.
const MAX_SHOWN_ANNOTATIONS: usize = 3;
/// An error message cuts a name, of an annotation or a field, to this many characters.
const MAX_SHOWN_NAME_CHARS: usize = 32;
/// A coefficient of more bits than this has more than 1,000 digits, since 2^3322 > 10^1000.
const MAX_DECIMAL_BITS: u64 = 3_322;
/// The most digits after the point in the `second` field, nanoseconds.
const MAX_SECOND_SCALE: i64 = 9;
const NANOS_PER_SECOND: u128 = 1_000_000_000;
const SECONDS_PER_MINUTE: u128 = 60;
const MIN_JSON_YEAR: i32 = 1;
const MAX_JSON_YEAR: i32 = 9999;

fn invalid(reason: impl Into<String>) -> IonDecodeError {
    IonDecodeError::InvalidJson(reason.into())
}

/// The text of `s`, which is `what`. A symbol can have no text, as `$0` has none.
fn symbol_text<'a>(s: &'a Symbol, what: &str) -> Result<&'a str, IonDecodeError> {
    s.text()
        .ok_or_else(|| invalid(format!("{what} must have text")))
}

/// A builder error, for depth or size, with its own text.
fn build_error(e: BuildError) -> IonDecodeError {
    invalid(e.to_string())
}

/// `name` cut to [`MAX_SHOWN_NAME_CHARS`] characters, so it can't make a long message or split a character.
fn shown(name: &str) -> String {
    name.chars().take(MAX_SHOWN_NAME_CHARS).collect()
}

/// The datetime annotations allowed inside `$json`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum DatetimeKind {
    Date,
    Time,
    Timestamp,
}

impl DatetimeKind {
    fn from_annotation(a: &str) -> Option<Self> {
        match a {
            DATE_ANNOT => Some(DatetimeKind::Date),
            TIME_ANNOT => Some(DatetimeKind::Time),
            TIMESTAMP_ANNOT => Some(DatetimeKind::Timestamp),
            _ => None,
        }
    }

    fn annotation(self) -> &'static str {
        match self {
            DatetimeKind::Date => DATE_ANNOT,
            DatetimeKind::Time => TIME_ANNOT,
            DatetimeKind::Timestamp => TIMESTAMP_ANNOT,
        }
    }

    /// The fields of the struct, in the order PLK reports a missing one.
    fn fields(self) -> &'static [Field] {
        use Field::*;
        match self {
            DatetimeKind::Date => &[Year, Month, Day],
            DatetimeKind::Time => &[Hour, Minute, Second, Offset],
            DatetimeKind::Timestamp => &[Year, Month, Day, Hour, Minute, Second, Offset],
        }
    }
}

/// A field of a `$date`, `$time` or `$timestamp` struct.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Field {
    Year,
    Month,
    Day,
    Hour,
    Minute,
    Second,
    Offset,
}

impl Field {
    fn name(self) -> &'static str {
        match self {
            Field::Year => "year",
            Field::Month => "month",
            Field::Day => "day",
            Field::Hour => "hour",
            Field::Minute => "minute",
            Field::Second => "second",
            Field::Offset => "offset",
        }
    }
}

/// The annotations of the value under the reader, from position `skip` on, as the `$json` rules need them. Only the
/// first few are kept, cut, for messages.
struct Annotations {
    len: usize,
    shown: Vec<String>,
    has_json: bool,
    /// The datetime kind, if the first annotation is one.
    datetime: Option<DatetimeKind>,
}

impl Annotations {
    fn read<R>(reader: &R, skip: usize) -> Result<Self, IonDecodeError>
    where
        R: IonReader<Item = StreamItem, Symbol = Symbol>,
    {
        let mut a = Annotations {
            len: 0,
            shown: Vec::new(),
            has_json: false,
            datetime: None,
        };
        if !reader.has_annotations() {
            return Ok(a);
        }
        for annot in reader.annotations().skip(skip) {
            let annot = annot?;
            let text = symbol_text(&annot, "an annotation")?;
            if a.len == 0 {
                a.datetime = DatetimeKind::from_annotation(text);
            }
            if a.shown.len() < MAX_SHOWN_ANNOTATIONS {
                a.shown.push(shown(text));
            }
            a.has_json |= text == JSON_ANNOT;
            a.len += 1;
        }
        Ok(a)
    }

    /// The annotations as PLK prints a list, `[$date, $json]`, with `...` after the first few.
    fn list(&self) -> String {
        let mut s = format!("[{}", self.shown.join(", "));
        if self.len > self.shown.len() {
            s.push_str(", ...");
        }
        s.push(']');
        s
    }
}

/// Whether the value under the reader has a `$json` annotation. If it has, it must be the first one. An annotation
/// that can't be read is not `$json`, as for the decoder's other annotations.
pub(crate) fn has_json_annotation<R>(reader: &R) -> Result<bool, IonDecodeError>
where
    R: IonReader<Item = StreamItem, Symbol = Symbol>,
{
    if !reader.has_annotations() {
        return Ok(false);
    }
    let is_json = |a: Result<Symbol, _>| a.is_ok_and(|a| a.text() == Some(JSON_ANNOT));
    let mut annotations = reader.annotations();
    match annotations.next().map(is_json) {
        None => Ok(false),
        Some(true) => Ok(true),
        Some(false) if annotations.any(is_json) => {
            let all = Annotations::read(reader, 0)?;
            Err(invalid(format!(
                "{JSON_ANNOT} must be the outermost annotation, got {}",
                all.list()
            )))
        }
        Some(false) => Ok(false),
    }
}

/// Reads the value under the reader, whose first annotation is `$json`, as a value of type JSON. `item` is the
/// reader's current item.
pub(crate) fn decode_json<R>(reader: &mut R, item: StreamItem) -> IonDecodeResult
where
    R: IonReader<Item = StreamItem, Symbol = Symbol>,
{
    Ok(Value::from(decode_json_item(reader, item)?))
}

/// Reads the value under the reader, whose first annotation is `$json`, as an SQL/JSON item. `item` is the
/// reader's current item.
pub(crate) fn decode_json_item<R>(
    reader: &mut R,
    item: StreamItem,
) -> Result<JsonItem, IonDecodeError>
where
    R: IonReader<Item = StreamItem, Symbol = Symbol>,
{
    let annotations = Annotations::read(reader, 1)?;
    let mut builder = JsonBuilder::new();
    read_item(reader, item, &annotations, &mut builder)?;
    builder.finish().map_err(build_error)
}

/// Reads a `$date` or `$timestamp` struct outside `$json`, with the same rules as inside it. So the
/// year is from 1 to 9999, the years of a SQL DATE (SQL:2023 part 2, Table 13).
pub(crate) fn decode_datetime<R>(reader: &mut R, kind: DatetimeKind) -> IonDecodeResult
where
    R: IonReader<Item = StreamItem, Symbol = Symbol>,
{
    let mut builder = JsonBuilder::new();
    read_datetime(reader, kind, &mut builder).map_err(|e| match e {
        IonDecodeError::InvalidJson(reason) => IonDecodeError::ConversionError(reason),
        e => e,
    })?;
    let item = builder.finish().map_err(build_error)?;
    let (date, time, offset) = match item.scalar() {
        Some(JsonScalar::Date(d)) => (d, None, None),
        Some(JsonScalar::Timestamp(d, t)) => (d, Some(t), None),
        Some(JsonScalar::TimestampTz(d, t, o)) => (d, Some(t), Some(i32::from(o))),
        _ => return Err(IonDecodeError::Unknown),
    };
    // The builder takes only real dates and times, so these do not panic.
    let year = i32::from(date.year);
    let month = NonZeroU8::new(date.month).ok_or(IonDecodeError::Unknown)?;
    Ok(Value::from(match time {
        None => DateTime::from_ymd(year, month, date.day),
        Some(t) => DateTime::from_ymdhms_nano_offset_minutes(
            year,
            month,
            date.day,
            t.hour,
            t.minute,
            t.second,
            t.nanosecond,
            offset,
        ),
    }))
}

fn ion_type_name(t: IonType) -> &'static str {
    match t {
        IonType::Null => "null",
        IonType::Bool => "bool",
        IonType::Int => "int",
        IonType::Float => "float",
        IonType::Decimal => "decimal",
        IonType::Timestamp => "timestamp",
        IonType::Symbol => "symbol",
        IonType::String => "string",
        IonType::Clob => "clob",
        IonType::Blob => "blob",
        IonType::List => "list",
        IonType::SExp => "sexp",
        IonType::Struct => "struct",
    }
}

/// Reads one item, whose annotations are `annotations`, into `b`. It recurses once per level of nesting, which the
/// builder caps at 255, since each container opens in the builder before its children are read.
fn read_item<R>(
    reader: &mut R,
    item: StreamItem,
    annotations: &Annotations,
    b: &mut JsonBuilder,
) -> Result<(), IonDecodeError>
where
    R: IonReader<Item = StreamItem, Symbol = Symbol>,
{
    if annotations.has_json {
        return Err(invalid(format!("a nested {JSON_ANNOT} is not allowed")));
    }
    let datetime = match (annotations.len, annotations.datetime) {
        (0, _) => None,
        (1, Some(kind)) => Some(kind),
        _ => {
            return Err(invalid(format!(
                "the annotations {} are not allowed inside {JSON_ANNOT}",
                annotations.list()
            )))
        }
    };
    // The datetime annotation is checked before nulls, as PLK does.
    if let Some(kind) = datetime {
        return match item {
            StreamItem::Value(IonType::Struct) => read_datetime(reader, kind, b),
            StreamItem::Null(_) => Err(invalid(format!(
                "{} must annotate a struct, got null",
                kind.annotation()
            ))),
            StreamItem::Value(t) => Err(invalid(format!(
                "{} must annotate a struct, got {}",
                kind.annotation(),
                ion_type_name(t)
            ))),
            StreamItem::Nothing => Err(IonDecodeError::Unknown),
        };
    }
    let typ = match item {
        StreamItem::Null(IonType::Null) => return b.null().map_err(build_error),
        StreamItem::Null(t) => {
            return Err(invalid(format!(
                "only an untyped null is allowed, got null.{}",
                ion_type_name(t)
            )))
        }
        StreamItem::Value(t) => t,
        StreamItem::Nothing => return Err(IonDecodeError::Unknown),
    };
    match typ {
        IonType::Bool => b.bool(reader.read_bool()?).map_err(build_error),
        IonType::Int => {
            let v = match reader.read_int()? {
                Int::I64(i) => Some(i),
                Int::BigInt(i) => i.to_i64(),
            };
            match v {
                Some(v) => match i32::try_from(v) {
                    Ok(v) => b.int(v),
                    Err(_) => b.bigint(v),
                }
                .map_err(build_error),
                None => Err(invalid(
                    "an integer too large for BIGINT; write it as an Ion decimal, with a trailing period",
                )),
            }
        }
        IonType::Decimal => read_decimal(reader.read_decimal()?, b),
        IonType::Float => {
            let v = reader.read_f64()?;
            if !v.is_finite() {
                // As Kotlin prints a double.
                let text = if v.is_nan() {
                    "NaN"
                } else if v > 0.0 {
                    "Infinity"
                } else {
                    "-Infinity"
                };
                return Err(invalid(format!(
                    "{text} is not allowed, because JSON text can't write it"
                )));
            }
            b.double(v).map_err(build_error)
        }
        IonType::String => b.string(reader.read_str()?).map_err(build_error),
        IonType::List => {
            b.begin_array().map_err(build_error)?;
            reader.step_in()?;
            loop {
                let item = reader.next()?;
                if item == StreamItem::Nothing {
                    break;
                }
                let annotations = Annotations::read(reader, 0)?;
                read_item(reader, item, &annotations, b)?;
            }
            reader.step_out()?;
            b.end().map_err(build_error)
        }
        IonType::Struct => {
            b.begin_object().map_err(build_error)?;
            reader.step_in()?;
            loop {
                let item = reader.next()?;
                if item == StreamItem::Nothing {
                    break;
                }
                let name = reader.field_name()?;
                let key = symbol_text(&name, "a field name")?;
                b.key(key).map_err(build_error)?;
                let annotations = Annotations::read(reader, 0)?;
                read_item(reader, item, &annotations, b)?;
            }
            reader.step_out()?;
            b.end().map_err(build_error)
        }
        IonType::Null
        | IonType::Symbol
        | IonType::Timestamp
        | IonType::Clob
        | IonType::Blob
        | IonType::SExp => Err(invalid(format!(
            "an Ion {} is not allowed",
            ion_type_name(typ)
        ))),
    }
}

/// The scale of `d`, in O(1). ion-rs' `Decimal::scale()` negates the exponent, which overflows for an exponent of
/// `i64::MIN`, as in `1d-9223372036854775808`: a debug build panics and a release build returns `i64::MIN`. That
/// scale is past every limit, so it is `None` here in both. ion-rs has no other way to read the exponent.
///
/// A build with both overflow checks and `panic = "abort"` can't catch that panic, so such a number aborts it.
pub(crate) fn scale(d: &Decimal) -> Option<i64> {
    std::panic::catch_unwind(|| d.scale())
        .ok()
        .filter(|&s| s != i64::MIN)
}

/// A JSON number written as an Ion decimal, with every digit. The checks never do more than linear work on the
/// digits: ion-rs' `Decimal::precision()`, which counts digits by dividing by 10 in a loop, is never called.
fn read_decimal(d: Decimal, b: &mut JsonBuilder) -> Result<(), IonDecodeError> {
    let too_long = || {
        invalid(format!(
            "this reader reads a decimal of at most {MAX_DECIMAL_DIGITS} digits"
        ))
    };
    let Some(scale) = scale(&d) else {
        return Err(too_long());
    };
    if scale < 0 {
        return Err(invalid(
            "this reader does not read a decimal with a negative scale, such as 1d3 (write 1000.)",
        ));
    }
    let scale = u16::try_from(scale)
        .ok()
        .filter(|&s| usize::from(s) <= MAX_DECIMAL_DIGITS)
        .ok_or_else(too_long)?;
    // The precision is PLK's: the digit count, or the scale if that is larger (`DatumIonReader.kt:496`). Zero has
    // one digit.
    if d.is_zero() {
        // A negative zero, which `BigDecimal` can't hold, becomes zero with the same scale.
        return b
            .decimal_i128_with_precision(0, scale, scale.max(1))
            .map_err(build_error);
    }
    let (coefficient, _) = BigDecimal::try_from(d)?.into_bigint_and_exponent();
    if coefficient.bits() > MAX_DECIMAL_BITS {
        return Err(too_long());
    }
    // At most 1,001 digits.
    let digits = coefficient.magnitude().to_string();
    let precision = u16::try_from(digits.len())
        .ok()
        .filter(|&p| usize::from(p) <= MAX_DECIMAL_DIGITS)
        .ok_or_else(too_long)?;
    b.decimal_digits_with_precision(
        coefficient.is_negative(),
        &digits,
        scale,
        precision.max(scale),
    )
    .map_err(build_error)
}

/// The value of a datetime field: an int, the second as whole seconds and nanoseconds, or an offset in minutes.
#[derive(Clone, Copy)]
enum FieldValue {
    Int(i32),
    Second(u8, u32),
    Offset(Option<i16>),
}

/// A `$date`, `$time` or `$timestamp` struct inside `$json`, read strictly, as PLK's `readJsonDatetime`
/// (`DatumIonReader.kt:505-580`): every listed field, with no annotations and no other fields.
fn read_datetime<R>(
    reader: &mut R,
    kind: DatetimeKind,
    b: &mut JsonBuilder,
) -> Result<(), IonDecodeError>
where
    R: IonReader<Item = StreamItem, Symbol = Symbol>,
{
    let annot = kind.annotation();
    let fields = kind.fields();
    let mut values: [Option<FieldValue>; 7] = [None; 7];
    reader.step_in()?;
    loop {
        let item = reader.next()?;
        if item == StreamItem::Nothing {
            break;
        }
        let name = reader.field_name()?;
        let name = symbol_text(&name, "a field name")?;
        let Some(field) = fields.iter().copied().find(|f| f.name() == name) else {
            return Err(invalid(format!(
                "{annot} has an unexpected field {}",
                shown(name)
            )));
        };
        let slot = &mut values[field as usize];
        if slot.is_some() {
            return Err(invalid(format!("{annot} repeats the field {name}")));
        }
        if reader.has_annotations() {
            return Err(invalid(format!(
                "the field {name} of {annot} can't have annotations"
            )));
        }
        *slot = Some(match field {
            Field::Second => match item {
                StreamItem::Value(IonType::Decimal) => {
                    let (s, ns) = read_second(reader.read_decimal()?).ok_or_else(|| {
                        invalid(format!(
                            "this reader reads the field second of {annot} from 0 to less than \
                             {SECONDS_PER_MINUTE}, with at most {MAX_SECOND_SCALE} digits after the point"
                        ))
                    })?;
                    FieldValue::Second(s, ns)
                }
                _ => {
                    return Err(invalid(format!(
                        "the field second of {annot} must be an Ion decimal, such as 59. or 59.5"
                    )))
                }
            },
            Field::Offset => match item {
                StreamItem::Null(IonType::Null) => FieldValue::Offset(None),
                StreamItem::Value(IonType::Int) => {
                    let minutes = read_field_int(reader, annot, name)?;
                    let max = i32::from(MAX_OFFSET_MINUTES);
                    if !(-max..=max).contains(&minutes) {
                        return Err(invalid(format!(
                            "this reader reads the field offset of {annot} from -{max} to {max} minutes"
                        )));
                    }
                    // Within ±1,080, so it fits.
                    FieldValue::Offset(Some(minutes as i16))
                }
                _ => {
                    return Err(invalid(format!(
                    "the field offset of {annot} must be an Ion int or null, in minutes from UTC"
                )))
                }
            },
            _ => match item {
                StreamItem::Value(IonType::Int) => {
                    FieldValue::Int(read_field_int(reader, annot, name)?)
                }
                _ => {
                    return Err(invalid(format!(
                        "the field {name} of {annot} must be an Ion int"
                    )))
                }
            },
        });
    }
    reader.step_out()?;

    if let Some(missing) = fields.iter().find(|f| values[**f as usize].is_none()) {
        return Err(invalid(format!("{annot} has no field {}", missing.name())));
    }
    let int = |f: Field| match values[f as usize] {
        Some(FieldValue::Int(i)) => i,
        _ => 0,
    };
    // An int outside a `u8` is out of range for every field, so 255 gives the builder's reason for it.
    let small = |f: Field| u8::try_from(int(f)).unwrap_or(u8::MAX);
    let date = if fields.contains(&Field::Year) {
        let year = int(Field::Year);
        if !(MIN_JSON_YEAR..=MAX_JSON_YEAR).contains(&year) {
            return Err(invalid(format!(
                "the field year of {annot} must be from {MIN_JSON_YEAR} to {MAX_JSON_YEAR} (SQL:2023 Part 2, Table 13)"
            )));
        }
        Some(JsonDate {
            // From 1 to 9999, so it fits.
            year: year as i16,
            month: small(Field::Month),
            day: small(Field::Day),
        })
    } else {
        None
    };
    let time = match values[Field::Second as usize] {
        Some(FieldValue::Second(second, nanosecond)) => Some(JsonTime {
            hour: small(Field::Hour),
            minute: small(Field::Minute),
            second,
            nanosecond,
        }),
        _ => None,
    };
    let offset = match values[Field::Offset as usize] {
        Some(FieldValue::Offset(o)) => o,
        _ => None,
    };
    let built = match (date, time) {
        (Some(d), None) => b.date(d),
        (None, Some(t)) => b.time(t, offset),
        (Some(d), Some(t)) => b.timestamp(d, t, offset),
        (None, None) => return Err(IonDecodeError::Unknown),
    };
    built.map_err(|e| match e {
        BuildError::Datetime(reason) | BuildError::DatetimeRange(reason) => {
            invalid(format!("{annot} is not a valid {}: {reason}", &annot[1..]))
        }
        e => build_error(e),
    })
}

/// A datetime field's int, which must fit 32 bits, as PLK's `intValueExact`.
fn read_field_int<R>(reader: &mut R, annot: &str, name: &str) -> Result<i32, IonDecodeError>
where
    R: IonReader<Item = StreamItem, Symbol = Symbol>,
{
    let v = match reader.read_int()? {
        Int::I64(i) => i32::try_from(i).ok(),
        Int::BigInt(i) => i.to_i32(),
    };
    v.ok_or_else(|| invalid(format!("the field {name} of {annot} is out of range")))
}

/// The `second` field, from 0 to under 60 with at most 9 digits after the point, as whole seconds and nanoseconds.
/// `None` if it is out of range.
///
/// It is checked with integers only. `bigdecimal` compares by scaling by the exponent, so a comparison of
/// `5d-1000000000` would build a number of 10^9 digits. Unlike other decimals, it may have a negative scale: PLK
/// reads `5d1` as 50.
fn read_second(d: Decimal) -> Option<(u8, u32)> {
    let scale = scale(&d)?;
    if scale > MAX_SECOND_SCALE {
        return None;
    }
    if d.is_zero() {
        // Zero of any sign and exponent.
        return Some((0, 0));
    }
    if d.is_less_than_zero() || scale < -1 {
        // Below zero, or a non-zero coefficient times at least 100.
        return None;
    }
    let (coefficient, _) = BigDecimal::try_from(d).ok()?.into_bigint_and_exponent();
    if coefficient.bits() > 64 {
        return None;
    }
    let coefficient = u128::from(coefficient.to_u64()?);
    // From -1 to 9, so the power is from 0 to 10.
    let nanos = coefficient.checked_mul(10u128.pow((MAX_SECOND_SCALE - scale) as u32))?;
    if nanos >= SECONDS_PER_MINUTE * NANOS_PER_SECOND {
        return None;
    }
    Some((
        (nanos / NANOS_PER_SECOND) as u8,
        (nanos % NANOS_PER_SECOND) as u32,
    ))
}

/// Writes a value of type JSON: `$json::` and then the item, in the form [`decode_json`] reads.
///
/// Ion has one int type and no declared precision, so an item read back can differ from the one written: a BIGINT
/// that fits INTEGER is an INTEGER, and a DECIMAL's precision is at least its scale. ion-rs' text writer doesn't
/// escape control characters, and its text reader refuses them, so a string that holds one reads back only from
/// binary Ion.
// TODO: write a control character as an escape in text Ion once ion-rs' text writer does.
pub(crate) fn encode_json<I>(writer: &mut I, item: &JsonItem) -> IonEncodeResult
where
    I: IonWriter,
{
    write_view(writer, item.view(), Some(JSON_ANNOT))
}

/// Writes one item. `outer` is the `$json` annotation for the outermost item, written before a datetime's own.
fn write_view<I>(writer: &mut I, v: JsonView<'_>, outer: Option<&str>) -> IonEncodeResult
where
    I: IonWriter,
{
    let annotate = |writer: &mut I, own: Option<&str>| {
        let annotations: Vec<&str> = outer.into_iter().chain(own).collect();
        if !annotations.is_empty() {
            writer.set_annotations(annotations);
        }
    };
    match v.kind() {
        JsonKind::Null => {
            annotate(writer, None);
            writer.write_null(IonType::Null)?;
        }
        JsonKind::Array => {
            annotate(writer, None);
            writer.step_in(IonType::List)?;
            for e in v.elements() {
                write_view(writer, e, None)?;
            }
            writer.step_out()?;
        }
        JsonKind::Object => {
            annotate(writer, None);
            writer.step_in(IonType::Struct)?;
            for (k, e) in v.members() {
                writer.set_field_name(k);
                write_view(writer, e, None)?;
            }
            writer.step_out()?;
        }
        JsonKind::Scalar => {
            let Some(s) = v.scalar() else {
                return Err(IonEncodeError::UnsupportedType("json"));
            };
            let own = match s {
                JsonScalar::Date(_) => Some(DATE_ANNOT),
                JsonScalar::Time(_) | JsonScalar::TimeTz(..) => Some(TIME_ANNOT),
                JsonScalar::Timestamp(..) | JsonScalar::TimestampTz(..) => Some(TIMESTAMP_ANNOT),
                _ => None,
            };
            annotate(writer, own);
            write_scalar(writer, s)?;
        }
        _ => return Err(IonEncodeError::UnsupportedType("json")),
    }
    Ok(())
}

fn write_scalar<I>(writer: &mut I, s: JsonScalar<'_>) -> IonEncodeResult
where
    I: IonWriter,
{
    match s {
        JsonScalar::String(v) => writer.write_string(v)?,
        JsonScalar::Bool(v) => writer.write_bool(v)?,
        JsonScalar::Int(v) => writer.write_i64(i64::from(v))?,
        JsonScalar::BigInt(v) => writer.write_i64(v)?,
        JsonScalar::Double(v) => writer.write_f64(v)?,
        JsonScalar::Decimal(d) => writer.write_decimal(&ion_decimal(d)?)?,
        JsonScalar::Date(d) => write_datetime(writer, Some(d), None, None)?,
        JsonScalar::Time(t) => write_datetime(writer, None, Some(t), None)?,
        JsonScalar::TimeTz(t, o) => write_datetime(writer, None, Some(t), Some(o))?,
        JsonScalar::Timestamp(d, t) => write_datetime(writer, Some(d), Some(t), None)?,
        JsonScalar::TimestampTz(d, t, o) => write_datetime(writer, Some(d), Some(t), Some(o))?,
        _ => return Err(IonEncodeError::UnsupportedType("json")),
    }
    Ok(())
}

fn ion_decimal(d: JsonDecimal<'_>) -> Result<Decimal, IonEncodeError> {
    match d {
        JsonDecimal::Small {
            mantissa, scale, ..
        } => Ok(Decimal::new(mantissa, -i64::from(scale))),
        JsonDecimal::Exact {
            negative,
            digits,
            scale,
            ..
        } => {
            let sign = if negative { "-" } else { "" };
            // At most 1,000 digits, from a valid item.
            let big = BigDecimal::from_str(&format!("{sign}{digits}e-{scale}"))
                .map_err(|_| IonEncodeError::UnsupportedType("json decimal"))?;
            Ok(Decimal::from(big))
        }
        _ => Err(IonEncodeError::UnsupportedType("json decimal")),
    }
}

/// A datetime as its struct: `second` is a decimal of the seconds and nanoseconds with trailing zeros trimmed, and
/// `offset` is in minutes, or null without a time zone.
fn write_datetime<I>(
    writer: &mut I,
    date: Option<JsonDate>,
    time: Option<JsonTime>,
    offset: Option<i16>,
) -> IonEncodeResult
where
    I: IonWriter,
{
    writer.step_in(IonType::Struct)?;
    if let Some(d) = date {
        writer.set_field_name(Field::Year.name());
        writer.write_i64(i64::from(d.year))?;
        writer.set_field_name(Field::Month.name());
        writer.write_i64(i64::from(d.month))?;
        writer.set_field_name(Field::Day.name());
        writer.write_i64(i64::from(d.day))?;
    }
    if let Some(t) = time {
        writer.set_field_name(Field::Hour.name());
        writer.write_i64(i64::from(t.hour))?;
        writer.set_field_name(Field::Minute.name());
        writer.write_i64(i64::from(t.minute))?;
        let mut coefficient =
            u64::from(t.second) * NANOS_PER_SECOND as u64 + u64::from(t.nanosecond);
        let mut exponent = -MAX_SECOND_SCALE;
        // Trims trailing zeros.
        while exponent < 0 && coefficient.is_multiple_of(10) {
            coefficient /= 10;
            exponent += 1;
        }
        writer.set_field_name(Field::Second.name());
        writer.write_decimal(&Decimal::new(coefficient, exponent))?;
        writer.set_field_name(Field::Offset.name());
        match offset {
            Some(o) => writer.write_i64(i64::from(o))?,
            None => writer.write_null(IonType::Null)?,
        }
    }
    writer.step_out()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_field_has_its_index() {
        use Field::*;
        for (i, f) in [Year, Month, Day, Hour, Minute, Second, Offset]
            .iter()
            .enumerate()
        {
            assert_eq!(*f as usize, i);
        }
    }

    #[test]
    fn second_is_checked_with_integers() {
        assert_eq!(read_second(Decimal::new(5, 1)), Some((50, 0)));
        assert_eq!(
            read_second(Decimal::new(59_999_999_999u64, -9)),
            Some((59, 999_999_999))
        );
        assert_eq!(read_second(Decimal::new(60, 0)), None);
        assert_eq!(read_second(Decimal::new(6, 1)), None);
        assert_eq!(read_second(Decimal::new(1, 2)), None);
        assert_eq!(read_second(Decimal::new(5, 1_000_000_000)), None);
        assert_eq!(read_second(Decimal::new(0, 1_000_000_000)), Some((0, 0)));
        assert_eq!(
            read_second(Decimal::negative_zero_with_exponent(-3)),
            Some((0, 0))
        );
        assert_eq!(read_second(Decimal::new(-5, -1)), None);
        assert_eq!(read_second(Decimal::new(1, -10)), None);
    }
}

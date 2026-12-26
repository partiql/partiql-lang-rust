use delegate::delegate;
use ion_rs_old::{Decimal, Int, IonError, IonReader, IonType, StreamItem, Symbol};
use once_cell::sync::Lazy;
use partiql_value::json::{JsonItem, MAX_OFFSET_MINUTES};
use partiql_value::{
    Bag, DateTime, EdgeDirection, Graph, GraphBuildError, GraphBuilder, Interval, IntervalKind,
    List, SimpleGraph, Tuple, Value, Variant,
};
use regex::RegexSet;
use rust_decimal::prelude::ToPrimitive;
use std::collections::HashMap;

use crate::boxed_ion::BoxedIonType;
use crate::common::{
    Encoding, BAG_ANNOT, BOXED_ION_ANNOT, DATE_ANNOT, GRAPH_ANNOT, INTERVAL_DT_ANNOT,
    INTERVAL_DT_KEYS, INTERVAL_SIGN_KEY, INTERVAL_YM_ANNOT, INTERVAL_YM_KEYS, MISSING_ANNOT,
    RE_SET_TIME_PARTS, TIMESTAMP_ANNOT, TIME_ANNOT, TIME_PARTS_HOUR, TIME_PARTS_MINUTE,
    TIME_PARTS_OFFSET, TIME_PARTS_SECOND, TIME_PARTS_TZ_HOUR, TIME_PARTS_TZ_MINUTE,
};
use crate::json::{self, DatetimeKind};
use crate::util::decimal_from_ion_text;
use std::mem::replace;
use std::num::NonZeroU8;
use std::rc::Rc;
use thiserror::Error;
use time::Duration;

/// Errors in ion decoding.
///
/// ### Notes
/// This is marked `#[non_exhaustive]`, to reserve the right to add more variants in the future.
#[derive(Error, Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum IonDecodeError {
    /// Ion Reader error.
    #[error("Ion read error: `{}`", .0)]
    IonReaderError(IonError),

    /// Unsupported type error.
    #[error("Ion read error: unsupported value of type `{}`", .0)]
    UnsupportedType(&'static str),

    /// Conversion error.
    #[error("Ion read error: conversion error `{}`", .0)]
    ConversionError(String),

    /// Stream error.
    #[error("Ion read error: stream error `{}`", .0)]
    StreamError(String),

    /// A value annotated `$json` that is not a valid value of type JSON. EXPERIMENTAL.
    #[error("Invalid $json value: {}", .0)]
    InvalidJson(String),

    /// A value nests more levels deep than the reader allows: more than this many below a
    /// `$graph` read with a depth limit.
    #[error("Ion read error: values nest more than {0} levels below the graph")]
    TooDeep(usize),

    /// An `$ion::` value in a `$graph` read with a depth limit: it would be read whole, with
    /// no depth count.
    #[error("Ion read error: an `$ion::` graph payload is not read under a depth limit")]
    BoxedUnderDepthLimit,

    /// Any other reading error.
    #[error("Ion read error: unknown error")]
    Unknown,
}

impl From<IonError> for IonDecodeError {
    fn from(value: IonError) -> Self {
        IonDecodeError::IonReaderError(value)
    }
}

impl From<rust_decimal::Error> for IonDecodeError {
    fn from(value: rust_decimal::Error) -> Self {
        IonDecodeError::ConversionError(format!("bad decimal conversion: `{value}`"))
    }
}

/// Result of attempts to decode a [`Value`] from Ion.
pub type IonDecodeResult = Result<Value, IonDecodeError>;

/// Config for construction an Ion decoder.
pub struct IonDecoderConfig {
    mode: Encoding,
}

impl IonDecoderConfig {
    /// Set the mode to `mode`
    #[must_use]
    pub fn with_mode(mut self, mode: crate::Encoding) -> Self {
        self.mode = mode;
        self
    }
}

impl Default for IonDecoderConfig {
    fn default() -> Self {
        IonDecoderConfig {
            mode: crate::Encoding::Ion,
        }
    }
}

/// Builder for creating a decoder.
pub struct IonDecoderBuilder {
    config: IonDecoderConfig,
}

impl IonDecoderBuilder {
    /// Create the builder from 'config'
    #[must_use]
    pub fn new(config: IonDecoderConfig) -> Self {
        Self { config }
    }

    /// Create a decoder given the previously specified config and an ion [`Reader`].
    pub fn build<'a>(
        self,
        reader: impl 'a + IonReader<Item = StreamItem, Symbol = Symbol>,
    ) -> Result<IonValueIter<'a>, IonDecodeError> {
        let decoder = SimpleIonValueDecoder {};
        let inner: Box<dyn Iterator<Item = IonDecodeResult>> = match self.config.mode {
            crate::Encoding::Ion => Box::new(IonValueIterInner::new(reader, decoder)),
            crate::Encoding::PartiqlEncodedAsIon => {
                let decoder = PartiqlEncodedIonValueDecoder {
                    inner: decoder,
                    max_depth: None,
                };
                Box::new(IonValueIterInner::new(reader, decoder))
            }
        };

        Ok(IonValueIter { inner })
    }
}

impl Default for IonDecoderBuilder {
    fn default() -> Self {
        Self::new(Default::default())
    }
}

/// An Iterator over [`IonDecodeResult`] corresponding to the decoded top-level Ion stream values.
///
/// When a top-level value fails to decode, the iterator returns the error for that value and goes on with the next
/// top-level value. The stream ends after an error that the Ion reader can't go on past: an error when it moves to
/// the next top-level value, or an error when it steps out of the failed value. Such an error comes from the input,
/// which is not valid Ion. Once the iterator returns `None`, it always returns `None`.
pub struct IonValueIter<'a> {
    inner: Box<dyn Iterator<Item = IonDecodeResult> + 'a>,
}

impl Iterator for IonValueIter<'_> {
    type Item = IonDecodeResult;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next()
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

struct IonValueIterInner<D, R>
where
    D: IonValueDecoder<R>,
    R: IonReader<Item = StreamItem, Symbol = Symbol>,
{
    reader: R,
    decoder: D,
    /// The stream has ended, at its end or after an error the reader can't go on past.
    done: bool,
    /// An error to return on the next call, after which the stream ends.
    pending: Option<IonDecodeError>,
}

impl<D, R> IonValueIterInner<D, R>
where
    D: IonValueDecoder<R>,
    R: IonReader<Item = StreamItem, Symbol = Symbol>,
{
    fn new(reader: R, decoder: D) -> Self {
        Self {
            reader,
            decoder,
            done: false,
            pending: None,
        }
    }

    /// Puts the reader back at the top level after the top-level value failed to decode with `err`. A value can
    /// fail at any depth inside its containers, and the decoders don't step out on an error, so the next value
    /// would come from inside the failed one. Any error can be recovered from this way, also an
    /// [`IonDecodeError::IonReaderError`] for valid Ion of the wrong shape, such as a symbol with no text. If the
    /// step-out fails, the input is not valid Ion and the stream ends. Its error comes next, unless `err` is already
    /// a reader error, which likely has the same cause.
    fn recover(&mut self, err: &IonDecodeError) {
        while self.reader.depth() > 0 {
            if let Err(e) = self.reader.step_out() {
                if matches!(err, IonDecodeError::IonReaderError(_)) {
                    self.done = true;
                } else {
                    self.pending = Some(e.into());
                }
                return;
            }
        }
    }
}

impl<D, R> Iterator for IonValueIterInner<D, R>
where
    D: IonValueDecoder<R>,
    R: IonReader<Item = StreamItem, Symbol = Symbol>,
{
    type Item = IonDecodeResult;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(err) = self.pending.take() {
            self.done = true;
            return Some(Err(err));
        }
        if self.done {
            return None;
        }
        let result = match self.reader.next() {
            Ok(StreamItem::Value(typ)) => self.decoder.decode_value(&mut self.reader, typ),
            Ok(StreamItem::Null(_)) => self.decoder.decode_null(&mut self.reader),
            Ok(StreamItem::Nothing) => {
                self.done = true;
                return None;
            }
            Err(e) => {
                // The reader returns this error again on every later call.
                self.done = true;
                return Some(Err(e.into()));
            }
        };
        if let Err(err) = &result {
            self.recover(err);
        }
        Some(result)
    }
}
#[inline]
fn dispatch_decode_value<R, D>(decoder: &D, reader: &mut R, typ: IonType) -> IonDecodeResult
where
    R: IonReader<Item = StreamItem, Symbol = Symbol>,
    D: IonValueDecoder<R> + ?Sized,
{
    match typ {
        IonType::Null => decoder.decode_null(reader),
        IonType::Bool => decoder.decode_bool(reader),
        IonType::Int => decoder.decode_int(reader),
        IonType::Float => decoder.decode_float(reader),
        IonType::Decimal => decoder.decode_decimal(reader),
        IonType::Timestamp => decoder.decode_timestamp(reader),
        IonType::Symbol => decoder.decode_symbol(reader),
        IonType::String => decoder.decode_string(reader),
        IonType::Clob => decoder.decode_clob(reader),
        IonType::Blob => decoder.decode_blob(reader),
        IonType::List => decoder.decode_list(reader),
        IonType::SExp => decoder.decode_sexp(reader),
        IonType::Struct => decoder.decode_struct(reader),
    }
}

trait IonValueDecoder<R>
where
    R: IonReader<Item = StreamItem, Symbol = Symbol>,
{
    #[inline]
    fn decode_value(&self, reader: &mut R, typ: IonType) -> IonDecodeResult {
        dispatch_decode_value(self, reader, typ)
    }

    fn decode_null(&self, reader: &mut R) -> IonDecodeResult;
    fn decode_bool(&self, reader: &mut R) -> IonDecodeResult;
    fn decode_int(&self, reader: &mut R) -> IonDecodeResult;
    fn decode_float(&self, reader: &mut R) -> IonDecodeResult;
    fn decode_decimal(&self, reader: &mut R) -> IonDecodeResult;
    fn decode_timestamp(&self, reader: &mut R) -> IonDecodeResult;
    fn decode_symbol(&self, reader: &mut R) -> IonDecodeResult;
    fn decode_string(&self, reader: &mut R) -> IonDecodeResult;
    fn decode_clob(&self, reader: &mut R) -> IonDecodeResult;
    fn decode_blob(&self, reader: &mut R) -> IonDecodeResult;
    fn decode_list(&self, reader: &mut R) -> IonDecodeResult;
    fn decode_sexp(&self, reader: &mut R) -> IonDecodeResult;
    fn decode_struct(&self, reader: &mut R) -> IonDecodeResult;
}

fn ion_decimal_to_decimal(ion_dec: Decimal) -> Result<rust_decimal::Decimal, IonDecodeError> {
    decimal_from_ion_text(ion_decimal_exponent(&ion_dec), || ion_dec.to_string())
}

/// The exponent of an ion-rs 0.18 decimal, which has no exponent accessor. It is `None` for an
/// exponent of `i64::MIN`, which `json::scale` can't read. It doesn't panic, but a debug build
/// prints the overflow it catches for that exponent to stderr.
///
/// This is for the workspace's own tools, such as pqlite, and is not a stable API.
#[doc(hidden)]
pub fn ion_decimal_exponent(d: &Decimal) -> Option<i64> {
    json::scale(d).map(|scale| -scale)
}

struct SimpleIonValueDecoder {}

impl<R> IonValueDecoder<R> for SimpleIonValueDecoder
where
    R: IonReader<Item = StreamItem, Symbol = Symbol>,
{
    #[inline]
    fn decode_null(&self, _: &mut R) -> IonDecodeResult {
        Ok(Value::Null)
    }

    #[inline]
    fn decode_bool(&self, reader: &mut R) -> IonDecodeResult {
        Ok(Value::Boolean(reader.read_bool()?))
    }

    #[inline]
    fn decode_int(&self, reader: &mut R) -> IonDecodeResult {
        match reader.read_int()? {
            Int::I64(i) => Ok(Value::Integer(i)),
            Int::BigInt(_) => Err(IonDecodeError::UnsupportedType("bigint")),
        }
    }

    #[inline]
    fn decode_float(&self, reader: &mut R) -> IonDecodeResult {
        Ok(Value::Real(reader.read_f64()?.into()))
    }

    #[inline]
    fn decode_decimal(&self, reader: &mut R) -> IonDecodeResult {
        let dec = ion_decimal_to_decimal(reader.read_decimal()?);
        Ok(Value::Decimal(Box::new(dec?)))
    }

    #[inline]
    fn decode_timestamp(&self, reader: &mut R) -> IonDecodeResult {
        let ts = reader.read_timestamp()?;
        let offset = ts.offset();
        let datetime = DateTime::from_ymdhms_nano_offset_minutes(
            ts.year(),
            NonZeroU8::new(ts.month() as u8).ok_or(IonDecodeError::ConversionError(
                "month outside of range".into(),
            ))?,
            ts.day() as u8,
            ts.hour() as u8,
            ts.minute() as u8,
            ts.second() as u8,
            ts.nanoseconds(),
            offset,
        );
        Ok(datetime.into())
    }

    #[inline]
    fn decode_symbol(&self, reader: &mut R) -> IonDecodeResult {
        Ok(Value::String(Box::new(
            reader.read_symbol()?.text_or_error()?.to_string(),
        )))
    }

    #[inline]
    fn decode_string(&self, reader: &mut R) -> IonDecodeResult {
        Ok(Value::String(Box::new(
            reader.read_string()?.text().to_string(),
        )))
    }

    #[inline]
    fn decode_clob(&self, reader: &mut R) -> IonDecodeResult {
        Ok(Value::Blob(Box::new(reader.read_clob()?.as_slice().into())))
    }

    #[inline]
    fn decode_blob(&self, reader: &mut R) -> IonDecodeResult {
        Ok(Value::Blob(Box::new(reader.read_blob()?.as_slice().into())))
    }

    #[inline]
    fn decode_list(&self, reader: &mut R) -> IonDecodeResult {
        decode_list(self, reader)
    }

    #[inline]
    fn decode_sexp(&self, _: &mut R) -> IonDecodeResult {
        Err(IonDecodeError::UnsupportedType("sexp"))
    }

    #[inline]
    fn decode_struct(&self, reader: &mut R) -> IonDecodeResult {
        decode_struct(self, reader)
    }
}

#[inline]
fn decode_list<R>(decoder: &impl IonValueDecoder<R>, reader: &mut R) -> IonDecodeResult
where
    R: IonReader<Item = StreamItem, Symbol = Symbol>,
{
    reader.step_in()?;
    let mut values = vec![];
    'values: loop {
        let item = reader.next()?;
        let val = match item {
            StreamItem::Value(typ) => decoder.decode_value(reader, typ)?,
            StreamItem::Null(_) => decoder.decode_null(reader)?,
            StreamItem::Nothing => break 'values,
        };
        values.push(val);
    }
    reader.step_out()?;
    Ok(List::from(values).into())
}

#[inline]
fn decode_struct<R>(decoder: &impl IonValueDecoder<R>, reader: &mut R) -> IonDecodeResult
where
    R: IonReader<Item = StreamItem, Symbol = Symbol>,
{
    let mut tuple = Tuple::new();
    reader.step_in()?;
    'kv: loop {
        let item = reader.next()?;
        let (key, value) = match item {
            StreamItem::Value(typ) => {
                let field_name = reader.field_name()?;
                (field_name, decoder.decode_value(reader, typ)?)
            }
            StreamItem::Null(_) => (reader.field_name()?, decoder.decode_null(reader)?),
            StreamItem::Nothing => break 'kv,
        };
        tuple.insert(key.text_or_error()?, value);
    }
    reader.step_out()?;
    Ok(tuple.into())
}

/// An interval written as a struct of `keys` (`years`, `months`, or `days` to `nanos`) and an
/// optional `sign` (`"+"` or `"-"`), each field optional, as partiql-tests writes them: an
/// absent field is 0 and an absent sign `+`. A field's value is a non-negative integer; it need
/// not be normalized (`{months: 14}` is a year and two months).
fn decode_interval<R>(reader: &mut R, kind: IntervalKind) -> IonDecodeResult
where
    R: IonReader<Item = StreamItem, Symbol = Symbol>,
{
    let err = |why: &str| IonDecodeError::ConversionError(format!("interval: {why}"));
    let keys: &[&str] = match kind {
        IntervalKind::YearMonth => &INTERVAL_YM_KEYS,
        IntervalKind::DayTime => &INTERVAL_DT_KEYS,
        _ => return Err(err("unsupported interval kind")),
    };
    let mut negative = None;
    let mut values: Vec<Option<u64>> = vec![None; keys.len()];
    reader.step_in()?;
    loop {
        let typ = match reader.next()? {
            StreamItem::Value(typ) => typ,
            StreamItem::Null(_) => return Err(err("a field is null")),
            StreamItem::Nothing => break,
        };
        let name = reader.field_name()?;
        let name = name.text_or_error()?;
        if name == INTERVAL_SIGN_KEY {
            if negative.is_some() || typ != IonType::String {
                return Err(err("`sign` must be one string, \"+\" or \"-\""));
            }
            negative = Some(match reader.read_str()? {
                "+" => false,
                "-" => true,
                _ => return Err(err("`sign` must be \"+\" or \"-\"")),
            });
            continue;
        }
        let slot = keys
            .iter()
            .position(|k| *k == name)
            .and_then(|i| values.get_mut(i))
            .filter(|v| v.is_none())
            .ok_or_else(|| err(&format!("unexpected or repeated field `{name}`")))?;
        let value = match typ {
            IonType::Int => match reader.read_int()? {
                Int::I64(i) => u64::try_from(i).ok(),
                Int::BigInt(_) => None,
            },
            _ => None,
        };
        *slot =
            Some(value.ok_or_else(|| err(&format!("`{name}` must be a non-negative integer")))?);
    }
    reader.step_out()?;

    // The amount is built signed, in `i128`, so that the most negative interval, whose
    // magnitude is one more than the most positive, reads back.
    let sign: i128 = if negative == Some(true) { -1 } else { 1 };
    let values: Vec<i128> = values.iter().map(|v| i128::from(v.unwrap_or(0))).collect();
    let overflow = || err("out of range");
    const SCALES: [i128; 5] = [
        86_400_000_000_000,
        3_600_000_000_000,
        60_000_000_000,
        1_000_000_000,
        1,
    ];
    let interval = match kind {
        IntervalKind::YearMonth => values[0]
            .checked_mul(12)
            .and_then(|m| m.checked_add(values[1]))
            .and_then(|m| i64::try_from(sign * m).ok())
            .map(Interval::from_months),
        IntervalKind::DayTime => values
            .iter()
            .zip(SCALES)
            .try_fold(0i128, |sum, (v, s)| v.checked_mul(s)?.checked_add(sum))
            .and_then(|n| Interval::from_nanos(sign * n)),
        _ => return Err(err("unsupported interval kind")),
    };
    Ok(Value::from(interval.ok_or_else(overflow)?))
}

struct PartiqlEncodedIonValueDecoder {
    inner: SimpleIonValueDecoder,
    /// The reader depth of the `$graph` struct and how many levels below it a value may be,
    /// if limited.
    max_depth: Option<(usize, usize)>,
}

/// Whether the value the reader is on is annotated `$graph`: a graph in PartiQL-encoded Ion.
pub fn is_graph(reader: &impl IonReader<Item = StreamItem, Symbol = Symbol>) -> bool {
    has_annotation(reader, GRAPH_ANNOT)
}

/// Reads the `$graph` struct the reader is on into a graph, whatever the encoding of the values
/// around it: payloads are always PartiQL-encoded Ion (`$bag::`, `$missing::`, datetimes), so
/// one text gives one graph. An id is a symbol or a string, and a payload may be `null` or
/// `$missing::null`. Errors name elements by position, never by id or payload.
///
/// With `max_depth`, a value more than `max_depth` levels below the `$graph` struct is an
/// error rather than a deeper recursion, for readers of untrusted input. The graph's own
/// levels count: a payload is 3 levels below the struct (inside it, `nodes` and the element),
/// so in `$graph::{nodes: [{id: a, payload: [1]}], edges: []}` the `1` is 4 levels below. A value
/// past the limit is [`IonDecodeError::TooDeep`]. Under a limit, an `$ion::` payload is an error
/// too, since it would be read whole.
pub fn decode_graph<R>(
    reader: &mut R,
    max_depth: Option<usize>,
) -> Result<SimpleGraph, IonDecodeError>
where
    R: IonReader<Item = StreamItem, Symbol = Symbol>,
{
    PartiqlEncodedIonValueDecoder {
        inner: SimpleIonValueDecoder {},
        max_depth: max_depth.map(|max| (reader.depth(), max)),
    }
    .decode_graph_value(reader)
}

/// Whether the value the reader is on is annotated `$json`: a value of type JSON in PartiQL-encoded Ion.
/// EXPERIMENTAL.
///
/// `$json` must be the first annotation, so a value with `$json` after another annotation, such as
/// `$date::$json::1`, is [`IonDecodeError::InvalidJson`]. Read the value with [`decode_json`].
pub fn is_json<R>(reader: &R) -> Result<bool, IonDecodeError>
where
    R: IonReader<Item = StreamItem, Symbol = Symbol>,
{
    json::has_json_annotation(reader)
}

/// Reads the `$json` value the reader is on as an SQL/JSON item, by the rules of PartiQL-encoded Ion,
/// whatever the encoding of the values around it. EXPERIMENTAL.
///
/// The rules are those of [`IonDecoderBuilder`] in PartiQL-encoded mode, and the item's own caps
/// apply (`partiql_value::json::MAX_DEPTH` and `MAX_TAPE_BYTES`). A value that is not annotated
/// `$json`, or is not a valid value of type JSON, is [`IonDecodeError::InvalidJson`].
pub fn decode_json<R>(reader: &mut R) -> Result<JsonItem, IonDecodeError>
where
    R: IonReader<Item = StreamItem, Symbol = Symbol>,
{
    if !json::has_json_annotation(reader)? {
        return Err(IonDecodeError::InvalidJson(
            "the value is not annotated $json".to_string(),
        ));
    }
    let item = reader.current();
    json::decode_json_item(reader, item)
}

#[inline]
fn has_annotation(
    reader: &impl IonReader<Item = StreamItem, Symbol = Symbol>,
    annot: &str,
) -> bool {
    reader.annotations().any(|a| a.is_ok_and(|a| a == annot))
}

static TIME_PARTS_PATTERN_SET: Lazy<RegexSet> =
    Lazy::new(|| RegexSet::new(RE_SET_TIME_PARTS).unwrap());

/// A node or edge of a `$graph` as read, before the graph is built.
struct GElem {
    id: String,
    labels: Vec<String>,
    payload: Option<Value>,
}

/// An edge's ends as read: from, direction, to.
type Ends = (String, EdgeDir, String);

/// The direction in an edge's `ends`: `->`, `<-` or `--`.
enum EdgeDir {
    Out,
    In,
    Undirected,
}

/// The error for a `$graph` that is no graph.
fn graph_error(why: String) -> IonDecodeError {
    IonDecodeError::ConversionError(format!("invalid graph: {why}"))
}

/// `node 4` or `edge 3`, from an element's kind and position.
fn element_name((is_edge, i): (bool, usize)) -> String {
    match is_edge {
        true => format!("edge {i}"),
        false => format!("node {i}"),
    }
}

/// The text of the symbol or string the reader is on.
fn read_text<R>(reader: &mut R) -> Result<String, IonDecodeError>
where
    R: IonReader<Item = StreamItem, Symbol = Symbol>,
{
    Ok(match reader.current() {
        StreamItem::Value(IonType::Symbol) => reader.read_symbol()?.text_or_error()?.to_string(),
        _ => reader.read_string()?.text().to_string(),
    })
}

impl PartiqlEncodedIonValueDecoder {
    fn decode_date<R>(&self, reader: &mut R) -> IonDecodeResult
    where
        R: IonReader<Item = StreamItem, Symbol = Symbol>,
    {
        let ts = reader.read_timestamp()?;
        let datetime = DateTime::from_ymd(
            ts.year(),
            NonZeroU8::new(ts.month() as u8).ok_or(IonDecodeError::ConversionError(
                "month outside of range".into(),
            ))?,
            ts.day() as u8,
        );
        Ok(datetime.into())
    }

    fn decode_time<R>(&self, reader: &mut R) -> IonDecodeResult
    where
        R: IonReader<Item = StreamItem, Symbol = Symbol>,
    {
        fn out_of_range(unit: &str) -> IonDecodeError {
            IonDecodeError::ConversionError(format!("value for {unit} outside of range"))
        }
        fn expect_u8<R>(
            reader: &mut R,
            typ: Option<IonType>,
            unit: &'static str,
            max: u8,
        ) -> Result<u8, IonDecodeError>
        where
            R: IonReader<Item = StreamItem, Symbol = Symbol>,
        {
            match typ {
                Some(IonType::Int) => match reader.read_int()? {
                    Int::I64(i) => u8::try_from(i).ok().filter(|i| *i <= max),
                    Int::BigInt(_) => None,
                }
                .ok_or_else(|| out_of_range(unit)),
                _ => Err(IonDecodeError::ConversionError(format!(
                    "value for {unit} unexpected type"
                ))),
            }
        }
        /// A time zone part from `-max` to `max`.
        fn maybe_i8<R>(
            reader: &mut R,
            typ: Option<IonType>,
            unit: &'static str,
            max: i8,
        ) -> Result<Option<i8>, IonDecodeError>
        where
            R: IonReader<Item = StreamItem, Symbol = Symbol>,
        {
            match typ {
                Some(IonType::Int) => match reader.read_int()? {
                    Int::I64(i) => i8::try_from(i).ok().filter(|i| (-max..=max).contains(i)),
                    Int::BigInt(_) => None,
                }
                .map(Some)
                .ok_or_else(|| out_of_range(unit)),
                None => Ok(None),
                Some(IonType::Null) => Ok(None),
                _ => Err(IonDecodeError::ConversionError(format!(
                    "value for {unit} unexpected type {typ:?}"
                ))),
            }
        }
        /// An offset in minutes, as its hours and minutes. NULL is a time without a time zone.
        fn maybe_offset<R>(
            reader: &mut R,
            typ: Option<IonType>,
        ) -> Result<(Option<i8>, Option<i8>), IonDecodeError>
        where
            R: IonReader<Item = StreamItem, Symbol = Symbol>,
        {
            let max = i64::from(MAX_OFFSET_MINUTES);
            match typ {
                Some(IonType::Int) => match reader.read_int()? {
                    // Within 18 hours, so both parts fit.
                    Int::I64(i) if (-max..=max).contains(&i) => {
                        Ok((Some((i / 60) as i8), Some((i % 60) as i8)))
                    }
                    _ => Err(out_of_range("offset")),
                },
                None => Ok((None, None)),
                Some(typ) => Err(IonDecodeError::ConversionError(format!(
                    "value for offset unexpected type {typ:?}"
                ))),
            }
        }
        fn expect_f64<R>(
            reader: &mut R,
            typ: Option<IonType>,
            unit: &'static str,
        ) -> Result<f64, IonDecodeError>
        where
            R: IonReader<Item = StreamItem, Symbol = Symbol>,
        {
            match typ {
                Some(IonType::Decimal) => {
                    let dec = ion_decimal_to_decimal(reader.read_decimal()?);
                    Ok(dec?.to_f64().unwrap_or(0f64))
                }
                Some(IonType::Float) => Ok(reader.read_f64()?),
                _ => Err(IonDecodeError::ConversionError(format!(
                    "value for {unit} unexpected type"
                ))),
            }
        }

        #[derive(Default)]
        struct TimeParts {
            pub hour: Option<u8>,
            pub minute: Option<u8>,
            pub second: Option<f64>,
            pub tz_hour: Option<i8>,
            pub tz_minute: Option<i8>,
        }

        let mut time = TimeParts::default();
        let mut seen = [false; RE_SET_TIME_PARTS.len()];
        let patterns: &RegexSet = &TIME_PARTS_PATTERN_SET;

        reader.step_in()?;
        #[allow(irrefutable_let_patterns)]
        while let item = reader.next()? {
            let (key, typ) = match item {
                StreamItem::Value(typ) => (reader.field_name()?, Some(typ)),
                StreamItem::Null(_) => (reader.field_name()?, None),
                StreamItem::Nothing => break,
            };
            let Some(part) = patterns.matches(key.text_or_error()?).into_iter().next() else {
                return Err(IonDecodeError::ConversionError(
                    "unexpected field name for time".to_string(),
                ));
            };
            if replace(&mut seen[part], true) {
                return Err(IonDecodeError::ConversionError(
                    "repeated field name for time".to_string(),
                ));
            }
            match part {
                TIME_PARTS_HOUR => time.hour = Some(expect_u8(reader, typ, "hour", 23)?),
                TIME_PARTS_MINUTE => time.minute = Some(expect_u8(reader, typ, "minute", 59)?),
                TIME_PARTS_SECOND => time.second = Some(expect_f64(reader, typ, "second")?),
                // The hours of a `UtcOffset` of the `time` crate, -25 to 25. SQL's own limit is 14.
                TIME_PARTS_TZ_HOUR => time.tz_hour = maybe_i8(reader, typ, "tz_hour", 25)?,
                TIME_PARTS_TZ_MINUTE => time.tz_minute = maybe_i8(reader, typ, "tz_minute", 59)?,
                TIME_PARTS_OFFSET => (time.tz_hour, time.tz_minute) = maybe_offset(reader, typ)?,
                _ => unreachable!("a part that no pattern of `TIME_PARTS_PATTERN_SET` has"),
            }
        }
        if seen[TIME_PARTS_OFFSET] && (seen[TIME_PARTS_TZ_HOUR] || seen[TIME_PARTS_TZ_MINUTE]) {
            return Err(IonDecodeError::ConversionError(
                "a time has both `offset` and a time zone part".to_string(),
            ));
        }
        reader.step_out()?;

        let hour = time.hour.ok_or_else(|| {
            IonDecodeError::ConversionError("expected `hour` key for DateTime".into())
        })?;
        let minute = time.minute.ok_or_else(|| {
            IonDecodeError::ConversionError("expected `minute` key for DateTime".into())
        })?;
        let second = time.second.ok_or_else(|| {
            IonDecodeError::ConversionError("expected `second` key for DateTime".into())
        })?;
        // Rounding to nanoseconds can give 60, as for 59.9999999999.
        let seconds = Some(second)
            .filter(|second| (0. ..60.).contains(second))
            .map(Duration::seconds_f64)
            .filter(|seconds| seconds.whole_seconds() < 60)
            .ok_or_else(|| out_of_range("second"))?;
        let datetime = DateTime::from_hms_nano_tz(
            hour,
            minute,
            seconds.whole_seconds() as u8,
            seconds.subsec_nanoseconds() as u32,
            time.tz_hour,
            time.tz_minute,
        );
        Ok(datetime.into())
    }

    fn decode_boxed<R>(&self, reader: &mut R) -> IonDecodeResult
    where
        R: IonReader<Item = StreamItem, Symbol = Symbol>,
    {
        let annot: Vec<_> = reader
            .annotations()
            .skip(1) // skip the `$ion` boxing annotation
            .filter_map(|s| s.ok().and_then(|s| s.text().map(|s| s.to_string())))
            .collect();
        let mut loader = ion_elt::ElementLoader::for_reader(reader);
        let elt = loader.materialize_current()?.unwrap();
        let elt = elt.with_annotations(annot);

        let ion_ctor = Box::new(BoxedIonType {});
        let contents = elt.to_string();
        Ok(Value::from(
            Variant::new(contents, ion_ctor)
                .map_err(|e| IonDecodeError::StreamError(e.to_string()))?,
        ))
    }

    fn decode_graph<R>(&self, reader: &mut R) -> IonDecodeResult
    where
        R: IonReader<Item = StreamItem, Symbol = Symbol>,
    {
        let graph = self.decode_graph_value(reader)?;
        Ok(Value::Graph(Box::new(Graph::Simple(Rc::new(graph)))))
    }

    /// The `$graph` struct the reader is on, as a graph. Errors name elements by position,
    /// never by id or payload.
    fn decode_graph_value<R>(&self, reader: &mut R) -> Result<SimpleGraph, IonDecodeError>
    where
        R: IonReader<Item = StreamItem, Symbol = Symbol>,
    {
        let lists = "a graph has one `nodes` list and one `edges` list, and no other field";
        let mut nodes = None;
        let mut edges = None;
        reader.step_in()?;
        loop {
            match reader.next()? {
                StreamItem::Value(IonType::List) => match reader.field_name()?.text_or_error()? {
                    "nodes" if nodes.is_none() => nodes = Some(self.decode_nodes(reader)?),
                    "edges" if edges.is_none() => edges = Some(self.decode_edges(reader)?),
                    _ => return Err(graph_error(lists.into())),
                },
                StreamItem::Nothing => break,
                _ => return Err(graph_error(lists.into())),
            }
        }
        reader.step_out()?;
        let (Some(nodes), Some(edges)) = (nodes, edges) else {
            return Err(graph_error(lists.into()));
        };

        // Checked here, so that the errors name positions rather than ids
        let mut positions: HashMap<&str, (bool, usize)> =
            HashMap::with_capacity(nodes.len() + edges.len());
        let node_ids = nodes
            .iter()
            .enumerate()
            .map(|(i, n)| ((false, i), n.id.as_str()));
        let edge_ids = edges
            .iter()
            .enumerate()
            .map(|(i, (e, _))| ((true, i), e.id.as_str()));
        for (at, id) in node_ids.chain(edge_ids) {
            if let Some(&first) = positions.get(id) {
                return Err(graph_error(format!(
                    "{} and {} have the same id",
                    element_name(first),
                    element_name(at)
                )));
            }
            positions.insert(id, at);
        }
        for (i, (_, (from, _, to))) in edges.iter().enumerate() {
            for end in [from, to] {
                if !matches!(positions.get(end.as_str()), Some((false, _))) {
                    return Err(graph_error(format!(
                        "edge {i} names an endpoint that is not a node"
                    )));
                }
            }
        }
        drop(positions);

        let mut builder = GraphBuilder::new();
        for node in nodes {
            builder = builder.node(node.id, node.labels, node.payload);
        }
        for (edge, (from, dir, to)) in edges {
            let (from, to, dir) = match dir {
                EdgeDir::Out => (from, to, EdgeDirection::Directed),
                EdgeDir::In => (to, from, EdgeDirection::Directed),
                EdgeDir::Undirected => (from, to, EdgeDirection::Undirected),
            };
            builder = builder.edge(edge.id, from, to, edge.labels, edge.payload, dir);
        }
        // The checks above find what `build` would name by id. These messages hold no ids, so
        // the errors stay id-free if the two ever drift.
        builder.build().map_err(|e| match e {
            GraphBuildError::TooLarge { .. } => graph_error(e.to_string()),
            GraphBuildError::DuplicateId(_) => graph_error("two elements have the same id".into()),
            GraphBuildError::UnknownEndpoint { .. } => {
                graph_error("an edge names an endpoint that is not a node".into())
            }
            _ => graph_error("the elements do not make a graph".into()),
        })
    }

    /// The nodes of a `$graph`: a list of structs with an `id` (a symbol or a string),
    /// optional `labels` (strings) and an optional `payload` (any value, `null` and
    /// `$missing::null` included).
    fn decode_nodes<R>(&self, reader: &mut R) -> Result<Vec<GElem>, IonDecodeError>
    where
        R: IonReader<Item = StreamItem, Symbol = Symbol>,
    {
        self.decode_list_of(reader, false, |node, _| Some(node))
    }

    /// The edges of a `$graph`: as nodes, each with its `ends`, `(a -> b)`, `(a <- b)` or
    /// `(a -- b)`.
    fn decode_edges<R>(&self, reader: &mut R) -> Result<Vec<(GElem, Ends)>, IonDecodeError>
    where
        R: IonReader<Item = StreamItem, Symbol = Symbol>,
    {
        self.decode_list_of(reader, true, |edge, ends| ends.map(|ends| (edge, ends)))
    }

    /// The list of elements the reader is on, each made by `make` from the element and its
    /// `ends`; `make` gives `None` for an edge with none.
    fn decode_list_of<R, T>(
        &self,
        reader: &mut R,
        edges: bool,
        make: impl Fn(GElem, Option<Ends>) -> Option<T>,
    ) -> Result<Vec<T>, IonDecodeError>
    where
        R: IonReader<Item = StreamItem, Symbol = Symbol>,
    {
        reader.step_in()?;
        let mut elems = vec![];
        loop {
            let name = element_name((edges, elems.len()));
            match reader.next()? {
                StreamItem::Nothing => break,
                StreamItem::Value(IonType::Struct) => {
                    let (elem, ends) = self.decode_element(reader, edges, &name)?;
                    let elem = make(elem, ends)
                        .ok_or_else(|| graph_error(format!("{name} has no `ends`")))?;
                    elems.push(elem);
                }
                _ => return Err(graph_error(format!("{name} is not a struct"))),
            }
        }
        reader.step_out()?;
        Ok(elems)
    }

    fn decode_element<R>(
        &self,
        reader: &mut R,
        edge: bool,
        name: &str,
    ) -> Result<(GElem, Option<Ends>), IonDecodeError>
    where
        R: IonReader<Item = StreamItem, Symbol = Symbol>,
    {
        let mut id = None;
        let mut labels: Option<Vec<String>> = None;
        let mut ends = None;
        let mut payload = None;
        reader.step_in()?;
        loop {
            let item = reader.next()?;
            if item == StreamItem::Nothing {
                break;
            }
            let fname = reader.field_name()?;
            let field = fname.text_or_error()?;
            let repeated = match field {
                "id" => id.is_some(),
                "labels" => labels.is_some(),
                "ends" => ends.is_some(),
                "payload" => payload.is_some(),
                _ => false,
            };
            if repeated {
                return Err(graph_error(format!("{name} has `{field}` twice")));
            }
            match (field, item) {
                ("id", StreamItem::Value(IonType::Symbol | IonType::String)) => {
                    id = Some(read_text(reader)?);
                }
                ("labels", StreamItem::Value(IonType::List)) => {
                    let mut names = vec![];
                    reader.step_in()?;
                    loop {
                        match reader.next()? {
                            StreamItem::Value(IonType::String) => names.push(read_text(reader)?),
                            StreamItem::Nothing => break,
                            _ => {
                                return Err(graph_error(format!(
                                    "a label of {name} is not a string"
                                )))
                            }
                        }
                    }
                    reader.step_out()?;
                    labels = Some(names);
                }
                ("ends", StreamItem::Value(IonType::SExp)) if edge => {
                    ends = Some(read_ends(reader)?.ok_or_else(|| {
                        graph_error(format!(
                            "the `ends` of {name} are not (a -> b), (a <- b) or (a -- b)"
                        ))
                    })?);
                }
                ("payload", StreamItem::Value(typ)) => {
                    payload = Some(self.decode_value(reader, typ)?);
                }
                ("payload", StreamItem::Null(_)) => {
                    payload = Some(self.decode_null(reader)?);
                }
                ("id" | "labels", _) => {
                    return Err(graph_error(format!(
                        "{name} has `{field}` of the wrong type"
                    )));
                }
                ("ends", _) if edge => {
                    return Err(graph_error(format!(
                        "{name} has `{field}` of the wrong type"
                    )));
                }
                _ => return Err(graph_error(format!("{name} has a field it cannot have"))),
            }
        }
        reader.step_out()?;
        let Some(id) = id else {
            return Err(graph_error(format!("{name} has no `id`")));
        };
        let elem = GElem {
            id,
            labels: labels.unwrap_or_default(),
            payload,
        };
        Ok((elem, ends))
    }

    /// Under a depth limit, an error for a value past it, and for an `$ion::` value, which is
    /// read whole, at any depth.
    fn check_depth<R>(&self, reader: &R) -> Result<(), IonDecodeError>
    where
        R: IonReader<Item = StreamItem, Symbol = Symbol>,
    {
        let Some((base, max)) = self.max_depth else {
            return Ok(());
        };
        if reader.depth() > base.saturating_add(max) {
            return Err(IonDecodeError::TooDeep(max));
        }
        if has_annotation(reader, BOXED_ION_ANNOT) {
            return Err(IonDecodeError::BoxedUnderDepthLimit);
        }
        Ok(())
    }
}

/// The `(a -> b)` S-expression the reader is on: two ids (symbols or strings) around a
/// direction symbol, `None` for any other shape.
fn read_ends<R>(reader: &mut R) -> Result<Option<(String, EdgeDir, String)>, IonDecodeError>
where
    R: IonReader<Item = StreamItem, Symbol = Symbol>,
{
    reader.step_in()?;
    let mut parts: Vec<(IonType, String)> = vec![];
    let mut fits = true;
    loop {
        match reader.next()? {
            StreamItem::Nothing => break,
            StreamItem::Value(typ @ (IonType::Symbol | IonType::String)) if parts.len() < 3 => {
                parts.push((typ, read_text(reader)?))
            }
            _ => fits = false,
        }
    }
    reader.step_out()?;
    let Ok([(_, from), (dir_type, dir), (_, to)]) = <[(IonType, String); 3]>::try_from(parts)
    else {
        return Ok(None);
    };
    let dir = match (fits, dir_type, dir.as_str()) {
        (true, IonType::Symbol, "->") => EdgeDir::Out,
        (true, IonType::Symbol, "<-") => EdgeDir::In,
        (true, IonType::Symbol, "--") => EdgeDir::Undirected,
        _ => return Ok(None),
    };
    Ok(Some((from, dir, to)))
}

impl<R> IonValueDecoder<R> for PartiqlEncodedIonValueDecoder
where
    R: IonReader<Item = StreamItem, Symbol = Symbol>,
{
    fn decode_value(&self, reader: &mut R, typ: IonType) -> IonDecodeResult {
        self.check_depth(reader)?;
        // `$json` after `$ion` is an error, not a boxed Ion value annotated `$json`: `$json` must come first.
        if json::has_json_annotation(reader)? {
            json::decode_json(reader, StreamItem::Value(typ))
        } else if has_annotation(reader, BOXED_ION_ANNOT) {
            self.decode_boxed(reader)
        } else {
            dispatch_decode_value(self, reader, typ)
        }
    }

    #[inline]
    fn decode_null(&self, reader: &mut R) -> IonDecodeResult {
        self.check_depth(reader)?;
        if json::has_json_annotation(reader)? {
            json::decode_json(reader, reader.current())
        } else if has_annotation(reader, BOXED_ION_ANNOT) {
            self.decode_boxed(reader)
        } else if has_annotation(reader, MISSING_ANNOT) {
            Ok(Value::Missing)
        } else {
            Ok(Value::Null)
        }
    }

    #[inline]
    fn decode_timestamp(&self, reader: &mut R) -> IonDecodeResult {
        if has_annotation(reader, DATE_ANNOT) {
            self.decode_date(reader)
        } else {
            self.inner.decode_timestamp(reader)
        }
    }

    #[inline]
    fn decode_list(&self, reader: &mut R) -> IonDecodeResult {
        let is_bag = has_annotation(reader, BAG_ANNOT);
        let list = decode_list(self, reader);
        if is_bag {
            Ok(Bag::from(list?.coerce_into_list()).into())
        } else {
            list
        }
    }

    #[inline]
    fn decode_struct(&self, reader: &mut R) -> IonDecodeResult {
        // `$date` and `$timestamp` follow the rules of `$json`: every field, once, and an `offset`
        // that is an int or a plain null. `$time` is older than those rules, and also reads what
        // this crate writes: a float `second`, no `offset`, a typed null, or the time zone parts.
        if has_annotation(reader, TIME_ANNOT) {
            self.decode_time(reader)
        } else if has_annotation(reader, DATE_ANNOT) {
            json::decode_datetime(reader, DatetimeKind::Date)
        } else if has_annotation(reader, TIMESTAMP_ANNOT) {
            json::decode_datetime(reader, DatetimeKind::Timestamp)
        } else if has_annotation(reader, GRAPH_ANNOT) {
            self.decode_graph(reader)
        } else if has_annotation(reader, INTERVAL_YM_ANNOT) {
            decode_interval(reader, IntervalKind::YearMonth)
        } else if has_annotation(reader, INTERVAL_DT_ANNOT) {
            decode_interval(reader, IntervalKind::DayTime)
        } else {
            decode_struct(self, reader)
        }
    }

    delegate! {
        to self.inner {
            fn decode_bool(&self, reader: &mut R) -> IonDecodeResult;
            fn decode_int(&self, reader: &mut R) -> IonDecodeResult;
            fn decode_float(&self, reader: &mut R) -> IonDecodeResult;
            fn decode_decimal(&self, reader: &mut R) -> IonDecodeResult;
            fn decode_symbol(&self, reader: &mut R) -> IonDecodeResult;
            fn decode_string(&self, reader: &mut R) -> IonDecodeResult;
            fn decode_clob(&self, reader: &mut R) -> IonDecodeResult;
            fn decode_blob(&self, reader: &mut R) -> IonDecodeResult;
            fn decode_sexp(&self, reader: &mut R) -> IonDecodeResult;
        }
    }
}

// Code in this module is copied from ion-rs v0.18, in order to make use of `materialize_current`,
// which is not exposed there.
mod ion_elt {
    use ion_rs_old::element::{Element, IntoAnnotatedElement, Sequence, Struct, Value};
    use ion_rs_old::{IonReader, IonResult, StreamItem, Symbol};

    /// Helper type; wraps an [ElementReader] and recursively materializes the next value in the
    /// reader's input, reporting any errors that might occur along the way.
    pub(crate) struct ElementLoader<'a, R: ?Sized> {
        reader: &'a mut R,
    }

    impl<'a, R: IonReader<Item = StreamItem, Symbol = Symbol> + ?Sized> ElementLoader<'a, R> {
        pub(crate) fn for_reader(reader: &'a mut R) -> ElementLoader<'a, R> {
            ElementLoader { reader }
        }

        /// Advances the reader to the next value in the stream and uses [Self::materialize_current]
        /// to materialize it.
        pub(crate) fn materialize_next(&mut self) -> IonResult<Option<Element>> {
            // Advance the reader to the next value
            let _ = self.reader.next()?;
            self.materialize_current()
        }

        /// Recursively materialize the reader's current Ion value and returns it as `Ok(Some(value))`.
        /// If there are no more values at this level, returns `Ok(None)`.
        /// If an error occurs while materializing the value, returns an `Err`.
        /// Calling this method advances the reader and consumes the current value.
        pub(crate) fn materialize_current(&mut self) -> IonResult<Option<Element>> {
            // Collect this item's annotations into a Vec. We have to do this before materializing the
            // value itself because materializing a collection requires advancing the reader further.
            let mut annotations = Vec::new();
            // Current API limitations require `self.reader.annotations()` to heap allocate its
            // iterator even if there aren't annotations. `self.reader.has_annotations()` is trivial
            // and allows us to skip the heap allocation in the common case.
            if self.reader.has_annotations() {
                for annotation in self.reader.annotations() {
                    annotations.push(annotation?);
                }
            }

            let value = match self.reader.current() {
                // No more values at this level of the stream
                StreamItem::Nothing => return Ok(None),
                // This is a typed null
                StreamItem::Null(ion_type) => Value::Null(ion_type),
                // This is a non-null value
                StreamItem::Value(ion_type) => {
                    use ion_rs_old::IonType::*;
                    match ion_type {
                        Null => unreachable!("non-null value had IonType::Null"),
                        Bool => Value::Bool(self.reader.read_bool()?),
                        Int => Value::Int(self.reader.read_int()?),
                        Float => Value::Float(self.reader.read_f64()?),
                        Decimal => Value::Decimal(self.reader.read_decimal()?),
                        Timestamp => Value::Timestamp(self.reader.read_timestamp()?),
                        Symbol => Value::Symbol(self.reader.read_symbol()?),
                        String => Value::String(self.reader.read_string()?),
                        Clob => Value::Clob(self.reader.read_clob()?.into()),
                        Blob => Value::Blob(self.reader.read_blob()?.into()),
                        // It's a collection; recursively materialize all of this value's children
                        List => Value::List(self.materialize_sequence()?),
                        SExp => Value::SExp(self.materialize_sequence()?),
                        Struct => Value::Struct(self.materialize_struct()?),
                    }
                }
            };
            Ok(Some(value.with_annotations(annotations)))
        }

        /// Steps into the current sequence and materializes each of its children to construct
        /// an [`Vec<Element>`]. When all of the children have been materialized, steps out.
        /// The reader MUST be positioned over a list or s-expression when this is called.
        fn materialize_sequence(&mut self) -> IonResult<Sequence> {
            let mut child_elements = Vec::new();
            self.reader.step_in()?;
            while let Some(element) = self.materialize_next()? {
                child_elements.push(element);
            }
            self.reader.step_out()?;
            Ok(child_elements.into())
        }

        /// Steps into the current struct and materializes each of its fields to construct
        /// an [`Struct`]. When all of the fields have been materialized, steps out.
        /// The reader MUST be positioned over a struct when this is called.
        fn materialize_struct(&mut self) -> IonResult<Struct> {
            let mut child_elements = Vec::new();
            self.reader.step_in()?;
            while let StreamItem::Value(_) | StreamItem::Null(_) = self.reader.next()? {
                let field_name = self.reader.field_name()?;
                let value = self
                    .materialize_current()?
                    .expect("materialize_current() returned None for user data");
                child_elements.push((field_name, value));
            }
            self.reader.step_out()?;
            Ok(Struct::from_iter(child_elements))
        }
    }
}

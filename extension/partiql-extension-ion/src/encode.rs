use delegate::delegate;

use ion_rs_old::element::reader::ElementReader;
use ion_rs_old::element::writer::ElementWriter;
use ion_rs_old::{IonError, IonType, IonWriter};
use ordered_float::OrderedFloat;
use partiql_value::json::JsonItem;
use partiql_value::{
    Bag, DateTime, EdgeDirection, GElemRef, Graph, Interval, IntervalKind, List, SimpleGraph,
    Tuple, Value, Variant,
};
use rust_decimal::Decimal;

use crate::boxed_ion::{dynvar_to_boxed_ion, BoxedIonType};
use crate::common::{
    BAG_ANNOT, BOXED_ION_ANNOT, DATE_ANNOT, GRAPH_ANNOT, INTERVAL_DT_ANNOT, INTERVAL_DT_KEYS,
    INTERVAL_SIGN_KEY, INTERVAL_YM_ANNOT, INTERVAL_YM_KEYS, MISSING_ANNOT, TIME_ANNOT,
    TIME_PART_HOUR_KEY, TIME_PART_MINUTE_KEY, TIME_PART_SECOND_KEY, TIME_PART_TZ_HOUR_KEY,
    TIME_PART_TZ_MINUTE_KEY,
};
use crate::json;
use crate::Encoding;
use thiserror::Error;
use time::{Date, Duration, Time, UtcOffset};

/// Errors in ion encoding.
///
/// ### Notes
/// This is marked `#[non_exhaustive]`, to reserve the right to add more variants in the future.
#[derive(Error, Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum IonEncodeError {
    /// Ion Writer error.
    #[error("Ion write error: `{}`", .0)]
    IonWriterError(IonError),

    /// Unsupported type error.
    #[error("Ion write error: unsupported value of type `{}`", .0)]
    UnsupportedType(&'static str),
}

impl From<IonError> for IonEncodeError {
    fn from(value: IonError) -> Self {
        IonEncodeError::IonWriterError(value)
    }
}

/// Result of attempts to encode a [`Value`] to Ion.
pub type IonEncodeResult = Result<(), IonEncodeError>;

/// Config for construction an Ion encoder.
pub struct IonEncoderConfig {
    mode: Encoding,
}

impl IonEncoderConfig {
    /// Set the mode to `mode`
    #[must_use]
    pub fn with_mode(mut self, mode: crate::Encoding) -> Self {
        self.mode = mode;
        self
    }
}

impl Default for IonEncoderConfig {
    fn default() -> Self {
        IonEncoderConfig {
            mode: crate::Encoding::Ion,
        }
    }
}

/// Builder for creating an encoder.
pub struct IonEncoderBuilder {
    config: IonEncoderConfig,
}

impl IonEncoderBuilder {
    /// Create the builder from 'config'
    #[must_use]
    pub fn new(config: IonEncoderConfig) -> Self {
        Self { config }
    }

    /// Create a encoder given the previously specified config and an ion [`IonWriter`].
    pub fn build<'a, W, I>(
        self,
        writer: &'a mut I,
    ) -> Result<Box<dyn ValueEncoder<W, I> + 'a>, IonEncodeError>
    where
        W: 'a,
        I: IonWriter<Output = W> + 'a,
    {
        let encoder = SimpleIonValueEncoder { writer };
        let encoder: Box<dyn ValueEncoder<W, I>> = match self.config.mode {
            crate::Encoding::Ion => Box::new(encoder),
            crate::Encoding::PartiqlEncodedAsIon => {
                Box::new(PartiqlEncodedIonValueEncoder { inner: encoder })
            }
        };

        Ok(encoder)
    }
}

impl Default for IonEncoderBuilder {
    fn default() -> Self {
        Self::new(Default::default())
    }
}

/// An encoder which will write [`Value`]s as Ion stream values.
pub trait ValueEncoder<W, I>
where
    I: IonWriter<Output = W>,
{
    /// A reference to the writer used by this encoder.
    fn writer(&mut self) -> &mut I;

    /// Write an Ion stream value from the given [`Value`]
    fn write_value(&mut self, value: &Value) -> IonEncodeResult;
}

trait IonValueEncoder<W, I>: ValueEncoder<W, I>
where
    I: IonWriter<Output = W>,
{
    fn get_writer(&mut self) -> &mut I;

    #[inline]
    fn encode_value(&mut self, value: &Value) -> IonEncodeResult {
        match value {
            Value::Null => self.encode_null(),
            Value::Missing => self.encode_missing(),
            Value::Boolean(b) => self.encode_bool(b),
            Value::Integer(i) => self.encode_int(i),
            Value::Real(r) => self.encode_real(r),
            Value::Decimal(d) => self.encode_decimal(d),
            Value::String(s) => self.encode_string(s.as_ref()),
            Value::Blob(b) => self.encode_blob(b.as_ref()),
            Value::DateTime(dt) => self.encode_datetime(dt.as_ref()),
            Value::Interval(i) => self.encode_interval(i.as_ref()),
            Value::List(l) => self.encode_list(l.as_ref()),
            Value::Bag(b) => self.encode_bag(b.as_ref()),
            Value::Tuple(t) => self.encode_tuple(t.as_ref()),
            Value::Graph(g) => self.encode_graph(g),
            Value::Variant(v) => self.encode_variant(v),
            Value::Json(j) => self.encode_json(j),
            _ => Err(IonEncodeError::UnsupportedType("unknown value variant")),
        }
    }

    fn encode_null(&mut self) -> IonEncodeResult;
    fn encode_missing(&mut self) -> IonEncodeResult;
    fn encode_bool(&mut self, val: &bool) -> IonEncodeResult;
    fn encode_int(&mut self, val: &i64) -> IonEncodeResult;
    fn encode_real(&mut self, val: &OrderedFloat<f64>) -> IonEncodeResult;
    fn encode_decimal(&mut self, val: &Decimal) -> IonEncodeResult;
    fn encode_string(&mut self, val: &str) -> IonEncodeResult;
    fn encode_blob(&mut self, val: &[u8]) -> IonEncodeResult;
    fn encode_datetime(&mut self, val: &DateTime) -> IonEncodeResult;
    fn encode_interval(&mut self, val: &Interval) -> IonEncodeResult;
    fn encode_list(&mut self, val: &List) -> IonEncodeResult;
    fn encode_bag(&mut self, val: &Bag) -> IonEncodeResult;
    fn encode_tuple(&mut self, val: &Tuple) -> IonEncodeResult;
    fn encode_variant(&mut self, val: &Variant) -> IonEncodeResult;
    fn encode_json(&mut self, val: &JsonItem) -> IonEncodeResult;
    fn encode_graph(&mut self, val: &Graph) -> IonEncodeResult;
}

impl<'a, W, I> ValueEncoder<W, I> for SimpleIonValueEncoder<'a, W, I>
where
    W: 'a,
    I: IonWriter<Output = W>,
{
    fn writer(&mut self) -> &mut I {
        self.get_writer()
    }

    #[inline]
    fn write_value(&mut self, value: &Value) -> IonEncodeResult {
        self.encode_value(value)
    }
}

impl<'a, W, I> ValueEncoder<W, I> for PartiqlEncodedIonValueEncoder<'a, W, I>
where
    W: 'a,
    I: IonWriter<Output = W>,
{
    fn writer(&mut self) -> &mut I {
        self.get_writer()
    }

    #[inline]
    fn write_value(&mut self, value: &Value) -> IonEncodeResult {
        self.encode_value(value)
    }
}

struct SimpleIonValueEncoder<'a, W, I>
where
    I: IonWriter<Output = W>,
{
    pub(crate) writer: &'a mut I,
}

impl<'a, W, I> IonValueEncoder<W, I> for SimpleIonValueEncoder<'a, W, I>
where
    W: 'a,
    I: IonWriter<Output = W>,
{
    fn get_writer(&mut self) -> &mut I {
        self.writer
    }

    fn encode_null(&mut self) -> IonEncodeResult {
        Ok(self.writer.write_null(IonType::Null)?)
    }

    fn encode_missing(&mut self) -> IonEncodeResult {
        Err(IonEncodeError::UnsupportedType("missing"))
    }

    fn encode_bool(&mut self, val: &bool) -> IonEncodeResult {
        Ok(self.writer.write_bool(*val)?)
    }

    fn encode_int(&mut self, val: &i64) -> IonEncodeResult {
        Ok(self.writer.write_i64(*val)?)
    }

    fn encode_real(&mut self, val: &OrderedFloat<f64>) -> IonEncodeResult {
        Ok(self.writer.write_f64(val.0)?)
    }

    fn encode_decimal(&mut self, val: &Decimal) -> IonEncodeResult {
        let scale = i64::from(val.scale());
        let mantissa = val.mantissa();
        let dec = ion_rs_old::Decimal::new(mantissa, -scale);
        Ok(self.writer.write_decimal(&dec)?)
    }

    fn encode_string(&mut self, val: &str) -> IonEncodeResult {
        Ok(self.writer.write_string(val)?)
    }

    fn encode_blob(&mut self, val: &[u8]) -> IonEncodeResult {
        Ok(self.writer.write_blob(val)?)
    }

    fn encode_datetime(&mut self, val: &DateTime) -> IonEncodeResult {
        match val {
            DateTime::Timestamp(ts) => {
                let ts = ion_rs_old::Timestamp::with_ymd(
                    ts.year() as u32,
                    ts.month() as u32,
                    u32::from(ts.day()),
                )
                .with_hms(
                    u32::from(ts.hour()),
                    u32::from(ts.minute()),
                    u32::from(ts.second()),
                )
                .with_nanoseconds(ts.nanosecond())
                .build_at_unknown_offset()?;

                Ok(self.writer.write_timestamp(&ts)?)
            }
            DateTime::TimestampWithTz(ts) => {
                let ts = ion_rs_old::Timestamp::with_ymd(
                    ts.year() as u32,
                    ts.month() as u32,
                    u32::from(ts.day()),
                )
                .with_hms(
                    u32::from(ts.hour()),
                    u32::from(ts.minute()),
                    u32::from(ts.second()),
                )
                .with_nanoseconds(ts.nanosecond())
                .build_at_offset(i32::from(ts.offset().whole_minutes()))?;

                Ok(self.writer.write_timestamp(&ts)?)
            }
            _ => Err(IonEncodeError::UnsupportedType(
                "unsupported date time variant",
            )),
        }
    }

    fn encode_interval(&mut self, _val: &Interval) -> IonEncodeResult {
        // Ion has no interval type.
        Err(IonEncodeError::UnsupportedType("interval"))
    }

    fn encode_list(&mut self, val: &List) -> IonEncodeResult {
        encode_list(self, val.iter())
    }

    fn encode_bag(&mut self, _val: &Bag) -> IonEncodeResult {
        Err(IonEncodeError::UnsupportedType("bag"))
    }

    fn encode_tuple(&mut self, val: &Tuple) -> IonEncodeResult {
        encode_tuple(self, val)
    }

    fn encode_variant(&mut self, _: &Variant) -> IonEncodeResult {
        Err(IonEncodeError::UnsupportedType("variant"))
    }

    fn encode_json(&mut self, _: &JsonItem) -> IonEncodeResult {
        // Plain Ion has no JSON type.
        Err(IonEncodeError::UnsupportedType("json"))
    }

    fn encode_graph(&mut self, _: &Graph) -> IonEncodeResult {
        // Plain Ion has no graph type.
        Err(IonEncodeError::UnsupportedType("graph"))
    }
}

#[inline]
fn encode_list<'a, W, I, V>(encoder: &'a mut impl IonValueEncoder<W, I>, vals: V) -> IonEncodeResult
where
    W: 'a,
    I: IonWriter<Output = W> + 'a,
    V: Iterator<Item = &'a Value> + 'a,
{
    encoder.writer().step_in(IonType::List)?;
    for v in vals {
        encoder.encode_value(v)?;
    }
    encoder.writer().step_out()?;

    Ok(())
}

#[inline]
fn encode_tuple<'a, W, I>(
    encoder: &'a mut impl IonValueEncoder<W, I>,
    val: &'a Tuple,
) -> IonEncodeResult
where
    W: 'a,
    I: IonWriter<Output = W> + 'a,
{
    encoder.writer().step_in(IonType::Struct)?;
    for (k, v) in val.pairs() {
        encoder.writer().set_field_name(k);
        encoder.encode_value(v)?;
    }
    encoder.writer().step_out()?;

    Ok(())
}

struct PartiqlEncodedIonValueEncoder<'a, W, I>
where
    I: IonWriter<Output = W>,
{
    inner: SimpleIonValueEncoder<'a, W, I>,
}

impl<'a, W, I> PartiqlEncodedIonValueEncoder<'a, W, I>
where
    W: 'a,
    I: IonWriter<Output = W>,
{
    fn write_date(&mut self, date: &Date) -> IonEncodeResult {
        self.inner
            .writer
            .set_annotations(std::iter::once(DATE_ANNOT));
        let ts = ion_rs_old::Timestamp::with_ymd(
            date.year() as u32,
            date.month() as u32,
            u32::from(date.day()),
        )
        .build()?;

        Ok(self.inner.writer.write_timestamp(&ts)?)
    }

    fn write_timestamp(&mut self, time: &Time, offset: Option<&UtcOffset>) -> IonEncodeResult {
        let writer = &mut self.inner.writer;
        writer.set_annotations(std::iter::once(TIME_ANNOT));
        writer.step_in(IonType::Struct)?;
        writer.set_field_name(TIME_PART_HOUR_KEY);
        writer.write_i64(i64::from(time.hour()))?;
        writer.set_field_name(TIME_PART_MINUTE_KEY);
        writer.write_i64(i64::from(time.minute()))?;
        writer.set_field_name(TIME_PART_SECOND_KEY);

        let seconds = Duration::new(i64::from(time.second()), time.nanosecond() as i32);
        writer.write_f64(seconds.as_seconds_f64())?;

        if let Some(offset) = offset {
            writer.set_field_name(TIME_PART_TZ_HOUR_KEY);
            writer.write_i64(i64::from(offset.whole_hours()))?;
            writer.set_field_name(TIME_PART_TZ_MINUTE_KEY);
            writer.write_i64(i64::from(offset.minutes_past_hour()))?;
        }

        writer.step_out()?;

        Ok(())
    }
}

impl<'a, W, I> PartiqlEncodedIonValueEncoder<'a, W, I>
where
    W: 'a,
    I: IonWriter<Output = W>,
{
    fn write_graph(&mut self, g: &SimpleGraph) -> IonEncodeResult {
        let t = g.topology();
        self.inner
            .writer
            .set_annotations(std::iter::once(GRAPH_ANNOT));
        self.inner.writer.step_in(IonType::Struct)?;
        self.inner.writer.set_field_name("nodes");
        self.inner.writer.step_in(IonType::List)?;
        for node in t.nodes() {
            self.write_element(g, GElemRef::Node(node))?;
        }
        self.inner.writer.step_out()?;
        self.inner.writer.set_field_name("edges");
        self.inner.writer.step_in(IonType::List)?;
        for edge in t.edges() {
            self.write_element(g, GElemRef::Edge(edge))?;
        }
        self.inner.writer.step_out()?;
        self.inner.writer.step_out()?;
        Ok(())
    }

    fn write_element(&mut self, g: &SimpleGraph, elem: GElemRef) -> IonEncodeResult {
        let t = g.topology();
        let missing = || IonEncodeError::UnsupportedType("graph element");
        let writer = &mut self.inner.writer;
        writer.step_in(IonType::Struct)?;
        writer.set_field_name("id");
        writer.write_symbol(t.id(elem).ok_or_else(missing)?)?;
        writer.set_field_name("labels");
        writer.step_in(IonType::List)?;
        for label in t.label_names(elem) {
            writer.write_string(label)?;
        }
        writer.step_out()?;
        if let GElemRef::Edge(edge) = elem {
            let ends = t.ends(edge).ok_or_else(missing)?;
            let id = |n| t.id(GElemRef::Node(n)).ok_or_else(missing);
            let dir = match ends.direction {
                EdgeDirection::Directed => "->",
                EdgeDirection::Undirected => "--",
                _ => return Err(IonEncodeError::UnsupportedType("edge direction")),
            };
            writer.set_field_name("ends");
            writer.step_in(IonType::SExp)?;
            writer.write_symbol(id(ends.from)?)?;
            writer.write_symbol(dir)?;
            writer.write_symbol(id(ends.to)?)?;
            writer.step_out()?;
        }
        if let Some(payload) = g.payload(elem) {
            self.inner.writer.set_field_name("payload");
            self.encode_value(payload)?;
        }
        self.inner.writer.step_out()?;
        Ok(())
    }
}

impl<'a, W, I> IonValueEncoder<W, I> for PartiqlEncodedIonValueEncoder<'a, W, I>
where
    W: 'a,
    I: IonWriter<Output = W>,
{
    fn get_writer(&mut self) -> &mut I {
        self.inner.writer
    }

    fn encode_missing(&mut self) -> IonEncodeResult {
        self.inner
            .writer
            .set_annotations(std::iter::once(MISSING_ANNOT));
        self.inner.writer.write_null(IonType::Null)?;
        Ok(())
    }

    fn encode_datetime(&mut self, val: &DateTime) -> IonEncodeResult {
        match val {
            DateTime::Date(date) => self.write_date(date),
            DateTime::Time(time) => self.write_timestamp(time, None),
            DateTime::TimeWithTz(time, offset) => self.write_timestamp(time, Some(offset)),
            _ => self.inner.encode_datetime(val),
        }
    }

    fn encode_interval(&mut self, val: &Interval) -> IonEncodeResult {
        let to_i64 = |n: u128| {
            i64::try_from(n).map_err(|_| IonEncodeError::UnsupportedType("interval out of range"))
        };
        let (annot, keys, values): (_, &[&str], Vec<i64>) = match val.kind() {
            IntervalKind::YearMonth => (
                INTERVAL_YM_ANNOT,
                &INTERVAL_YM_KEYS,
                vec![to_i64(val.years().into())?, to_i64(val.months().into())?],
            ),
            IntervalKind::DayTime => (
                INTERVAL_DT_ANNOT,
                &INTERVAL_DT_KEYS,
                vec![
                    to_i64(val.days().into())?,
                    to_i64(val.hours().into())?,
                    to_i64(val.minutes().into())?,
                    to_i64(val.seconds().into())?,
                    to_i64(val.nanos().into())?,
                ],
            ),
            _ => return Err(IonEncodeError::UnsupportedType("interval kind")),
        };
        let writer = &mut self.inner.writer;
        writer.set_annotations(std::iter::once(annot));
        writer.step_in(IonType::Struct)?;
        writer.set_field_name(INTERVAL_SIGN_KEY);
        writer.write_string(if val.is_negative() { "-" } else { "+" })?;
        for (key, value) in keys.iter().zip(values) {
            writer.set_field_name(key);
            writer.write_i64(value)?;
        }
        writer.step_out()?;
        Ok(())
    }

    fn encode_list(&mut self, val: &List) -> IonEncodeResult {
        encode_list(self, val.iter())
    }

    fn encode_bag(&mut self, val: &Bag) -> IonEncodeResult {
        self.inner
            .writer
            .set_annotations(std::iter::once(BAG_ANNOT));
        encode_list(self, val.iter())
    }

    fn encode_tuple(&mut self, val: &Tuple) -> IonEncodeResult {
        encode_tuple(self, val)
    }

    fn encode_variant(&mut self, var: &Variant) -> IonEncodeResult {
        let ion_ctor = Box::new(BoxedIonType {});
        let var_type = var.type_tag();
        if var_type != ion_ctor {
            Err(IonEncodeError::UnsupportedType("non-ion variants"))
        } else {
            let var = var.dyn_variant();
            let ion = dynvar_to_boxed_ion(var);

            let box_annot = std::iter::once(BOXED_ION_ANNOT);
            // TODO remove this double-encoding once encode/decode are upgraded
            let element = ion.try_into_element_encoded().expect("ion elt");
            let mut reader = ion_rs_old::ReaderBuilder::new().build(element)?;

            let element = reader.read_one_element()?;
            let elt_annot: Vec<String> = element
                .annotations()
                .into_iter()
                .filter_map(|s| s.text().map(|s| s.to_string()))
                .collect();
            let annot = box_annot.chain(elt_annot.iter().map(String::as_str));
            let element = element.with_annotations(annot);
            self.inner.writer.write_element(&element)?;
            Ok(())
        }
    }

    fn encode_json(&mut self, val: &JsonItem) -> IonEncodeResult {
        json::encode_json(self.inner.writer, val)
    }

    /// A graph in the shape the `$graph` reader takes: ids as symbols, labels sorted, `ends` as
    /// `(a -> b)` or `(a -- b)`, and no `payload` field when an element has none. Payloads are
    /// PartiQL-encoded, so `NULL` is `null` and `MISSING` is `$missing::null`.
    fn encode_graph(&mut self, val: &Graph) -> IonEncodeResult {
        match val {
            Graph::Simple(g) => self.write_graph(g),
            _ => Err(IonEncodeError::UnsupportedType("graph kind")),
        }
    }

    delegate! {
        to self.inner {
            fn encode_null(& mut self) -> IonEncodeResult;
            fn encode_bool(& mut self, val: & bool) -> IonEncodeResult;
            fn encode_int(& mut self, val: & i64) -> IonEncodeResult;
            fn encode_real(& mut self, val: & OrderedFloat<f64>) -> IonEncodeResult;
            fn encode_decimal(& mut self, val: & Decimal) -> IonEncodeResult;
            fn encode_string(& mut self, val: & str) -> IonEncodeResult;
            fn encode_blob(& mut self, val: & [u8]) -> IonEncodeResult;
        }
    }
}

//! Conversion of VM register rows into owned `partiql_value::Value`, and thin
//! adapter over the canonical `partiql-extension-ion` encoder for the ion
//! render path. `value_to_element` is a delegation — spec-complete
//! PartiQL-encoded-Ion (bag / missing / date / time / timestamp annotations)
//! lives in the extension, not here.

use partiql_extension_ion::encode::{IonEncoderBuilder, IonEncoderConfig};
use partiql_extension_ion::Encoding;
use partiql_value::{Tuple, Value};

use crate::session::json_text::value_text;

/// A `partiql_value::Value` that has no PartiQL-encoded-Ion representation.
#[derive(Debug)]
pub(crate) struct RowConvertError(pub(super) String);

impl std::fmt::Display for RowConvertError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cannot encode value as Ion: {}", self.0)
    }
}

impl std::error::Error for RowConvertError {}

/// Convert an owned PartiQL value into a PartiQL-encoded-Ion `Element` by
/// running it through the canonical extension encoder into an
/// `ElementStreamWriter`, then popping the single top-level element out.
pub(super) fn value_to_element(value: &Value) -> Result<ion_rs::element::Element, RowConvertError> {
    let mut out: Vec<ion_rs::element::Element> = Vec::with_capacity(1);
    {
        let mut writer = ion_rs::element::element_stream_writer::ElementStreamWriter::new(&mut out);
        let mut encoder = IonEncoderBuilder::new(
            IonEncoderConfig::default().with_mode(Encoding::PartiqlEncodedAsIon),
        )
        .build(&mut writer)
        .map_err(|e| RowConvertError(format!("build encoder: {e:?}")))?;
        encoder
            .write_value(value)
            .map_err(|e| RowConvertError(format!("encode value: {e:?}")))?;
    }
    out.pop()
        .ok_or_else(|| RowConvertError("encoder produced no element".to_string()))
}

/// The bytes that copying one value counts, besides its text and binary data.
pub(super) const VALUE_BYTES: usize = 64;

/// How many bytes a conversion may still copy. `None` sets no limit.
type Room = Option<usize>;

/// Takes `bytes` of `room` before they are copied.
fn take(room: &mut Room, bytes: usize) -> Result<(), RowConvertError> {
    if let Some(left) = room {
        *left = left
            .checked_sub(bytes)
            .ok_or_else(|| RowConvertError(TOO_LARGE.to_string()))?;
    }
    Ok(())
}

/// The text of the error for a row that does not fit its limit.
pub(super) const TOO_LARGE: &str = "the row is larger than its limit";

/// Convert one VM register row into an owned `Value`. Errors are propagated
/// rather than fabricated (no `"?"` field names, no silent `continue`, no
/// `unwrap`s over reader state).
pub(super) fn row_to_value(
    row: &partiql_vm::value::RegisterReader<'_>,
    shape: &partiql_vm::value::Shape,
) -> Result<Value, RowConvertError> {
    row_to_value_within(row, shape, &mut None)
}

pub(super) fn row_to_value_within(
    row: &partiql_vm::value::RegisterReader<'_>,
    shape: &partiql_vm::value::Shape,
    room: &mut Room,
) -> Result<Value, RowConvertError> {
    use partiql_vm::value::RowShape;

    match shape.row_shape() {
        RowShape::Struct(fields) => {
            let mut tuple = Tuple::new();
            for (name, value) in row.attributes(fields) {
                let reg_idx = match value {
                    RowShape::Register(idx, _) => *idx,
                    RowShape::Struct(_) => {
                        return Err(RowConvertError(format!(
                            "nested struct row-shape not supported for field {name:?}"
                        )));
                    }
                };
                let mut view = row
                    .get_value_view(reg_idx)
                    .ok_or_else(|| RowConvertError(format!("register {reg_idx} unreadable")))?;
                tuple.insert(name, value_view_to_value(&mut view, room)?);
            }
            Ok(Value::Tuple(Box::new(tuple)))
        }
        RowShape::Register(idx, _) => {
            let mut view = row
                .get_value_view(*idx)
                .ok_or_else(|| RowConvertError(format!("register {idx} unreadable")))?;
            value_view_to_value(&mut view, room)
        }
    }
}

/// The `columns` columns named `c0`, `c1`, ... of one VM row. The VM gives no register for a
/// MISSING column, so a column the row does not have is MISSING. A row that would copy more than
/// `room` bytes is an error with the text [`TOO_LARGE`], before the copy. Also returns the bytes
/// that it did copy.
pub(super) fn row_to_columns(
    row: &partiql_vm::value::RegisterReader<'_>,
    shape: &partiql_vm::value::Shape,
    columns: usize,
    room: usize,
) -> Result<(Vec<Value>, usize), RowConvertError> {
    let mut left = Some(room);
    let Value::Tuple(tuple) = row_to_value_within(row, shape, &mut left)? else {
        return Err(RowConvertError("the row has no columns".to_string()));
    };
    let mut values = vec![Value::Missing; columns];
    for (name, value) in tuple.into_pairs() {
        let position = name.strip_prefix('c').and_then(|i| i.parse::<usize>().ok());
        *position
            .and_then(|i| values.get_mut(i))
            .ok_or_else(|| RowConvertError("the row has an unknown column".to_string()))? = value;
    }
    Ok((values, room - left.unwrap_or(room)))
}

/// Convert the value `view` is on into an owned `Value`.
pub(crate) fn view_to_value(
    view: &mut partiql_vm::value::ValueView<'_>,
) -> Result<Value, RowConvertError> {
    value_view_to_value(view, &mut None)
}

fn value_view_to_value(
    view: &mut partiql_vm::value::ValueView<'_>,
    room: &mut Room,
) -> Result<Value, RowConvertError> {
    use partiql_vm::value::ValueType;

    take(room, VALUE_BYTES)?;

    Ok(match view.get_type() {
        ValueType::Missing => Value::Missing,
        ValueType::Null => Value::Null,
        ValueType::Bool => Value::Boolean(view.get_bool().map_err(scalar_err)?),
        ValueType::Integer => Value::Integer(view.get_i64().map_err(scalar_err)?),
        ValueType::Decimal => Value::Decimal(Box::new(view.get_decimal().map_err(scalar_err)?)),
        ValueType::Float => Value::Real(view.get_f64().map_err(scalar_err)?.into()),
        ValueType::String => {
            let text = view.get_str().map_err(scalar_err)?;
            take(room, text.len())?;
            Value::String(Box::new(text.to_string()))
        }
        ValueType::Bytes => {
            let bytes = view.get_bytes().map_err(scalar_err)?;
            take(room, bytes.len())?;
            Value::Blob(Box::new(bytes.to_vec()))
        }
        ValueType::Tuple => Value::Tuple(Box::new(walk_struct(view, room)?)),
        ValueType::List => Value::List(Box::new(walk_sequence(view, room)?.into())),
        ValueType::Bag => Value::Bag(Box::new(walk_sequence(view, room)?.into())),
        ValueType::Date => {
            let date = view.get_date().map_err(scalar_err)?;
            Value::DateTime(Box::new(
                date_to_value(date).ok_or_else(|| out_of_range(&date))?,
            ))
        }
        ValueType::Time => Value::DateTime(Box::new(time_to_value(
            view.get_time().map_err(scalar_err)?,
        ))),
        ValueType::Timestamp => {
            let ts = view.get_timestamp().map_err(scalar_err)?;
            Value::DateTime(Box::new(
                timestamp_to_value(ts).ok_or_else(|| out_of_range(&ts))?,
            ))
        }
        ValueType::Interval => Value::from(view.get_interval().map_err(scalar_err)?),
        ValueType::Variant => {
            use partiql_extension_ion::boxed_ion::BoxedIonType;
            use partiql_value::boxed_variant::DynBoxedVariantTypeFactory;
            let (bytes, _type_name) = view.get_variant().map_err(scalar_err)?;
            let type_tag = BoxedIonType::default().to_dyn_type_tag();
            take(room, bytes.len())?;
            let variant = partiql_value::Variant::new(bytes.to_vec(), type_tag)
                .map_err(|e| RowConvertError(format!("Ion literal: {e}")))?;
            Value::from(variant)
        }
        ValueType::Json => {
            let json = view.get_json().map_err(scalar_err)?;
            take(room, json.view().as_bytes().len())?;
            Value::from(json)
        }
        ValueType::Graph => {
            let graph = view.get_graph().map_err(scalar_err)?;
            let graph = graph.as_value().ok_or_else(|| {
                RowConvertError("a graph from an external store cannot be shown yet".into())
            })?;
            if room.is_some() {
                // `to_simple` copies every payload at once, so count them one at a time first
                graph.visit_payloads(|_, payload| match payload {
                    None => take(room, VALUE_BYTES),
                    Some(view) => value_view_to_value(view, room).map(drop),
                })?;
            }
            let graph = graph.to_simple().map_err(scalar_err)?;
            Value::from(partiql_value::Graph::Simple(std::rc::Rc::new(graph)))
        }
        _ => {
            return Err(RowConvertError(
                "a value of a type pqlite cannot show yet".to_string(),
            ))
        }
    })
}

/// A VM datetime as `partiql_value` has it, if it can: the `time` crate it is built on holds
/// the years -9999 to 9999.
pub(crate) fn date_to_value(date: partiql_vm::value::Date) -> Option<partiql_value::DateTime> {
    let (year, month, day) = date.ymd();
    let month = std::num::NonZeroU8::new(month)?;
    (-9999..=9999)
        .contains(&year)
        .then(|| partiql_value::DateTime::from_ymd(year, month, day))
}

pub(crate) fn time_to_value(time: partiql_vm::value::Time) -> partiql_value::DateTime {
    let (hour, minute, second, micros) = time.hms_micro();
    let (tz_hours, tz_minutes) = match time.offset().get() {
        Some(m) => (Some((m / 60) as i8), Some((m % 60) as i8)),
        None => (None, None),
    };
    partiql_value::DateTime::from_hms_nano_tz(
        hour,
        minute,
        second,
        micros * 1_000,
        tz_hours,
        tz_minutes,
    )
}

pub(crate) fn timestamp_to_value(
    ts: partiql_vm::value::Timestamp,
) -> Option<partiql_value::DateTime> {
    let (date, time) = ts.local();
    let (year, month, day) = date.ymd();
    let (hour, minute, second, micros) = time.hms_micro();
    let month = std::num::NonZeroU8::new(month)?;
    (-9999..=9999).contains(&year).then(|| {
        partiql_value::DateTime::from_ymdhms_nano_offset_minutes(
            year,
            month,
            day,
            hour,
            minute,
            second,
            micros * 1_000,
            ts.offset().get().map(i32::from),
        )
    })
}

/// A datetime past the years -9999 to 9999 that output (through `partiql_value`) holds: Ion,
/// SQL and the `time` crate stop there, though the VM's values go further.
fn out_of_range(value: &dyn std::fmt::Debug) -> RowConvertError {
    RowConvertError(format!("datetime out of range for output: {value:?}"))
}

fn scalar_err<E: std::fmt::Debug>(e: E) -> RowConvertError {
    RowConvertError(format!("scalar read: {e:?}"))
}

fn walk_err<E: std::fmt::Debug>(op: &'static str) -> impl FnOnce(E) -> RowConvertError {
    move |e| RowConvertError(format!("{op}: {e:?}"))
}

/// `ValueView::step_in` returns `IllegalState("cannot step into empty X")` for
/// an empty container rather than an Ok+empty walk. That is a legitimate case
/// for us — an empty bag is a valid result. Distinguish it from real errors
/// on the message so we can yield an empty sequence instead of propagating.
fn is_empty_container_error(e: &partiql_vm::EngineError) -> bool {
    matches!(e, partiql_vm::EngineError::IllegalState(msg)
        if msg.starts_with("cannot step into empty"))
}

/// Drive a `step_in` / `loop { advance }` / `step_out` walk over a container,
/// yielding each child's decoded `Value`. Shared by `List` and `Bag`. Struct
/// walks differ (they also read a field name per iteration), so they have
/// their own helper.
fn walk_sequence(
    view: &mut partiql_vm::value::ValueView<'_>,
    room: &mut Room,
) -> Result<Vec<Value>, RowConvertError> {
    if let Err(e) = view.step_in() {
        if is_empty_container_error(&e) {
            return Ok(Vec::new());
        }
        return Err(walk_err("step_in")(e));
    }
    let mut items = Vec::new();
    loop {
        items.push(value_view_to_value(view, room)?);
        if !view.advance().map_err(walk_err("advance"))? {
            break;
        }
    }
    view.step_out().map_err(walk_err("step_out"))?;
    Ok(items)
}

fn walk_struct(
    view: &mut partiql_vm::value::ValueView<'_>,
    room: &mut Room,
) -> Result<Tuple, RowConvertError> {
    if let Err(e) = view.step_in() {
        if is_empty_container_error(&e) {
            return Ok(Tuple::new());
        }
        return Err(walk_err("step_in")(e));
    }
    let mut tuple = Tuple::new();
    loop {
        let name = view.get_field_name().map_err(walk_err("get_field_name"))?;
        take(room, name.len())?;
        let name = name.to_string();
        let value = value_view_to_value(view, room)?;
        tuple.insert(&name, value);
        if !view.advance().map_err(walk_err("advance"))? {
            break;
        }
    }
    view.step_out().map_err(walk_err("step_out"))?;
    Ok(tuple)
}

/// A property of a graph element as text: its name, and its value or why it has none here.
pub(crate) type PropertyText = (String, String);

/// The first `most` properties of an element with the payload `view`, and whether it has more.
/// A string is its own text and any other value the text a query prints for it. A name or value
/// longer than `longest` bytes is cut, so the work does not depend on how large the payload is.
pub(crate) fn property_texts(
    view: &mut partiql_vm::value::ValueView<'_>,
    most: usize,
    longest: usize,
) -> (Vec<PropertyText>, bool) {
    let mut texts = Vec::new();
    if view.get_type() != partiql_vm::value::ValueType::Tuple || view.step_in().is_err() {
        return (texts, false);
    }
    loop {
        if texts.len() == most {
            return (texts, true);
        }
        let Ok(name) = view.get_field_name() else {
            return (texts, false);
        };
        let name = cut(name, longest);
        let value = match view.get_str() {
            Ok(text) => cut(text, longest),
            // The text of a value is shorter than what converting it counts, but for escapes
            Err(_) => value_view_to_value(view, &mut Some(longest.saturating_mul(16)))
                .and_then(|value| value_text(&value))
                .map_or_else(|_| "(too large to show)".to_string(), |t| cut(&t, longest)),
        };
        texts.push((name, value));
        if !view.advance().unwrap_or(false) {
            return (texts, false);
        }
    }
}

/// `text`, or its start and an ellipsis if it is longer than `longest` bytes.
pub(crate) fn cut(text: &str, longest: usize) -> String {
    if text.len() <= longest {
        return text.to_string();
    }
    let end = (0..=longest).rev().find(|&i| text.is_char_boundary(i));
    format!("{}…", &text[..end.unwrap_or(0)])
}

#[cfg(test)]
mod tests {
    use super::*;
    use partiql_value::DateTime;
    use std::num::NonZeroU8;

    /// Locks in the encoder adapter's DateTime handling. This is NOT
    /// end-to-end coverage — engine `ValueType` has no `DateTime` variant,
    /// so VM rows currently cannot produce `Value::DateTime`. Test guards
    /// regression the day the engine adds `DateTime` support.
    #[test]
    fn datetime_encodes_as_ion_timestamp() {
        let dt = DateTime::from_ymdhms_nano_offset_minutes(
            2020,
            NonZeroU8::new(3).unwrap(),
            14,
            12,
            30,
            45,
            0,
            Some(0),
        );
        let value = Value::DateTime(Box::new(dt));
        let element = value_to_element(&value).expect("DateTime must encode via canonical encoder");
        assert_eq!(element.ion_type(), ion_rs::IonType::Timestamp);
    }
}

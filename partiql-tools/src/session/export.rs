//! The rows of a query as JSON Lines and as CSV, for other programs. Unlike Ion, neither has all of
//! PartiQL's types: a decimal is a JSON number, a bag an array, and a datetime or an interval a
//! string.

use std::fmt::Write as _;
use std::io::{self, BufWriter, Write};

use csv::Terminator;
use partiql_value::{DateTime, Value};
use partiql_vm::value::{FieldName, RowShape, Shape};

use crate::session::engine_error::engine_error;
use crate::session::exec::CountingRows;
use crate::session::json_text::{json_text, write_string};
use crate::session::value::{row_to_value, RowConvertError};

type Error = Box<dyn std::error::Error>;

/// Passes each row to `write`. The rows before an error are written.
fn each_row(
    rows: &mut CountingRows<'_>,
    shape: &Shape,
    mut write: impl FnMut(Value) -> Result<(), Error>,
) -> Result<(), Error> {
    while let Some(row) = rows.next() {
        let row = row.map_err(|e| format!("Execution error: {}", engine_error(&e)))?;
        write(row_to_value(&row, shape).map_err(|e| format!("Execution error: {e}"))?)?;
    }
    Ok(())
}

/// Writes one JSON text per row and line (JSON Lines). `read()` reads rows that are tuples back.
pub fn render_query_json(
    rows: &mut CountingRows<'_>,
    shape: &Shape,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let mut out = BufWriter::new(out);
    let mut line = String::new();
    let result = each_row(rows, shape, |row| {
        line.clear();
        write_json(&mut line, &row).map_err(not_written)?;
        line.push('\n');
        Ok(out.write_all(line.as_bytes())?)
    });
    out.flush()?;
    result
}

/// The text of `e` without its "as Ion", which this is not.
fn not_written(e: RowConvertError) -> String {
    format!("Execution error: {}", e.0)
}

/// The error of the output that `e` is about, for a caller that looks for a closed pipe.
fn io_error(e: csv::Error) -> io::Error {
    match e.into_kind() {
        csv::ErrorKind::Io(e) => e,
        kind => io::Error::other(format!("{kind:?}")),
    }
}

/// Writes a header and one line per row. The columns are those of the SELECT list, or else those of
/// the first row, as later rows are not known yet: one with another column is an error.
pub fn render_query_csv(
    rows: &mut CountingRows<'_>,
    shape: &Shape,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let mut out = csv::WriterBuilder::new()
        .terminator(Terminator::Any(b'\n'))
        .from_writer(out);
    let mut columns: Option<Vec<String>> = match shape.row_shape() {
        RowShape::Struct(fields) => fields
            .iter()
            .map(|field| match &field.name {
                FieldName::Static(name) => Some(name.to_string()),
                FieldName::Register(_) => None,
            })
            .collect(),
        RowShape::Register(..) => None,
    };
    if let Some(columns) = &columns {
        out.write_record(columns).map_err(io_error)?;
    }
    let mut n = 0u64;
    let mut record: Vec<String> = vec![];
    let result = each_row(rows, shape, |row| {
        n += 1;
        let pairs: Vec<(String, Value)> = match row {
            Value::Tuple(tuple) => tuple.into_pairs().collect(),
            value => vec![("_1".to_string(), value)],
        };
        let columns = match &mut columns {
            Some(columns) => columns,
            None => {
                let names: Vec<String> = pairs.iter().map(|(name, _)| name.clone()).collect();
                if names.is_empty() {
                    return Err(format!("row {n} has no columns to write as CSV").into());
                }
                out.write_record(&names).map_err(io_error)?;
                columns.insert(names)
            }
        };
        record.clear();
        record.resize(columns.len(), String::new());
        // Two columns may have one name. The first of them not filled yet takes the value
        let mut filled = vec![false; columns.len()];
        for (i, (name, value)) in pairs.iter().enumerate() {
            let free = |c: usize| !filled[c] && columns[c] == *name;
            let column = Some(i)
                .filter(|&i| i < columns.len() && free(i))
                .or_else(|| (0..columns.len()).find(|&c| free(c)))
                .ok_or_else(|| {
                    format!(
                        "Execution error: row {n} has a column '{name}', and the header, which is \
                         written, does not. Name the columns in the SELECT list, or use --format json"
                    )
                })?;
            filled[column] = true;
            record[column] = csv_field(value).map_err(not_written)?;
        }
        Ok(out.write_record(&record).map_err(io_error)?)
    });
    out.flush()?;
    result
}

/// `value` as a CSV field. NULL is empty, a string is as it is, even one that a spreadsheet takes for
/// a formula, and a tuple or a list is JSON text.
fn csv_field(value: &Value) -> Result<String, RowConvertError> {
    let mut out = String::new();
    match value {
        Value::Null | Value::Missing => {}
        Value::String(text) => out.push_str(text),
        Value::DateTime(t) => out = datetime_text(t)?,
        Value::Interval(i) => out = i.to_string(),
        value => write_json(&mut out, value)?,
    }
    Ok(out)
}

fn no_json<T>(what: &str) -> Result<T, RowConvertError> {
    Err(RowConvertError(format!("JSON and CSV cannot hold {what}")))
}

/// `value` as JSON text.
fn write_json(out: &mut String, value: &Value) -> Result<(), RowConvertError> {
    match value {
        // MISSING is only here as a row or an element of a list: a tuple has no such field
        Value::Null | Value::Missing => out.push_str("null"),
        Value::Boolean(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Integer(i) => {
            let _ = write!(out, "{i}");
        }
        Value::Decimal(d) => {
            let _ = write!(out, "{d}");
        }
        Value::Real(f) if f.is_finite() => {
            let _ = write!(out, "{:?}", f.0);
        }
        Value::Real(f) => return no_json(&format!("the number {}", f.0)),
        Value::String(text) => write_string(out, text),
        Value::DateTime(t) => write_string(out, &datetime_text(t)?),
        Value::Interval(i) => write_string(out, &i.to_string()),
        Value::List(list) => write_array(out, list.iter())?,
        Value::Bag(bag) => write_array(out, bag.iter())?,
        Value::Tuple(tuple) => {
            out.push('{');
            for (i, (name, value)) in tuple.pairs().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_string(out, name);
                out.push(':');
                write_json(out, value)?;
            }
            out.push('}');
        }
        Value::Json(item) => out.push_str(&json_text(item.view())?),
        Value::Blob(_) => return no_json("binary data; use --format ion"),
        Value::Graph(_) => return no_json("a graph; use --format ion"),
        Value::Variant(_) => return no_json("an Ion literal; use --format ion"),
        _ => return no_json("a value of this type; use --format ion"),
    }
    Ok(())
}

fn write_array<'a>(
    out: &mut String,
    values: impl Iterator<Item = &'a Value>,
) -> Result<(), RowConvertError> {
    out.push('[');
    for (i, value) in values.enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_json(out, value)?;
    }
    out.push(']');
    Ok(())
}

/// A datetime in the form of ISO 8601 and RFC 3339: `2024-01-02`, `03:04:05.5`,
/// `2024-01-02T03:04:05+01:00`.
fn datetime_text(t: &DateTime) -> Result<String, RowConvertError> {
    let date = |y: i32, m: u8, d: u8| {
        let sign = if y < 0 { "-" } else { "" };
        format!("{sign}{:04}-{m:02}-{d:02}", y.unsigned_abs())
    };
    let time = |(h, m, s, nanos): (u8, u8, u8, u32)| {
        let mut text = format!("{h:02}:{m:02}:{s:02}");
        if nanos > 0 {
            let _ = write!(text, ".{nanos:09}");
            text.truncate(text.trim_end_matches('0').len());
        }
        text
    };
    let offset = |minutes: i16| {
        let sign = if minutes < 0 { '-' } else { '+' };
        let minutes = minutes.unsigned_abs();
        format!("{sign}{:02}:{:02}", minutes / 60, minutes % 60)
    };
    Ok(match t {
        DateTime::Date(d) => date(d.year(), d.month().into(), d.day()),
        DateTime::Time(t) => time(t.as_hms_nano()),
        DateTime::TimeWithTz(t, tz) => time(t.as_hms_nano()) + &offset(tz.whole_minutes()),
        DateTime::Timestamp(t) => format!(
            "{}T{}",
            date(t.year(), t.month().into(), t.day()),
            time(t.as_hms_nano())
        ),
        DateTime::TimestampWithTz(t) => format!(
            "{}T{}{}",
            date(t.year(), t.month().into(), t.day()),
            time(t.to_hms_nano()),
            offset(t.offset().whole_minutes())
        ),
        _ => return no_json("a datetime of this type; use --format ion"),
    })
}

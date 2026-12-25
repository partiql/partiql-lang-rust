//! pqlite's text form of a value of type JSON (EXPERIMENTAL): PartiQL that reads back as the same
//! item where 1.9.0 PartiQL can build it, as PLK's CLI prints it
//! (`partiql-cli/src/main/kotlin/org/partiql/cli/io/DatumWriterTextPretty.kt:179-275`).
//!
//! - An item that holds no datetime prints as `JSON('<text>')`. The text has `", "` and `": "`
//!   separators, a DECIMAL in plain form, and a DOUBLE PRECISION always with an exponent, so it
//!   reads back as the same kind. Each `'` in the text is doubled. SQL:2023 leaves the text of a
//!   serialized item to the implementation (UV097); this is PLK's, so outputs compare.
//! - A datetime scalar prints as `JSON_QUERY(JSON('{}'), 'lax $d' PASSING DATE '2024-01-01' AS d)`.
//!   PLK prints `JSON_SCALAR(...)`, which 1.9.0 can't read back (PLK #2071). A time with digits
//!   past microseconds prints in its Ion form, as below: the VM keeps a `PASSING` datetime to
//!   the microsecond, and the item keeps nanoseconds, as PLK's does.
//! - An array or object that holds a datetime has no query form in 1.9.0, since the
//!   constructors PLK prints don't exist yet (PLK #2071). It prints in its `$json` Ion form
//!   between backticks, as PartiQL marks Ion: `` `$json::{d:$date::{year:2024,month:1,day:1}}` ``,
//!   with each backtick in it written `\x60`, so it can't end the literal. pqlite's Ion input
//!   (`read()` and the other table functions) reads that form back. Run as a query, it is an Ion
//!   literal, not a value of type JSON.
//!
//! The writers keep their own stacks, so an item 255 levels deep costs no call stack.

use std::fmt::Write;

use ion_rs::element::writer::TextKind;

use partiql_json_item::{
    Elements, JsonDate, JsonDecimal, JsonItem, JsonKind, JsonScalar, JsonTime, JsonView, Members,
};
use partiql_value::Value;

use crate::session::ion_output::escape_control_chars_in_strings;
use crate::session::value::{value_to_element, RowConvertError};

/// `value` in pqlite's text output: its debug form, except that each value of type JSON in it,
/// at any depth, prints in the form [`json_text_form`] gives. Lists, bags and tuples print as
/// their debug form does.
pub(crate) fn value_text(value: &Value) -> Result<String, RowConvertError> {
    let mut out = String::new();
    write_value_text(&mut out, value)?;
    Ok(out)
}

fn write_value_text(out: &mut String, value: &Value) -> Result<(), RowConvertError> {
    // Writing to a `String` never fails
    match value {
        Value::Json(item) => out.push_str(&json_text_form(item)?),
        Value::List(list) => {
            out.push('[');
            for (i, v) in list.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_value_text(out, v)?;
            }
            out.push(']');
        }
        Value::Bag(bag) => {
            out.push_str("<<");
            for (i, v) in bag.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_value_text(out, v)?;
            }
            out.push_str(">>");
        }
        Value::Tuple(tuple) => {
            out.push('{');
            let mut pairs = tuple.pairs().peekable();
            while let Some((k, v)) = pairs.next() {
                let _ = write!(out, " '{k}': ");
                write_value_text(out, v)?;
                out.push_str(if pairs.peek().is_some() { "," } else { " " });
            }
            out.push('}');
        }
        v => {
            let _ = write!(out, "{v:?}");
        }
    }
    Ok(())
}

/// The text form of `item`, as the module docs describe it.
pub(crate) fn json_text_form(item: &JsonItem) -> Result<String, RowConvertError> {
    let view = item.view();
    if !holds_datetime(view) {
        let text = json_text(view)?;
        return Ok(format!("JSON('{}')", text.replace('\'', "''")));
    }
    if let Some(literal) = view
        .scalar()
        .filter(|s| !below_microseconds(*s))
        .and_then(datetime_literal)
    {
        return Ok(format!(
            "JSON_QUERY(JSON('{{}}'), 'lax $d' PASSING {literal} AS d)"
        ));
    }
    // TODO: print `JSON_ARRAY` and `JSON_OBJECT` once PLR has them (PLK #2071), so this form
    // also reads back as a query, not only through `read()` and friends
    let element = value_to_element(&Value::from(item.clone()))?;
    let ion = element
        .to_text(TextKind::Compact)
        .map_err(|e| RowConvertError(format!("write a value of type JSON as Ion: {e}")))?;
    Ok(format!(
        "`{}`",
        escape_backticks(&escape_control_chars_in_strings(&ion))
    ))
}

/// Ion text with each backtick written as `\x60`, so the text can't end the backtick literal
/// it is printed in. In Ion text a backtick can only be in a quoted string or symbol, where Ion
/// reads `\x60` as the backtick.
fn escape_backticks(ion: &str) -> String {
    ion.replace('`', "\\x60")
}

/// Whether `item` holds a datetime scalar at any depth.
fn holds_datetime(item: JsonView<'_>) -> bool {
    let mut stack = vec![item];
    while let Some(v) = stack.pop() {
        match v.kind() {
            JsonKind::Array => stack.extend(v.elements()),
            JsonKind::Object => stack.extend(v.members().map(|(_, m)| m)),
            _ => {
                if v.scalar().is_some_and(is_datetime) {
                    return true;
                }
            }
        }
    }
    false
}

/// An open array or object, and whether nothing of it has been written yet.
enum Frame<'a> {
    Array(Elements<'a>, bool),
    Object(Members<'a>, bool),
}

/// The JSON text of an item that holds no datetime, as PLK's CLI writes it (`appendJsonText`).
pub(super) fn json_text(item: JsonView<'_>) -> Result<String, RowConvertError> {
    let mut out = String::new();
    let mut stack: Vec<Frame<'_>> = Vec::new();
    let mut next = Some(item);
    loop {
        if let Some(v) = next.take() {
            match v.kind() {
                JsonKind::Array => {
                    out.push('[');
                    stack.push(Frame::Array(v.elements(), true));
                }
                JsonKind::Object => {
                    out.push('{');
                    stack.push(Frame::Object(v.members(), true));
                }
                JsonKind::Null => out.push_str("null"),
                // `Scalar`, and any kind a later release adds, which reads as no scalar
                _ => match v.scalar() {
                    Some(s) => write_scalar(&mut out, s)?,
                    None => {
                        return Err(RowConvertError(
                            "a value of type JSON of an unknown kind".to_string(),
                        ))
                    }
                },
            }
        }
        let Some(frame) = stack.last_mut() else {
            break;
        };
        next = match frame {
            Frame::Array(elements, first) => elements.next().inspect(|_| {
                if !std::mem::replace(first, false) {
                    out.push_str(", ");
                }
            }),
            Frame::Object(members, first) => members.next().map(|(k, m)| {
                if !std::mem::replace(first, false) {
                    out.push_str(", ");
                }
                write_string(&mut out, k);
                out.push_str(": ");
                m
            }),
        };
        if next.is_none() {
            out.push(match stack.pop() {
                Some(Frame::Object(..)) => '}',
                _ => ']',
            });
        }
    }
    Ok(out)
}

/// A scalar that is no datetime, as JSON text.
fn write_scalar(out: &mut String, s: JsonScalar<'_>) -> Result<(), RowConvertError> {
    match s {
        JsonScalar::String(v) => write_string(out, v),
        JsonScalar::Bool(v) => out.push_str(if v { "true" } else { "false" }),
        JsonScalar::Int(v) => out.push_str(&v.to_string()),
        JsonScalar::BigInt(v) => out.push_str(&v.to_string()),
        JsonScalar::Decimal(d) => write_decimal(out, d)?,
        JsonScalar::Double(v) => out.push_str(&double_text(v)),
        _ => {
            return Err(RowConvertError(
                "a JSON text with a datetime or a scalar of an unknown type".to_string(),
            ))
        }
    }
    Ok(())
}

/// A string as JSON text, as PLK's CLI escapes it (`appendJsonString`): `"`, `\`, and `\n`,
/// `\r` and `\t` by name, any other character below U+0020 as `\u00xx` in lowercase hex, and every
/// other character as it is.
pub(super) fn write_string(out: &mut String, v: &str) {
    out.push('"');
    for c in v.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c < ' ' => {
                // Writing to a `String` never fails
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// A DECIMAL in plain form, with every digit of its scale, as Java's `BigDecimal.toPlainString`:
/// `10.50`, `0.005`, `-0.0`. The declared precision isn't printed, as in PLK.
fn write_decimal(out: &mut String, d: JsonDecimal<'_>) -> Result<(), RowConvertError> {
    let (negative, digits, scale) = match d {
        JsonDecimal::Small {
            mantissa, scale, ..
        } => (mantissa < 0, mantissa.unsigned_abs().to_string(), scale),
        JsonDecimal::Exact {
            negative,
            digits,
            scale,
            ..
        } => (negative, digits.to_string(), scale),
        // A decimal form a later release adds
        _ => {
            return Err(RowConvertError(
                "a JSON text with a decimal of an unknown form".to_string(),
            ))
        }
    };
    if negative {
        out.push('-');
    }
    let scale = usize::from(scale);
    if scale == 0 {
        out.push_str(&digits);
    } else if digits.len() > scale {
        let (int, frac) = digits.split_at(digits.len() - scale);
        out.push_str(int);
        out.push('.');
        out.push_str(frac);
    } else {
        out.push_str("0.");
        out.extend(std::iter::repeat_n('0', scale - digits.len()));
        out.push_str(&digits);
    }
    Ok(())
}

/// A DOUBLE PRECISION as PLK's CLI writes it: Java's `Double.toString`, with `e0` added when it
/// has no exponent, so it reads back as DOUBLE PRECISION. Java writes plain digits from 10^-3 up
/// to 10^7, and `d.dddE±n` outside, both with at least one digit after the point: `1.5e0`,
/// `100.0e0`, `1.0E10`, `1.0E-4`. The digits are the fewest that read back, but at least two, as
/// Java's are since JDK 19.
fn double_text(v: f64) -> String {
    let magnitude = v.abs();
    if magnitude == 0.0 || (1e-3..1e7).contains(&magnitude) {
        let mut plain = format!("{v}");
        if !plain.contains('.') {
            plain.push_str(".0");
        }
        plain.push_str("e0");
        return plain;
    }
    let mut sci = format!("{v:e}");
    if !sci.split_once('e').is_some_and(|(m, _)| m.contains('.')) {
        // Java writes at least two digits, the two nearest the value: `1.0E10`, and `4.9E-324`
        // for the smallest subnormal, whose shortest form is `5e-324`
        sci = format!("{v:.1e}");
    }
    sci.replacen('e', "E", 1)
}

/// A datetime scalar as a PartiQL literal, or `None` for any other scalar. The fraction of a
/// second has its trailing zeros trimmed, and none is written for a whole second. An offset is
/// `+hh:mm` or `-hh:mm`.
fn datetime_literal(s: JsonScalar<'_>) -> Option<String> {
    Some(match s {
        JsonScalar::Date(d) => format!("DATE '{}'", date_text(d)),
        JsonScalar::Time(t) => format!("TIME '{}'", time_text(t)),
        JsonScalar::TimeTz(t, offset) => format!(
            "TIME WITH TIME ZONE '{}{}'",
            time_text(t),
            offset_text(offset)
        ),
        JsonScalar::Timestamp(d, t) => {
            format!("TIMESTAMP '{} {}'", date_text(d), time_text(t))
        }
        JsonScalar::TimestampTz(d, t, offset) => format!(
            "TIMESTAMP WITH TIME ZONE '{} {}{}'",
            date_text(d),
            time_text(t),
            offset_text(offset)
        ),
        _ => return None,
    })
}

/// Whether a scalar is a datetime.
fn is_datetime(s: JsonScalar<'_>) -> bool {
    matches!(
        s,
        JsonScalar::Date(_)
            | JsonScalar::Time(_)
            | JsonScalar::TimeTz(..)
            | JsonScalar::Timestamp(..)
            | JsonScalar::TimestampTz(..)
    )
}

/// Whether a datetime scalar has a fraction of a second finer than microseconds. An item keeps
/// nanoseconds, as PLK's does (`LocalTime`), but the VM keeps a `PASSING` datetime to the
/// microsecond, so the `JSON_QUERY` form would read back rounded. Such a scalar prints in its
/// Ion form, which reads back exactly.
fn below_microseconds(s: JsonScalar<'_>) -> bool {
    match s {
        JsonScalar::Time(t)
        | JsonScalar::TimeTz(t, _)
        | JsonScalar::Timestamp(_, t)
        | JsonScalar::TimestampTz(_, t, _) => t.nanosecond % 1_000 != 0,
        _ => false,
    }
}

fn date_text(d: JsonDate) -> String {
    format!("{:04}-{:02}-{:02}", d.year, d.month, d.day)
}

fn time_text(t: JsonTime) -> String {
    let mut text = format!("{:02}:{:02}:{:02}", t.hour, t.minute, t.second);
    if t.nanosecond > 0 {
        let fraction = format!("{:09}", t.nanosecond);
        text.push('.');
        text.push_str(fraction.trim_end_matches('0'));
    }
    text
}

fn offset_text(minutes: i16) -> String {
    let sign = if minutes < 0 { '-' } else { '+' };
    let m = minutes.unsigned_abs();
    format!("{sign}{:02}:{:02}", m / 60, m % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doubles_print_as_java_writes_them_with_an_exponent() {
        for (v, text) in [
            (1.5, "1.5e0"),
            (1e10, "1.0E10"),
            (100.0, "100.0e0"),
            (0.0, "0.0e0"),
            (-2.5, "-2.5e0"),
            (1e-3, "0.001e0"),
            (1e-4, "1.0E-4"),
            (9999999.0, "9999999.0e0"),
            (1e7, "1.0E7"),
            (-1.25e-7, "-1.25E-7"),
            (f64::MAX, "1.7976931348623157E308"),
            (5e-324, "4.9E-324"),
        ] {
            assert_eq!(double_text(v), text, "{v}");
        }
    }

    #[test]
    fn offsets_and_fractions() {
        assert_eq!(offset_text(-90), "-01:30");
        assert_eq!(offset_text(0), "+00:00");
        let t = JsonTime {
            hour: 1,
            minute: 2,
            second: 3,
            nanosecond: 120_000_000,
        };
        assert_eq!(time_text(t), "01:02:03.12");
    }
}

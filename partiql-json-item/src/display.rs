//! `Display`: the `$json` Ion form, as PLK's conformance runner writes it (`runner/util/DatumUtil.kt:177-221`).
//!
//! SQL/JSON null is an untyped `null`, a string is an Ion string, INT and BIGINT are Ion ints, a DECIMAL is an
//! Ion decimal (with a trailing `.` when its scale is 0), a DOUBLE is an Ion float, and a datetime is a `$date`,
//! `$time` or `$timestamp` struct whose `second` is a decimal and whose `offset` is in minutes, or `null` without
//! a time zone. Keys are quoted symbols.

use std::fmt::{self, Display, Formatter, Write};

use crate::scalar::{read_scalar, JsonDate, JsonDecimal, JsonScalar, JsonTime};
use crate::tape::{TAG_NULL, TAG_OBJECT};
use crate::view::JsonView;
use crate::walk::{Token, Walker};

impl Display for JsonView<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("$json::")?;
        // For each open container: whether it is an object, and whether a part has been written.
        let mut open: Vec<(bool, bool)> = Vec::new();
        for token in Walker::new(self.as_bytes()) {
            let key = match token {
                Token::Begin { key, .. } | Token::Scalar { key, .. } => key,
                Token::End => {
                    let (is_object, _) = open.pop().unwrap_or((false, false));
                    f.write_char(if is_object { '}' } else { ']' })?;
                    continue;
                }
            };
            if let Some((_, written)) = open.last_mut() {
                if *written {
                    f.write_str(", ")?;
                }
                *written = true;
            }
            if let Some(k) = key {
                write_quoted(f, &String::from_utf8_lossy(k), '\'')?;
                f.write_str(": ")?;
            }
            match token {
                Token::Begin { tag, .. } => {
                    let is_object = tag == TAG_OBJECT;
                    f.write_char(if is_object { '{' } else { '[' })?;
                    open.push((is_object, false));
                }
                Token::Scalar { node, .. } if node.first() == Some(&TAG_NULL) => {
                    f.write_str("null")?
                }
                Token::Scalar { node, .. } => match read_scalar(node) {
                    Some(s) => write_scalar(f, &s)?,
                    // Only bytes that were never validated get here.
                    None => f.write_str("null")?,
                },
                Token::End => {}
            }
        }
        Ok(())
    }
}

fn write_scalar(f: &mut Formatter<'_>, s: &JsonScalar<'_>) -> fmt::Result {
    match s {
        JsonScalar::String(v) => write_quoted(f, v, '"'),
        JsonScalar::Bool(v) => write!(f, "{v}"),
        JsonScalar::Int(v) => write!(f, "{v}"),
        JsonScalar::BigInt(v) => write!(f, "{v}"),
        JsonScalar::Decimal(JsonDecimal::Small {
            mantissa, scale, ..
        }) => write_decimal(
            f,
            *mantissa < 0,
            &mantissa.unsigned_abs().to_string(),
            *scale,
        ),
        JsonScalar::Decimal(JsonDecimal::Exact {
            negative,
            digits,
            scale,
            ..
        }) => write_decimal(f, *negative, digits, *scale),
        // `{:e}` gives the shortest digits that read back, with an exponent, which makes an Ion float.
        JsonScalar::Double(v) => write!(f, "{v:e}"),
        JsonScalar::Date(d) => {
            f.write_str("$date::{")?;
            write_date(f, d)?;
            f.write_char('}')
        }
        JsonScalar::Time(t) => write_time(f, None, t, None),
        JsonScalar::TimeTz(t, o) => write_time(f, None, t, Some(*o)),
        JsonScalar::Timestamp(d, t) => write_time(f, Some(d), t, None),
        JsonScalar::TimestampTz(d, t, o) => write_time(f, Some(d), t, Some(*o)),
    }
}

fn write_date(f: &mut Formatter<'_>, d: &JsonDate) -> fmt::Result {
    write!(f, "year: {}, month: {}, day: {}", d.year, d.month, d.day)
}

fn write_time(
    f: &mut Formatter<'_>,
    date: Option<&JsonDate>,
    t: &JsonTime,
    offset: Option<i16>,
) -> fmt::Result {
    match date {
        Some(d) => {
            f.write_str("$timestamp::{")?;
            write_date(f, d)?;
            f.write_str(", ")?;
        }
        None => f.write_str("$time::{")?,
    }
    write!(
        f,
        "hour: {}, minute: {}, second: {}.",
        t.hour, t.minute, t.second
    )?;
    if t.nanosecond > 0 {
        let nanos = format!("{:09}", t.nanosecond);
        f.write_str(nanos.trim_end_matches('0'))?;
    }
    match offset {
        Some(o) => write!(f, ", offset: {o}}}"),
        None => f.write_str(", offset: null}"),
    }
}

/// An Ion decimal for the unscaled `digits` and `scale`, written with a point so that it reads back with the
/// same scale: `10.5`, `0.05`, and `5.` for scale 0.
fn write_decimal(f: &mut Formatter<'_>, negative: bool, digits: &str, scale: u16) -> fmt::Result {
    if negative {
        f.write_char('-')?;
    }
    let scale = usize::from(scale);
    if scale == 0 {
        f.write_str(digits)?;
        return f.write_char('.');
    }
    if digits.len() > scale {
        let (int, frac) = digits.split_at(digits.len() - scale);
        return write!(f, "{int}.{frac}");
    }
    f.write_str("0.")?;
    for _ in digits.len()..scale {
        f.write_char('0')?;
    }
    f.write_str(digits)
}

/// An Ion string (`"`) or quoted symbol (`'`), with escapes.
fn write_quoted(f: &mut Formatter<'_>, s: &str, quote: char) -> fmt::Result {
    f.write_char(quote)?;
    for c in s.chars() {
        match c {
            '\\' => f.write_str("\\\\")?,
            '\n' => f.write_str("\\n")?,
            '\r' => f.write_str("\\r")?,
            '\t' => f.write_str("\\t")?,
            c if c == quote => {
                f.write_char('\\')?;
                f.write_char(c)?;
            }
            c if c.is_control() => write!(f, "\\u{:04x}", c as u32)?,
            c => f.write_char(c)?,
        }
    }
    f.write_char(quote)
}

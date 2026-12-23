#![allow(dead_code)]

use std::fmt::Write;

use partiql_json::{JsonError, JsonErrorCode};
use partiql_json_item::JsonItem;
use partiql_json_item::{JsonDecimal, JsonKind, JsonScalar, JsonView};
use serde_json::{Map, Value};

pub mod eval;
pub mod members;
pub mod mutate;

/// Renders an item as PLK's `JsonTextParserTest.render` does, with each scalar's PartiQL type. A DOUBLE shows
/// Java's `Double.toString` when `java_doubles` is set, else its bits, as the golden file does.
pub fn render(v: JsonView<'_>, java_doubles: bool) -> String {
    let mut out = String::new();
    render_into(v, java_doubles, &mut out);
    out
}

fn render_into(v: JsonView<'_>, java_doubles: bool, out: &mut String) {
    match v.kind() {
        JsonKind::Null => out.push_str("null"),
        JsonKind::Array => {
            out.push('[');
            for (i, e) in v.elements().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                render_into(e, java_doubles, out);
            }
            out.push(']');
        }
        JsonKind::Object => {
            out.push('{');
            for (i, (k, e)) in v.members().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(k);
                out.push(':');
                render_into(e, java_doubles, out);
            }
            out.push('}');
        }
        _ => match v.scalar().expect("a scalar") {
            JsonScalar::String(s) => write!(out, "STRING({s})").unwrap(),
            JsonScalar::Bool(b) => write!(out, "BOOL({b})").unwrap(),
            JsonScalar::Int(i) => write!(out, "INTEGER({i})").unwrap(),
            JsonScalar::BigInt(i) => write!(out, "BIGINT({i})").unwrap(),
            JsonScalar::Decimal(d) => write!(
                out,
                "DECIMAL({},{})({})",
                d.precision(),
                d.scale(),
                plain_decimal(&d)
            )
            .unwrap(),
            JsonScalar::Double(d) if java_doubles => {
                write!(out, "DOUBLE({})", java_double(d)).unwrap()
            }
            JsonScalar::Double(d) => write!(out, "DOUBLE(0x{:016x})", d.to_bits()).unwrap(),
            other => write!(out, "OTHER({other:?})").unwrap(),
        },
    }
}

/// `BigDecimal.toPlainString`.
pub fn plain_decimal(d: &JsonDecimal<'_>) -> String {
    let (neg, digits, scale) = match d {
        JsonDecimal::Small {
            mantissa, scale, ..
        } => (*mantissa < 0, mantissa.unsigned_abs().to_string(), *scale),
        JsonDecimal::Exact {
            negative,
            digits,
            scale,
            ..
        } => (*negative, digits.to_string(), *scale),
        _ => unreachable!("a new decimal form"),
    };
    let scale = scale as usize;
    let mut s = String::new();
    if neg {
        s.push('-');
    }
    if scale == 0 {
        s.push_str(&digits);
    } else if digits.len() > scale {
        let (a, b) = digits.split_at(digits.len() - scale);
        write!(s, "{a}.{b}").unwrap();
    } else {
        write!(s, "0.{}{digits}", "0".repeat(scale - digits.len())).unwrap();
    }
    s
}

/// Java's `Double.toString`, for the values in PLK's tests: plain from 10^-3 to 10^7, else with an exponent.
pub fn java_double(d: f64) -> String {
    if d == 0.0 {
        return "0.0".to_string();
    }
    let a = d.abs();
    if (1e-3..1e7).contains(&a) {
        let s = format!("{d}");
        if s.contains('.') {
            s
        } else {
            format!("{s}.0")
        }
    } else {
        let s = format!("{d:e}");
        let (m, e) = s.split_once('e').unwrap();
        let m = if m.contains('.') {
            m.to_string()
        } else {
            format!("{m}.0")
        };
        format!("{m}E{e}")
    }
}

/// An error's code name, as PLK's `PError.name()`.
pub fn code(e: &JsonError) -> &'static str {
    e.code().name()
}

pub fn is_code(e: &JsonError, c: JsonErrorCode) -> bool {
    e.code() == c
}

/// FNV-1a, 64 bits, over UTF-8, as the generator stores long results.
pub fn fnv(s: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in s.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

/// The error as the golden file writes it, with the fields PLK sets.
pub fn error_fields(e: &JsonError) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("code".into(), code(e).into());
    match e {
        JsonError::InvalidJsonText { reason, offset, .. } => {
            m.insert("reason".into(), reason.as_str().into());
            if let Some(o) = offset {
                m.insert("offset".into(), (*o).into());
            }
        }
        JsonError::JsonLimitExceeded { limit, max, .. } => {
            m.insert("limit".into(), limit.name().into());
            if let Some(x) = max {
                m.insert("max".into(), (*x).into());
            }
        }
        JsonError::JsonDuplicateKey { offset, .. } => {
            m.insert("offset".into(), (*offset).into());
        }
        JsonError::NumericValueOutOfRange { value, ty, .. } => {
            m.insert("value".into(), value.clone().into());
            m.insert("type".into(), (*ty).into());
        }
        JsonError::FeatureNotSupported { feature, .. } => {
            m.insert("feature_name".into(), (*feature).into());
        }
        other => {
            m.insert("other".into(), other.to_string().into());
        }
    }
    m
}

/// Compares a parse result with a result of the golden file, and describes any difference.
pub fn compare(
    name: &str,
    got: Result<JsonItem, JsonError>,
    want: &Map<String, Value>,
    skip_offset: bool,
) -> Option<String> {
    match (got, want["ok"].as_bool().unwrap()) {
        (Ok(item), true) => {
            let r = render(item.view(), false);
            let same = match want.get("item") {
                Some(w) => w.as_str() == Some(r.as_str()),
                None => {
                    want["item_len"].as_u64() == Some(r.encode_utf16().count() as u64)
                        && want["item_fnv"].as_str() == Some(fnv(&r).as_str())
                }
            };
            let w = want.get("item").map(|v| v.to_string()).unwrap_or_default();
            (!same).then(|| format!("{name}: got item {r:.200}, want {w:.200}"))
        }
        (Ok(item), false) => Some(format!(
            "{name}: got item {:.200}, want error {want:?}",
            render(item.view(), false)
        )),
        (Err(e), true) => Some(format!("{name}: got error {e}, want an item")),
        (Err(e), false) => {
            let mut got = error_fields(&e);
            let mut want = want.clone();
            want.remove("ok");
            if skip_offset {
                got.remove("offset");
                want.remove("offset");
            }
            (got != want).then(|| format!("{name}: got {got:?}, want {want:?}"))
        }
    }
}

/// The text of a case of the golden format.
pub fn input_text(parts: &[Value]) -> String {
    let mut s = String::new();
    for p in parts {
        let t = p["text"].as_str().expect("a text part");
        let n = p.get("repeat").and_then(Value::as_u64).unwrap_or(1) as usize;
        s.push_str(&t.repeat(n));
    }
    s
}

/// The bytes of a case of the golden format.
pub fn input_bytes(parts: &[Value]) -> Vec<u8> {
    let mut out = Vec::new();
    for p in parts {
        let n = p.get("repeat").and_then(Value::as_u64).unwrap_or(1) as usize;
        let chunk: Vec<u8> = match (p.get("text"), p.get("hex")) {
            (Some(t), _) => t.as_str().unwrap().as_bytes().to_vec(),
            (_, Some(h)) => {
                let h = h.as_str().unwrap();
                (0..h.len())
                    .step_by(2)
                    .map(|i| u8::from_str_radix(&h[i..i + 2], 16).unwrap())
                    .collect()
            }
            _ => panic!("a part with no text or bytes"),
        };
        for _ in 0..n {
            out.extend_from_slice(&chunk);
        }
    }
    out
}

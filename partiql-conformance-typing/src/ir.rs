//! From a golden record to a [`partiql_ir::Plan`], through the public constructors only, and
//! the canonical form both sides' types are compared in.
//!
//! What `partiql_ir` cannot hold yet (interval literals, variant literals, a map type with a
//! DYNAMIC key) is [`BuildError::Unrepresentable`]; anything that does not follow the format is
//! [`BuildError::Malformed`].
//!
//! Conventions, where the reference and `partiql_ir` differ in representation only:
//! - an `UNKNOWN` type (the reference's type of a NULL or MISSING literal) is
//!   [`PartiqlShape::Undefined`];
//! - a `RexError` is [`Rex::error`], which is always DYNAMIC, whatever the reference typed it;
//! - a routine's `specific` name, which the reference does not expose, is synthesized from its
//!   name and parameter types (see [`crate::compare`]: it is not compared).

use std::fmt;

use partiql_ir::{
    CaseBranch, Collation, Comparison, Exclusion, ExclusionItem, JoinType, MapEntry, Measure,
    Nulls, Order, Plan, QualifiedName, Quantifier, Rel, RelField, RelType, Rex, RoutineRef,
    StructEntry, SubqueryTest, WindowFunction, WindowSignature, WithElement,
};
use partiql_types::{
    ArrayType, BagType, IntervalQualifier, IntervalType, MapType, PartiqlNoIdShapeBuilder,
    PartiqlShape, Static, StructField, StructType, TypeParams, VariantType,
};
use partiql_value::{Bag, DateTime, List, Tuple, Value};
use rust_decimal::Decimal;
use serde_json::{Map, Value as J};

use crate::golden::Record;

/// Why a record does not become a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildError {
    /// Valid data that `partiql_ir` cannot represent yet.
    Unrepresentable(String),
    /// Data that does not follow the format.
    Malformed(String),
}

impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BuildError::Unrepresentable(m) => write!(f, "unrepresentable: {m}"),
            BuildError::Malformed(m) => write!(f, "malformed: {m}"),
        }
    }
}

type BResult<T> = Result<T, BuildError>;

fn bad<T>(msg: impl Into<String>) -> BResult<T> {
    Err(BuildError::Malformed(msg.into()))
}

fn unrep<T>(msg: impl Into<String>) -> BResult<T> {
    Err(BuildError::Unrepresentable(msg.into()))
}

fn obj<'a>(v: &'a J, what: &str) -> BResult<&'a Map<String, J>> {
    v.as_object()
        .ok_or_else(|| BuildError::Malformed(format!("{what}: not an object")))
}

fn get<'a>(o: &'a Map<String, J>, k: &str, what: &str) -> BResult<&'a J> {
    o.get(k)
        .ok_or_else(|| BuildError::Malformed(format!("{what}: missing `{k}`")))
}

fn text<'a>(v: &'a J, what: &str) -> BResult<&'a str> {
    v.as_str()
        .ok_or_else(|| BuildError::Malformed(format!("{what}: not a string")))
}

fn uint(v: &J, what: &str) -> BResult<usize> {
    v.as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| BuildError::Malformed(format!("{what}: not a non-negative integer")))
}

fn u32_of(v: &J, what: &str) -> BResult<u32> {
    v.as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| BuildError::Malformed(format!("{what}: not a u32")))
}

fn flag(v: &J, what: &str) -> BResult<bool> {
    v.as_bool()
        .ok_or_else(|| BuildError::Malformed(format!("{what}: not a boolean")))
}

fn arr<'a>(v: &'a J, what: &str) -> BResult<&'a Vec<J>> {
    v.as_array()
        .ok_or_else(|| BuildError::Malformed(format!("{what}: not an array")))
}

/// The record's interned types, built in index order. An entry may refer only
/// to earlier entries (the exporter interns children first), so the table has
/// no cycles.
pub(crate) struct Types {
    pub(crate) shapes: Vec<PartiqlShape>,
    codes: Vec<String>,
    texts: Vec<String>,
    rels: Vec<RelType>,
}

impl Types {
    pub(crate) fn new(record: &Map<String, J>) -> BResult<Types> {
        let mut b = PartiqlNoIdShapeBuilder::default();
        let mut t = Types {
            shapes: Vec::new(),
            codes: Vec::new(),
            texts: Vec::new(),
            rels: Vec::new(),
        };
        for (i, e) in arr(get(record, "types", "record")?, "types")?
            .iter()
            .enumerate()
        {
            let what = format!("types[{i}]");
            let e = obj(e, &what)?;
            let (code, shape) = t.shape_entry(&mut b, e, &what)?;
            t.texts
                .push(text(get(e, "text", &what)?, &what)?.to_string());
            t.codes.push(code);
            t.shapes.push(shape);
        }
        for (i, e) in arr(get(record, "rel_types", "record")?, "rel_types")?
            .iter()
            .enumerate()
        {
            let what = format!("rel_types[{i}]");
            let e = obj(e, &what)?;
            let fields = t.fields(get(e, "fields", &what)?, &what)?;
            let ordered = flag(get(e, "ordered", &what)?, &what)?;
            t.rels.push(RelType::new(
                fields
                    .into_iter()
                    .map(|(n, s)| RelField::new(n, s))
                    .collect(),
                ordered,
            ));
        }
        Ok(t)
    }

    fn earlier(&self, v: &J, what: &str) -> BResult<PartiqlShape> {
        let i = uint(v, what)?;
        match self.shapes.get(i) {
            Some(s) => Ok(s.clone()),
            None => bad(format!("{what}: type index {i} is not an earlier entry")),
        }
    }

    fn shape(&self, v: &J, what: &str) -> BResult<PartiqlShape> {
        self.earlier(v, what)
    }

    fn code(&self, v: &J, what: &str) -> BResult<&str> {
        let i = uint(v, what)?;
        self.codes
            .get(i)
            .map(String::as_str)
            .ok_or_else(|| BuildError::Malformed(format!("{what}: type index {i} out of range")))
    }

    fn text(&self, v: &J, what: &str) -> BResult<&str> {
        let i = uint(v, what)?;
        self.texts
            .get(i)
            .map(String::as_str)
            .ok_or_else(|| BuildError::Malformed(format!("{what}: type index {i} out of range")))
    }

    fn rel(&self, v: &J, what: &str) -> BResult<RelType> {
        let i = uint(v, what)?;
        self.rels.get(i).cloned().ok_or_else(|| {
            BuildError::Malformed(format!("{what}: rel type index {i} out of range"))
        })
    }

    fn fields(&self, v: &J, what: &str) -> BResult<Vec<(String, PartiqlShape)>> {
        arr(v, what)?
            .iter()
            .map(|f| match f.as_array().map(Vec::as_slice) {
                Some([n, t]) => Ok((text(n, what)?.to_string(), self.earlier(t, what)?)),
                _ => bad(format!("{what}: field is not [name, type]")),
            })
            .collect()
    }

    fn shape_entry(
        &self,
        b: &mut PartiqlNoIdShapeBuilder,
        e: &Map<String, J>,
        what: &str,
    ) -> BResult<(String, PartiqlShape)> {
        let code = text(get(e, "code", what)?, what)?.to_string();
        let mut params = TypeParams::default();
        if let Some(m) = e.get("metas") {
            for (k, v) in obj(m, what)? {
                let on = flag(v, &format!("{what} meta {k}"))?;
                params = match k.as_str() {
                    "UNSPECIFIED_LENGTH" => params.with_unspecified_length(on),
                    "UNSPECIFIED_PRECISION" => params.with_unspecified_precision(on),
                    "UNSPECIFIED_SCALE" => params.with_unspecified_scale(on),
                    "UNSPECIFIED_FRACTIONAL_PRECISION" => {
                        params.with_unspecified_fractional_precision(on)
                    }
                    // The reference typer marks a row an EXCLUDE removed a field from;
                    // partiql-types has no counterpart. The flag stays in the record.
                    "CONTAINS_EXCLUDED_FIELD" => params,
                    _ => return bad(format!("{what}: unknown meta {k}")),
                };
            }
        }
        let n = |k: &str| -> BResult<usize> { uint(get(e, k, what)?, &format!("{what}.{k}")) };
        let st = match code.as_str() {
            "DYNAMIC" => return Ok((code, PartiqlShape::Dynamic)),
            "UNKNOWN" => return Ok((code, PartiqlShape::Undefined)),
            "BOOL" => Static::Bool,
            "TINYINT" => Static::Int8,
            "SMALLINT" => Static::Int16,
            "INTEGER" => Static::Int32,
            "BIGINT" => Static::Int64,
            "NUMERIC" => Static::NumericP(n("precision")?, n("scale")?),
            "DECIMAL" => Static::DecimalP(n("precision")?, n("scale")?),
            "REAL" => Static::Float32,
            "DOUBLE" => Static::Float64,
            "CHAR" => Static::StringFixed(n("length")?),
            "VARCHAR" => Static::StringVarying(n("length")?),
            "STRING" => Static::String,
            "BLOB" => Static::Blob(n("length")?),
            "CLOB" => Static::Clob(n("length")?),
            "DATE" => Static::Date,
            "TIME" => Static::Time(n("precision")?),
            "TIMEZ" => Static::TimeTz(n("precision")?),
            "TIMESTAMP" => Static::Timestamp(n("precision")?),
            "TIMESTAMPZ" => Static::TimestampTz(n("precision")?),
            "ARRAY" => Static::Array(ArrayType::new(Box::new(
                self.earlier(get(e, "element", what)?, what)?,
            ))),
            "BAG" => Static::Bag(BagType::new(Box::new(
                self.earlier(get(e, "element", what)?, what)?,
            ))),
            "ROW" => Static::Struct(StructType::new_row(
                self.fields(get(e, "fields", what)?, what)?
                    .iter()
                    .map(|(n, s)| StructField::new(n, s.clone())),
            )),
            "STRUCT" => Static::Struct(StructType::new_any()),
            "JSON" => Static::Json,
            "MAP" => {
                let k = self.earlier(get(e, "key", what)?, what)?;
                let v = self.earlier(get(e, "value", what)?, what)?;
                match MapType::new(k, v) {
                    Ok(m) => Static::Map(m),
                    Err(x) => return unrep(format!("map type: {x:?}")),
                }
            }
            "INTERVAL_YM" | "INTERVAL_DT" => {
                let q = match (code.as_str(), n("interval")?) {
                    ("INTERVAL_YM", 0) => IntervalQualifier::Year,
                    ("INTERVAL_YM", 1) => IntervalQualifier::Month,
                    ("INTERVAL_YM", 6) => IntervalQualifier::YearToMonth,
                    ("INTERVAL_DT", 2) => IntervalQualifier::Day,
                    ("INTERVAL_DT", 3) => IntervalQualifier::Hour,
                    ("INTERVAL_DT", 4) => IntervalQualifier::Minute,
                    ("INTERVAL_DT", 5) => IntervalQualifier::Second,
                    ("INTERVAL_DT", 7) => IntervalQualifier::DayToHour,
                    ("INTERVAL_DT", 8) => IntervalQualifier::DayToMinute,
                    ("INTERVAL_DT", 9) => IntervalQualifier::DayToSecond,
                    ("INTERVAL_DT", 10) => IntervalQualifier::HourToMinute,
                    ("INTERVAL_DT", 11) => IntervalQualifier::HourToSecond,
                    ("INTERVAL_DT", 12) => IntervalQualifier::MinuteToSecond,
                    (_, c) => return bad(format!("{what}: interval code {c} for {code}")),
                };
                let fp = if code == "INTERVAL_DT" {
                    n("fractional_precision")?
                } else {
                    0
                };
                Static::Interval(IntervalType::new(q, n("precision")?, fp))
            }
            "VARIANT" => {
                let t = text(get(e, "text", what)?, what)?;
                match t.strip_prefix("VARIANT(").and_then(|r| r.strip_suffix(')')) {
                    Some(enc) => Static::Variant(VariantType::new(enc)),
                    None => return unrep(format!("variant type text {t}")),
                }
            }
            other => return bad(format!("{what}: unknown code {other}")),
        };
        Ok((code, b.new_static_with_params(st, params)))
    }
}

fn digits<T: std::str::FromStr>(s: &str, what: &str) -> BResult<T> {
    if s.is_empty() || !s.bytes().all(|c| c.is_ascii_digit()) {
        return bad(format!("{what}: {s:?} is not digits"));
    }
    s.parse()
        .map_err(|_| BuildError::Malformed(format!("{what}: {s:?} out of range")))
}

fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        _ => 28,
    }
}

/// An ISO 8601 local date, `[+-]YYYY-MM-DD`.
pub(crate) fn date(s: &str, what: &str) -> BResult<(i32, u8, u8)> {
    let (sign, body) = match s.as_bytes().first() {
        Some(b'+') => (1, &s[1..]),
        Some(b'-') => (-1, &s[1..]),
        _ => (1, s),
    };
    let parts: Vec<&str> = body.split('-').collect();
    let [y, m, d] = parts.as_slice() else {
        return bad(format!("{what}: date {s:?}"));
    };
    let y: i32 = digits::<i32>(y, what)? * sign;
    let m: u8 = digits(m, what)?;
    let d: u8 = digits(d, what)?;
    // `partiql_value` panics outside the `time` crate's default range.
    if !(-9999..=9999).contains(&y) || !(1..=12).contains(&m) || d == 0 || d > days_in_month(y, m) {
        return unrep(format!("date {s:?} outside the supported range"));
    }
    Ok((y, m, d))
}

/// An ISO 8601 local time, `HH:MM:SS[.fraction]`.
pub(crate) fn time(s: &str, what: &str) -> BResult<(u8, u8, u8, u32)> {
    let (hms, frac) = s.split_once('.').unwrap_or((s, ""));
    let parts: Vec<&str> = hms.split(':').collect();
    let [h, m, sec] = parts.as_slice() else {
        return bad(format!("{what}: time {s:?}"));
    };
    let (h, m, sec): (u8, u8, u8) = (digits(h, what)?, digits(m, what)?, digits(sec, what)?);
    let nanos = if frac.is_empty() {
        0
    } else if frac.len() > 9 {
        return bad(format!("{what}: fraction {frac:?}"));
    } else {
        digits::<u32>(frac, what)? * 10u32.pow(9 - frac.len() as u32)
    };
    if h > 23 || m > 59 || sec > 59 {
        return bad(format!("{what}: time {s:?} out of range"));
    }
    Ok((h, m, sec, nanos))
}

/// Splits a trailing ISO offset (`Z` or `+HH:MM[:SS]`) into whole minutes.
pub(crate) fn offset(s: &str, what: &str) -> BResult<(String, i32)> {
    if let Some(rest) = s.strip_suffix('Z') {
        return Ok((rest.to_string(), 0));
    }
    let pos = s
        .rfind(['+', '-'])
        .filter(|&p| p > 0 && s[..p].contains(':'))
        .ok_or_else(|| BuildError::Malformed(format!("{what}: no offset in {s:?}")))?;
    let sign = if &s[pos..pos + 1] == "-" { -1 } else { 1 };
    let parts: Vec<&str> = s[pos + 1..].split(':').collect();
    let (h, m, sec): (i32, i32, i32) = match parts.as_slice() {
        [h, m] => (digits(h, what)?, digits(m, what)?, 0),
        [h, m, x] => (digits(h, what)?, digits(m, what)?, digits(x, what)?),
        _ => return bad(format!("{what}: offset in {s:?}")),
    };
    if sec != 0 {
        return unrep(format!("offset with seconds in {s:?}"));
    }
    if h > 18 || m > 59 {
        return bad(format!("{what}: offset in {s:?}"));
    }
    Ok((s[..pos].to_string(), sign * (h * 60 + m)))
}

fn month(m: u8) -> std::num::NonZeroU8 {
    std::num::NonZeroU8::new(m).expect("month checked to be 1..=12")
}

fn timestamp(s: &str, off: Option<i32>, what: &str) -> BResult<Value> {
    let (d, t) = s
        .split_once('T')
        .ok_or_else(|| BuildError::Malformed(format!("{what}: timestamp {s:?}")))?;
    let (y, mo, da) = date(d, what)?;
    let (h, mi, se, na) = time(t, what)?;
    Ok(Value::from(DateTime::from_ymdhms_nano_offset_minutes(
        y,
        month(mo),
        da,
        h,
        mi,
        se,
        na,
        off,
    )))
}

/// A literal: `{"t": type, "null": true}`, `{"t": type, "missing": true}` or
/// `{"t": type, "v": value}`, the value encoded per the literal's own type.
pub(crate) fn literal(types: &Types, v: &J, what: &str) -> BResult<Value> {
    let o = obj(v, what)?;
    let code = types.code(get(o, "t", what)?, what)?;
    if o.get("null").and_then(J::as_bool) == Some(true) {
        return Ok(Value::Null);
    }
    if o.get("missing").and_then(J::as_bool) == Some(true) {
        return Ok(Value::Missing);
    }
    let v = get(o, "v", what)?;
    let int = |v: &J| -> BResult<Value> {
        let s = text(v, what)?;
        s.parse::<i64>()
            .map(Value::from)
            .map_err(|_| BuildError::Malformed(format!("{what}: integer {s:?}")))
    };
    let items = |v: &J| -> BResult<Vec<Value>> {
        arr(v, what)?
            .iter()
            .enumerate()
            .map(|(i, x)| literal(types, x, &format!("{what}[{i}]")))
            .collect()
    };
    let hex = |v: &J| -> BResult<Vec<u8>> {
        let s = text(get(obj(v, what)?, "hex", what)?, what)?;
        if s.len() % 2 != 0 {
            return bad(format!("{what}: odd hex length"));
        }
        (0..s.len())
            .step_by(2)
            .map(|i| {
                s.get(i..i + 2)
                    .and_then(|p| u8::from_str_radix(p, 16).ok())
                    .ok_or_else(|| BuildError::Malformed(format!("{what}: bad hex")))
            })
            .collect()
    };
    Ok(match code {
        "BOOL" => Value::from(flag(v, what)?),
        "TINYINT" | "SMALLINT" | "INTEGER" | "BIGINT" => int(v)?,
        "NUMERIC" | "DECIMAL" => {
            let s = text(v, what)?;
            let plain = s.strip_prefix('-').unwrap_or(s);
            let digits_only = !plain.is_empty()
                && plain.bytes().all(|b| b.is_ascii_digit() || b == b'.')
                && plain.bytes().filter(|b| *b == b'.').count() <= 1
                && plain.bytes().any(|b| b.is_ascii_digit());
            if !digits_only {
                return bad(format!("{what}: decimal {s:?}"));
            }
            match Decimal::from_str_exact(s) {
                Ok(d) => Value::from(d),
                Err(_) => return unrep(format!("decimal literal {s} beyond 28 digits")),
            }
        }
        "REAL" | "DOUBLE" => {
            let s = text(v, what)?;
            let f: f64 = if code == "REAL" {
                s.parse::<f32>().map(f64::from)
            } else {
                s.parse::<f64>()
            }
            .map_err(|_| BuildError::Malformed(format!("{what}: float {s:?}")))?;
            Value::from(f)
        }
        "CHAR" | "VARCHAR" | "STRING" => Value::from(text(v, what)?),
        "BLOB" => Value::Blob(Box::new(hex(v)?)),
        "CLOB" => match String::from_utf8(hex(v)?) {
            Ok(s) => Value::from(s),
            Err(_) => return unrep("CLOB literal that is not UTF-8"),
        },
        "DATE" => {
            let (y, m, d) = date(text(v, what)?, what)?;
            Value::from(DateTime::from_ymd(y, month(m), d))
        }
        "TIME" => {
            let (h, m, s, n) = time(text(v, what)?, what)?;
            Value::from(DateTime::from_hms_nano(h, m, s, n))
        }
        "TIMEZ" => {
            let (t, off) = offset(text(v, what)?, what)?;
            let (h, m, s, n) = time(&t, what)?;
            let (oh, om) = (off / 60, off % 60);
            Value::from(DateTime::from_hms_nano_tz(
                h,
                m,
                s,
                n,
                Some(i8::try_from(oh).expect("|offset| <= 18h")),
                Some(i8::try_from(om).expect("|minutes| < 60")),
            ))
        }
        "TIMESTAMP" => timestamp(text(v, what)?, None, what)?,
        "TIMESTAMPZ" => {
            let (t, off) = offset(text(v, what)?, what)?;
            timestamp(&t, Some(off), what)?
        }
        "ARRAY" => Value::from(List::from(items(v)?)),
        "BAG" => Value::from(Bag::from(items(v)?)),
        "ROW" | "STRUCT" => {
            let mut t = Tuple::new();
            for (i, f) in arr(v, what)?.iter().enumerate() {
                match f.as_array().map(Vec::as_slice) {
                    Some([n, x]) => {
                        t.insert(text(n, what)?, literal(types, x, &format!("{what}.{i}"))?)
                    }
                    _ => return bad(format!("{what}: field is not [name, value]")),
                }
            }
            Value::from(t)
        }
        "INTERVAL_YM" | "INTERVAL_DT" => return unrep("interval literal"),
        "MAP" => return unrep("map literal"),
        "VARIANT" => return unrep("variant literal"),
        other => return bad(format!("{what}: literal of type {other}")),
    })
}

/// Builds the plan of one record.
struct Builder<'a> {
    types: Types,
    /// Catalog of the session's tables (the records' table names omit it).
    catalog: &'a str,
    /// When set, a literal `partiql_value` cannot hold becomes NULL and its
    /// reason is recorded here, so the rest of the plan is still built.
    substituted: Option<std::cell::RefCell<Vec<String>>>,
    /// When set, a table is put in the catalog that holds it (see
    /// [`build_plan_in`]) rather than in the session's.
    catalogs: Option<&'a [std::sync::Arc<dyn partiql_catalog::typed::TypedCatalog>]>,
}

type Children<'n> = Vec<(&'n str, &'n J)>;

pub(crate) struct Node<'n> {
    pub(crate) kind: &'n str,
    pub(crate) ty: Option<&'n J>,
    attrs: Option<&'n Map<String, J>>,
    pub(crate) children: Children<'n>,
    what: String,
}

impl<'n> Node<'n> {
    pub(crate) fn of(v: &'n J, what: &str) -> BResult<Node<'n>> {
        let o = obj(v, what)?;
        let kind = text(get(o, "k", what)?, what)?;
        let attrs = match o.get("a") {
            Some(a) => Some(obj(a, what)?),
            None => None,
        };
        let mut children = Vec::new();
        if let Some(c) = o.get("c") {
            for c in arr(c, what)? {
                match c.as_array().map(Vec::as_slice) {
                    Some([role, node]) => children.push((text(role, what)?, node)),
                    _ => return bad(format!("{what}: child is not [role, node]")),
                }
            }
        }
        Ok(Node {
            kind,
            ty: o.get("t"),
            attrs,
            children,
            what: format!("{what}/{kind}"),
        })
    }

    fn attr(&self, k: &str) -> BResult<&'n J> {
        match self.attrs.and_then(|a| a.get(k)) {
            Some(v) => Ok(v),
            None => bad(format!("{}: missing attribute {k}", self.what)),
        }
    }

    pub(crate) fn opt_attr(&self, k: &str) -> Option<&'n J> {
        self.attrs.and_then(|a| a.get(k))
    }

    fn one(&self, role: &str) -> BResult<&'n J> {
        let mut it = self.children.iter().filter(|(r, _)| *r == role);
        match (it.next(), it.next()) {
            (Some((_, n)), None) => Ok(n),
            _ => bad(format!("{}: want exactly one {role}", self.what)),
        }
    }

    /// `role[0]`, `role[1]`, .. in order; a gap or a repeat is malformed.
    fn many(&self, role: &str) -> BResult<Vec<&'n J>> {
        let mut out = Vec::new();
        for (r, n) in &self.children {
            if let Some(i) = r
                .strip_prefix(role)
                .and_then(|x| x.strip_prefix('['))
                .and_then(|x| x.strip_suffix(']'))
            {
                if i != out.len().to_string() {
                    return bad(format!("{}: {r} out of order", self.what));
                }
                out.push(*n);
            }
        }
        Ok(out)
    }

    /// The child with `role`, if any; a repeated role is malformed.
    fn opt_one(&self, role: &str) -> BResult<Option<&'n J>> {
        let mut it = self.children.iter().filter(|(r, _)| *r == role);
        match (it.next(), it.next()) {
            (first, None) => Ok(first.map(|(_, n)| *n)),
            _ => bad(format!("{}: {role} repeated", self.what)),
        }
    }

    /// Every child role is one of `allowed` (a list role as `name[]`).
    fn only(&self, allowed: &[&str]) -> BResult<()> {
        for (r, _) in &self.children {
            let base = r.split_once('[').map_or(*r, |(b, _)| b);
            let list = r.contains('[');
            let ok = allowed.iter().any(|a| match a.strip_suffix("[]") {
                Some(l) => list && l == base,
                None => !list && *a == *r,
            });
            if !ok {
                return bad(format!("{}: unexpected child {r}", self.what));
            }
        }
        Ok(())
    }
}

fn routine_name(n: &Node<'_>, default_catalog: &str) -> BResult<(QualifiedName, String)> {
    let name = text(n.attr("name")?, &n.what)?.to_string();
    let catalog = match n.opt_attr("catalog") {
        Some(c) => text(c, &n.what)?.to_string(),
        None => default_catalog.to_string(),
    };
    let path: Vec<String> = match n.opt_attr("path") {
        Some(p) => arr(p, &n.what)?
            .iter()
            .map(|s| text(s, &n.what).map(str::to_string))
            .collect::<BResult<_>>()?,
        None => vec![name.clone()],
    };
    let Some((last, ns)) = path.split_last() else {
        return bad(format!("{}: empty routine path", n.what));
    };
    Ok((QualifiedName::new(catalog, ns.to_vec(), last.clone()), name))
}

impl Builder<'_> {
    fn table_catalog(&self, parts: &[String]) -> String {
        let Some(catalogs) = self.catalogs else {
            return self.catalog.to_string();
        };
        let session = partiql_catalog::typed::Session::empty();
        let Some(name) = partiql_catalog::typed::Name::of(parts.iter().cloned()) else {
            return self.catalog.to_string();
        };
        let holders: Vec<&str> = catalogs
            .iter()
            .filter(|c| c.get_table(&session, &name).is_some())
            .map(|c| c.name())
            .collect();
        if holders.contains(&self.catalog) {
            self.catalog.to_string()
        } else {
            holders.first().map_or(self.catalog, |c| c).to_string()
        }
    }

    fn ty(&self, n: &Node<'_>) -> BResult<PartiqlShape> {
        match n.ty {
            Some(t) => self.types.shape(t, &n.what),
            None => bad(format!("{}: no type", n.what)),
        }
    }

    fn rel_ty(&self, n: &Node<'_>) -> BResult<RelType> {
        match n.ty {
            Some(t) => self.types.rel(t, &n.what),
            None => bad(format!("{}: no type", n.what)),
        }
    }

    fn shapes(&self, v: &J, what: &str) -> BResult<Vec<PartiqlShape>> {
        arr(v, what)?
            .iter()
            .map(|t| self.types.shape(t, what))
            .collect()
    }

    /// A routine: its name, `specific` (the reference exposes none; synthesized
    /// as `name__P1_P2..` from the parameters' rendered types, so overloads that
    /// differ only in a parameter's precision stay apart), parameters and
    /// return. A routine without a return type (a dynamic-dispatch candidate)
    /// returns DYNAMIC.
    fn routine(&self, v: &J, what: &str, default_catalog: &str) -> BResult<RoutineRef> {
        let n = Node::of(v, what)?;
        if n.kind != "RoutineRef" {
            return bad(format!("{}: not a RoutineRef", n.what));
        }
        let (qname, name) = routine_name(&n, default_catalog)?;
        let params_json = n.attr("params")?;
        let params = self.shapes(params_json, &n.what)?;
        let texts: Vec<&str> = arr(params_json, &n.what)?
            .iter()
            .map(|t| self.types.text(t, &n.what))
            .collect::<BResult<_>>()?;
        let returns = match n.opt_attr("returns") {
            Some(t) => self.types.shape(t, &n.what)?,
            None => PartiqlShape::Dynamic,
        };
        let specific = format!("{name}__{}", texts.join("_"));
        Ok(RoutineRef::new(qname, specific, params, returns))
    }

    fn rexes(&self, n: &Node<'_>, role: &str) -> BResult<Vec<Rex>> {
        n.many(role)?
            .into_iter()
            .map(|c| self.rex(c, &n.what))
            .collect()
    }

    fn pair(&self, v: &J, what: &str, kind: &str, a: &str, b: &str) -> BResult<(Rex, Rex)> {
        let n = Node::of(v, what)?;
        if n.kind != kind {
            return bad(format!("{}: want {kind}", n.what));
        }
        n.only(&[a, b])?;
        Ok((self.rex(n.one(a)?, &n.what)?, self.rex(n.one(b)?, &n.what)?))
    }

    fn name_attr(&self, n: &Node<'_>, k: &str) -> BResult<String> {
        Ok(text(n.attr(k)?, &n.what)?.to_string())
    }

    fn rex(&self, v: &J, parent: &str) -> BResult<Rex> {
        let n = Node::of(v, parent)?;
        let w = n.what.as_str();
        let rex = |role: &str| -> BResult<Rex> { self.rex(n.one(role)?, w) };
        let rel = |role: &str| -> BResult<Rel> { self.rel(n.one(role)?, w) };
        let ty = || self.ty(&n);
        Ok(match n.kind {
            "RexArray" => {
                n.only(&["values[]"])?;
                Rex::array(ty()?, self.rexes(&n, "values")?)
            }
            "RexBag" => {
                n.only(&["values[]"])?;
                Rex::bag(ty()?, self.rexes(&n, "values")?)
            }
            "RexCall" => {
                n.only(&["function", "args[]"])?;
                let f = self.routine(n.one("function")?, w, "")?;
                Rex::call(ty()?, f, self.rexes(&n, "args")?)
            }
            "RexCase" => {
                n.only(&["match", "branches[]", "default"])?;
                let branches = n
                    .many("branches")?
                    .into_iter()
                    .map(|b| {
                        self.pair(b, w, "RexCase.Branch", "condition", "result")
                            .map(|(c, r)| CaseBranch::new(c, r))
                    })
                    .collect::<BResult<_>>()?;
                let m = n.opt_one("match")?.map(|m| self.rex(m, w)).transpose()?;
                let d = n.opt_one("default")?.map(|d| self.rex(d, w)).transpose()?;
                Rex::case(ty()?, m, branches, d)
            }
            "RexCast" => {
                n.only(&["operand"])?;
                let target = self.types.shape(n.attr("target")?, w)?;
                Rex::cast(ty()?, rex("operand")?, target)
            }
            "RexCoalesce" => {
                n.only(&["args[]"])?;
                Rex::coalesce(ty()?, self.rexes(&n, "args")?)
            }
            "RexDispatch" => {
                n.only(&["functions[]", "args[]"])?;
                let fns = n
                    .many("functions")?
                    .into_iter()
                    .map(|f| self.routine(f, w, ""))
                    .collect::<BResult<_>>()?;
                Rex::dispatch(
                    ty()?,
                    self.name_attr(&n, "name")?,
                    fns,
                    self.rexes(&n, "args")?,
                )
            }
            // `Rex::error()` is always DYNAMIC; the exported type stays in the record.
            "RexError" => {
                n.only(&[])?;
                Rex::error()
            }
            "RexLit" => {
                n.only(&[])?;
                let value = match (literal(&self.types, n.attr("value")?, w), &self.substituted) {
                    (Err(BuildError::Unrepresentable(m)), Some(s)) => {
                        s.borrow_mut().push(m);
                        Value::Null
                    }
                    (v, _) => v?,
                };
                Rex::lit(ty()?, value)
            }
            "RexMap" => {
                n.only(&["entries[]"])?;
                let k = self.types.shape(n.attr("key_type")?, w)?;
                let val = self.types.shape(n.attr("value_type")?, w)?;
                Rex::map(ty()?, k, val, self.entries(&n)?)
            }
            "RexMapDynamic" => {
                n.only(&["entries[]"])?;
                Rex::map_dynamic(ty()?, self.entries(&n)?)
            }
            "RexNullIf" => {
                n.only(&["v1", "v2"])?;
                Rex::null_if(ty()?, rex("v1")?, rex("v2")?)
            }
            "RexPathIndex" => {
                n.only(&["operand", "index"])?;
                Rex::path_index(ty()?, rex("operand")?, rex("index")?)
            }
            "RexPathKey" => {
                n.only(&["operand", "key"])?;
                Rex::path_key(ty()?, rex("operand")?, rex("key")?)
            }
            "RexPathSymbol" => {
                n.only(&["operand"])?;
                Rex::path_symbol(ty()?, rex("operand")?, self.name_attr(&n, "symbol")?)
            }
            "RexPivot" => {
                n.only(&["input", "key", "value"])?;
                Rex::pivot(ty()?, rel("input")?, rex("key")?, rex("value")?)
            }
            "RexSelect" => {
                n.only(&["input", "constructor"])?;
                Rex::select(ty()?, rel("input")?, rex("constructor")?)
            }
            "RexSpread" => {
                n.only(&["args[]"])?;
                Rex::spread(ty()?, self.rexes(&n, "args")?)
            }
            "RexStruct" => {
                n.only(&["fields[]"])?;
                let fields = n
                    .many("fields")?
                    .into_iter()
                    .map(|f| {
                        self.pair(f, w, "RexStruct.Field", "key", "value")
                            .map(|(k, v)| StructEntry::new(k, v))
                    })
                    .collect::<BResult<_>>()?;
                Rex::struct_(ty()?, fields)
            }
            "RexSubquery" => {
                n.only(&["input", "constructor"])?;
                let scalar = flag(n.attr("scalar")?, w)?;
                Rex::subquery(ty()?, rel("input")?, rex("constructor")?, scalar)
            }
            "RexSubqueryComp" => {
                n.only(&["input", "args[]"])?;
                let c = match text(n.attr("comparison")?, w)? {
                    "EQ" => Comparison::Eq,
                    "NE" => Comparison::Ne,
                    "LT" => Comparison::Lt,
                    "LE" => Comparison::Le,
                    "GT" => Comparison::Gt,
                    "GE" => Comparison::Ge,
                    o => return bad(format!("{w}: comparison {o}")),
                };
                let q = match text(n.attr("quantifier")?, w)? {
                    "ANY" => Quantifier::Any,
                    "ALL" => Quantifier::All,
                    "SOME" => Quantifier::Some,
                    o => return bad(format!("{w}: quantifier {o}")),
                };
                Rex::subquery_comp(ty()?, rel("input")?, self.rexes(&n, "args")?, c, q)
            }
            "RexSubqueryIn" => {
                n.only(&["input", "args[]"])?;
                Rex::subquery_in(ty()?, rel("input")?, self.rexes(&n, "args")?)
            }
            "RexSubqueryTest" => {
                n.only(&["input"])?;
                let t = match text(n.attr("test")?, w)? {
                    "EXISTS" => SubqueryTest::Exists,
                    "UNIQUE" => SubqueryTest::Unique,
                    o => return bad(format!("{w}: test {o}")),
                };
                Rex::subquery_test(ty()?, rel("input")?, t)
            }
            "RexTable" => {
                n.only(&[])?;
                let parts: Vec<String> = arr(n.attr("table")?, w)?
                    .iter()
                    .map(|p| text(p, w).map(str::to_string))
                    .collect::<BResult<_>>()?;
                let Some((last, ns)) = parts.split_last() else {
                    return bad(format!("{w}: empty table name"));
                };
                Rex::table(
                    ty()?,
                    QualifiedName::new(self.table_catalog(&parts), ns.to_vec(), last.clone()),
                )
            }
            "RexTableRef" => {
                n.only(&[])?;
                Rex::table_ref(
                    ty()?,
                    u32_of(n.attr("catalog_id")?, w)?,
                    u32_of(n.attr("table_id")?, w)?,
                )
            }
            "RexVar" => {
                n.only(&[])?;
                Rex::var(
                    ty()?,
                    u32_of(n.attr("scope")?, w)?,
                    u32_of(n.attr("offset")?, w)?,
                )
            }
            other => return bad(format!("{w}: unknown expression kind {other}")),
        })
    }

    fn entries(&self, n: &Node<'_>) -> BResult<Vec<MapEntry>> {
        n.many("entries")?
            .into_iter()
            .map(|e| {
                self.pair(e, &n.what, "RexMap.Entry", "key", "value")
                    .map(|(k, v)| MapEntry::new(k, v))
            })
            .collect()
    }

    fn collation(&self, v: &J, what: &str) -> BResult<Collation> {
        let n = Node::of(v, what)?;
        if n.kind != "Collation" {
            return bad(format!("{}: want Collation", n.what));
        }
        n.only(&["column"])?;
        let order = match text(n.attr("order")?, &n.what)? {
            "ASC" => Order::Asc,
            "DESC" => Order::Desc,
            o => return bad(format!("{}: order {o}", n.what)),
        };
        let nulls = match text(n.attr("nulls")?, &n.what)? {
            "FIRST" => Nulls::First,
            "LAST" => Nulls::Last,
            o => return bad(format!("{}: nulls {o}", n.what)),
        };
        Ok(Collation::new(
            self.rex(n.one("column")?, &n.what)?,
            order,
            nulls,
        ))
    }

    fn exclusion_item(&self, v: &J, what: &str) -> BResult<ExclusionItem> {
        let n = Node::of(v, what)?;
        n.only(&["items[]"])?;
        let items = n
            .many("items")?
            .into_iter()
            .map(|i| self.exclusion_item(i, &n.what))
            .collect::<BResult<Vec<_>>>()?;
        Ok(match n.kind {
            "Exclusion.CollIndex" => {
                let i = n
                    .attr("index")?
                    .as_i64()
                    .and_then(|i| i32::try_from(i).ok())
                    .ok_or_else(|| BuildError::Malformed(format!("{}: index", n.what)))?;
                ExclusionItem::coll_index(i, items)
            }
            "Exclusion.CollWildcard" => ExclusionItem::coll_wildcard(items),
            "Exclusion.StructKey" => ExclusionItem::struct_key(self.name_attr(&n, "key")?, items),
            "Exclusion.StructSymbol" => {
                ExclusionItem::struct_symbol(self.name_attr(&n, "symbol")?, items)
            }
            "Exclusion.StructWildcard" => ExclusionItem::struct_wildcard(items),
            o => return bad(format!("{}: exclusion item {o}", n.what)),
        })
    }

    fn join_type(&self, n: &Node<'_>) -> BResult<JoinType> {
        Ok(match text(n.attr("join_type")?, &n.what)? {
            "INNER" => JoinType::Inner,
            "LEFT" => JoinType::Left,
            "RIGHT" => JoinType::Right,
            "FULL" => JoinType::Full,
            o => return bad(format!("{}: join type {o}", n.what)),
        })
    }

    fn rel(&self, v: &J, parent: &str) -> BResult<Rel> {
        let n = Node::of(v, parent)?;
        let w = n.what.as_str();
        let rex = |role: &str| -> BResult<Rex> { self.rex(n.one(role)?, w) };
        let rel = |role: &str| -> BResult<Rel> { self.rel(n.one(role)?, w) };
        let ty = || self.rel_ty(&n);
        let all = || flag(n.attr("all")?, w);
        // A set operation's `OUTER`; absent is `false`.
        let outer = || {
            n.opt_attr("outer")
                .map(|v| flag(v, &format!("{w}: outer")))
                .transpose()
                .map(|o| o.unwrap_or(false))
        };
        Ok(match n.kind {
            "RelAggregate" => {
                n.only(&["input", "measures[]", "groups[]"])?;
                let measures = n
                    .many("measures")?
                    .into_iter()
                    .map(|m| {
                        let m = Node::of(m, w)?;
                        if m.kind != "RelAggregate.Measure" {
                            return bad(format!("{}: want RelAggregate.Measure", m.what));
                        }
                        m.only(&["agg", "args[]"])?;
                        Ok(Measure::new(
                            self.routine(m.one("agg")?, &m.what, "")?,
                            self.rexes(&m, "args")?,
                            flag(m.attr("distinct")?, &m.what)?,
                        ))
                    })
                    .collect::<BResult<_>>()?;
                Rel::aggregate(ty()?, rel("input")?, measures, self.rexes(&n, "groups")?)
            }
            "RelCorrelate" => {
                n.only(&["left", "right"])?;
                Rel::correlate(ty()?, rel("left")?, rel("right")?, self.join_type(&n)?)
            }
            "RelDistinct" => {
                n.only(&["input"])?;
                Rel::distinct(ty()?, rel("input")?)
            }
            "RelExcept" => {
                n.only(&["left", "right"])?;
                let build = if outer()? {
                    Rel::outer_except
                } else {
                    Rel::except
                };
                build(ty()?, rel("left")?, rel("right")?, all()?)
            }
            "RelExclude" => {
                n.only(&["input", "exclusions[]"])?;
                let exclusions = n
                    .many("exclusions")?
                    .into_iter()
                    .map(|e| {
                        let e = Node::of(e, w)?;
                        if e.kind != "Exclusion" {
                            return bad(format!("{}: want Exclusion", e.what));
                        }
                        e.only(&["var", "items[]"])?;
                        let var = self.rex(e.one("var")?, &e.what)?;
                        let items = e
                            .many("items")?
                            .into_iter()
                            .map(|i| self.exclusion_item(i, &e.what))
                            .collect::<BResult<_>>()?;
                        Exclusion::from_var(var, items)
                            .map_err(|x| BuildError::Malformed(format!("{}: {x}", e.what)))
                    })
                    .collect::<BResult<_>>()?;
                Rel::exclude(ty()?, rel("input")?, exclusions)
            }
            "RelFilter" => {
                n.only(&["input", "predicate"])?;
                Rel::filter(ty()?, rel("input")?, rex("predicate")?)
            }
            "RelIntersect" => {
                n.only(&["left", "right"])?;
                let build = if outer()? {
                    Rel::outer_intersect
                } else {
                    Rel::intersect
                };
                build(ty()?, rel("left")?, rel("right")?, all()?)
            }
            "RelIterate" => {
                n.only(&["rex"])?;
                Rel::iterate(ty()?, rex("rex")?)
            }
            "RelJoin" => {
                n.only(&["left", "right", "condition"])?;
                Rel::join(
                    ty()?,
                    rel("left")?,
                    rel("right")?,
                    rex("condition")?,
                    self.join_type(&n)?,
                )
            }
            "RelLimit" => {
                n.only(&["input", "limit"])?;
                Rel::limit(ty()?, rel("input")?, rex("limit")?)
            }
            "RelOffset" => {
                n.only(&["input", "offset"])?;
                Rel::offset(ty()?, rel("input")?, rex("offset")?)
            }
            "RelProject" => {
                n.only(&["input", "projections[]"])?;
                Rel::project(ty()?, rel("input")?, self.rexes(&n, "projections")?)
            }
            "RelScan" => {
                n.only(&["rex"])?;
                Rel::scan(ty()?, rex("rex")?)
            }
            "RelSort" => {
                n.only(&["input", "collations[]"])?;
                let c = n
                    .many("collations")?
                    .into_iter()
                    .map(|c| self.collation(c, w))
                    .collect::<BResult<_>>()?;
                Rel::sort(ty()?, rel("input")?, c)
            }
            "RelUnion" => {
                n.only(&["left", "right"])?;
                let build = if outer()? {
                    Rel::outer_union
                } else {
                    Rel::union
                };
                build(ty()?, rel("left")?, rel("right")?, all()?)
            }
            "RelUnpivot" => {
                n.only(&["rex"])?;
                Rel::unpivot(ty()?, rex("rex")?)
            }
            "RelWindow" => {
                n.only(&["input", "functions[]", "collations[]", "partitions[]"])?;
                let name = n
                    .opt_attr("name")
                    .map(|v| text(v, w).map(str::to_string))
                    .transpose()?;
                let functions = n
                    .many("functions")?
                    .into_iter()
                    .map(|f| {
                        let f = Node::of(f, w)?;
                        if f.kind != "WindowFunctionNode" {
                            return bad(format!("{}: want WindowFunctionNode", f.what));
                        }
                        f.only(&["args[]"])?;
                        let sig = WindowSignature::new(
                            self.name_attr(&f, "name")?,
                            self.shapes(f.attr("params")?, &f.what)?,
                            self.types.shape(f.attr("returns")?, &f.what)?,
                            flag(f.attr("ignore_nulls")?, &f.what)?,
                        );
                        Ok(WindowFunction::new(sig, self.rexes(&f, "args")?))
                    })
                    .collect::<BResult<_>>()?;
                let c = n
                    .many("collations")?
                    .into_iter()
                    .map(|c| self.collation(c, w))
                    .collect::<BResult<_>>()?;
                // The reference's window has no binding names; partiql-ir's list stays empty.
                Rel::window(
                    ty()?,
                    name,
                    rel("input")?,
                    Vec::new(),
                    functions,
                    c,
                    self.rexes(&n, "partitions")?,
                )
            }
            "RelWith" => {
                n.only(&["input", "elements[]"])?;
                let elements = n
                    .many("elements")?
                    .into_iter()
                    .map(|e| {
                        let e = Node::of(e, w)?;
                        if e.kind != "WithListElement" {
                            return bad(format!("{}: want WithListElement", e.what));
                        }
                        e.only(&["representation"])?;
                        Ok(WithElement::new(
                            self.name_attr(&e, "name")?,
                            self.rex(e.one("representation")?, &e.what)?,
                        ))
                    })
                    .collect::<BResult<_>>()?;
                Rel::with(ty()?, rel("input")?, elements)
            }
            other => return bad(format!("{w}: unknown relation kind {other}")),
        })
    }
}

/// Builds the record's plan. A table is put in the record's session catalog: the reference
/// names a table without its catalog (which [`crate::compare`] therefore does not compare).
/// Routines keep the catalog the record names, or none.
pub fn build_plan(record: &Record) -> Result<Plan, BuildError> {
    build(record, false).map(|(p, _)| p)
}

/// [`build_plan`], except that each literal `partiql_value` cannot hold
/// (an interval, say) becomes a NULL literal of the same type; returns the plan
/// and the reasons, one per substituted literal. For checking the rest of a
/// plan that [`build_plan`] reports as unrepresentable; the plan is not the
/// reference's.
pub fn build_plan_substituting(record: &Record) -> Result<(Plan, Vec<String>), BuildError> {
    build(record, true)
}

/// [`build_plan`], with each table in the catalog among `catalogs` that holds it: the
/// session's catalog if it has the table, otherwise the first catalog that does (the session's
/// when none does). The plan a correct typer produces, for checks of a table's catalog.
pub fn build_plan_in(
    record: &Record,
    catalogs: &[std::sync::Arc<dyn partiql_catalog::typed::TypedCatalog>],
) -> Result<Plan, BuildError> {
    build_with(record, false, Some(catalogs)).map(|(p, _)| p)
}

fn build(record: &Record, substitute: bool) -> BResult<(Plan, Vec<String>)> {
    build_with(record, substitute, None)
}

fn build_with(
    record: &Record,
    substitute: bool,
    catalogs: Option<&[std::sync::Arc<dyn partiql_catalog::typed::TypedCatalog>]>,
) -> BResult<(Plan, Vec<String>)> {
    let o = obj(&record.raw, "record")?;
    let b = Builder {
        types: Types::new(o)?,
        catalog: &record.catalog,
        substituted: substitute.then(Default::default),
        catalogs,
    };
    let root = Node::of(get(o, "plan", "record")?, "")?;
    if root.kind != "Plan" || text(root.attr("version")?, "version")? != "V1" {
        return bad("plan root is not a V1 Plan");
    }
    root.only(&["action"])?;
    let action = Node::of(root.one("action")?, &root.what)?;
    if action.kind != "Query" {
        return bad(format!("{}: action is not Query", action.what));
    }
    action.only(&["rex"])?;
    let plan = Plan::query(b.rex(action.one("rex")?, &action.what)?);
    Ok((
        plan,
        b.substituted.map(|s| s.into_inner()).unwrap_or_default(),
    ))
}

/// A record type entry in a canonical nested form (indices resolved): code,
/// parameters, and the unspecified-parameter flags that `partiql_types` can
/// hold. CONTAINS_EXCLUDED_FIELD has no counterpart and is left out; an
/// interval without a seconds field has fractional precision 0.
pub fn canonical_record_type(types: &[J], i: usize) -> Result<J, String> {
    canonical_entry(types, i, i + 1)
}

fn canonical_entry(types: &[J], i: usize, bound: usize) -> Result<J, String> {
    if i >= bound {
        return Err(format!("type index {i} is not an earlier entry"));
    }
    let e = types
        .get(i)
        .and_then(J::as_object)
        .ok_or_else(|| format!("types[{i}]: not an object"))?;
    let mut out = Map::new();
    for (k, v) in e {
        match k.as_str() {
            "text" => {}
            "metas" => {
                let flags: Map<String, J> = v
                    .as_object()
                    .ok_or("metas: not an object")?
                    .iter()
                    .filter(|(m, f)| *m != "CONTAINS_EXCLUDED_FIELD" && f.as_bool() == Some(true))
                    .map(|(m, f)| (m.clone(), f.clone()))
                    .collect();
                if !flags.is_empty() {
                    out.insert(k.clone(), J::Object(flags));
                }
            }
            "element" | "key" | "value" => {
                let j = v.as_u64().ok_or("type index")? as usize;
                out.insert(k.clone(), canonical_entry(types, j, i)?);
            }
            "fields" => {
                let mut fs = Vec::new();
                for f in v.as_array().ok_or("fields")? {
                    let pair = f.as_array().ok_or("field")?;
                    let j = pair.get(1).and_then(J::as_u64).ok_or("field type")? as usize;
                    fs.push(J::Array(vec![
                        pair[0].clone(),
                        canonical_entry(types, j, i)?,
                    ]));
                }
                out.insert(k.clone(), J::Array(fs));
            }
            _ => {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    if out.get("code").and_then(J::as_str) == Some("VARIANT") {
        let t = e.get("text").and_then(J::as_str).unwrap_or_default();
        let enc = t.strip_prefix("VARIANT(").and_then(|r| r.strip_suffix(')'));
        out.insert(
            "encoding".into(),
            enc.map_or(J::Null, |e| J::String(e.into())),
        );
    }
    // partiql-types stores no fractional precision without a seconds field (it keeps the flag).
    if out.get("code").and_then(J::as_str) == Some("INTERVAL_DT")
        && !matches!(
            out.get("interval").and_then(J::as_u64),
            Some(5 | 9 | 11 | 12)
        )
    {
        out.insert("fractional_precision".into(), J::from(0));
    }
    Ok(J::Object(out))
}

/// A shape in the canonical form of [`canonical_record_type`]: the inverse of
/// the deserializer's type mapping. A shape the mapping never produces (an
/// `AnyOf`, say) comes out as an `unmapped` entry, which never equals a record type.
pub fn canonical_shape(shape: &PartiqlShape) -> J {
    let st = match shape {
        PartiqlShape::Dynamic => return json_obj([("code", J::from("DYNAMIC"))]),
        PartiqlShape::Undefined => return json_obj([("code", J::from("UNKNOWN"))]),
        PartiqlShape::Static(st) => st,
        other => return json_obj([("unmapped", J::from(format!("{other:?}")))]),
    };
    let n = |v: usize| J::from(v as u64);
    let mut out: Vec<(&str, J)> = match st.ty() {
        Static::Bool => vec![("code", "BOOL".into())],
        Static::Int8 => vec![("code", "TINYINT".into())],
        Static::Int16 => vec![("code", "SMALLINT".into())],
        Static::Int32 => vec![("code", "INTEGER".into())],
        Static::Int64 => vec![("code", "BIGINT".into())],
        Static::NumericP(p, s) => vec![
            ("code", "NUMERIC".into()),
            ("precision", n(*p)),
            ("scale", n(*s)),
        ],
        Static::DecimalP(p, s) => vec![
            ("code", "DECIMAL".into()),
            ("precision", n(*p)),
            ("scale", n(*s)),
        ],
        Static::Float32 => vec![("code", "REAL".into())],
        Static::Float64 => vec![("code", "DOUBLE".into())],
        Static::StringFixed(l) => vec![("code", "CHAR".into()), ("length", n(*l))],
        Static::StringVarying(l) => vec![("code", "VARCHAR".into()), ("length", n(*l))],
        Static::String => vec![("code", "STRING".into())],
        Static::Blob(l) => vec![("code", "BLOB".into()), ("length", n(*l))],
        Static::Clob(l) => vec![("code", "CLOB".into()), ("length", n(*l))],
        Static::Date => vec![("code", "DATE".into())],
        Static::Time(p) => vec![("code", "TIME".into()), ("precision", n(*p))],
        Static::TimeTz(p) => vec![("code", "TIMEZ".into()), ("precision", n(*p))],
        Static::Timestamp(p) => vec![("code", "TIMESTAMP".into()), ("precision", n(*p))],
        Static::TimestampTz(p) => vec![("code", "TIMESTAMPZ".into()), ("precision", n(*p))],
        Static::Array(a) => vec![
            ("code", "ARRAY".into()),
            ("element", canonical_shape(a.element_type())),
        ],
        Static::Bag(a) => vec![
            ("code", "BAG".into()),
            ("element", canonical_shape(a.element_type())),
        ],
        // Exactly a row as `StructType::new_row` builds it; any other constraint set is unmapped.
        Static::Struct(s) if *s == StructType::new_row(s.fields().cloned()) => vec![
            ("code", "ROW".into()),
            (
                "fields",
                J::Array(
                    s.fields()
                        .map(|f| {
                            // The records' row fields are all required; an optional one is
                            // marked so that it differs.
                            let mut v = vec![J::from(f.name()), canonical_shape(f.ty())];
                            if f.is_optional() {
                                v.push(J::from("optional"));
                            }
                            J::Array(v)
                        })
                        .collect(),
                ),
            ),
        ],
        Static::Struct(s) if *s == StructType::new_any() => vec![("code", "STRUCT".into())],
        Static::Map(m) => vec![
            ("code", "MAP".into()),
            ("key", canonical_shape(m.key_type())),
            ("value", canonical_shape(m.value_type())),
        ],
        Static::Interval(i) => {
            let (code, q) = match i.qualifier() {
                IntervalQualifier::Year => ("INTERVAL_YM", 0),
                IntervalQualifier::Month => ("INTERVAL_YM", 1),
                IntervalQualifier::YearToMonth => ("INTERVAL_YM", 6),
                IntervalQualifier::Day => ("INTERVAL_DT", 2),
                IntervalQualifier::Hour => ("INTERVAL_DT", 3),
                IntervalQualifier::Minute => ("INTERVAL_DT", 4),
                IntervalQualifier::Second => ("INTERVAL_DT", 5),
                IntervalQualifier::DayToHour => ("INTERVAL_DT", 7),
                IntervalQualifier::DayToMinute => ("INTERVAL_DT", 8),
                IntervalQualifier::DayToSecond => ("INTERVAL_DT", 9),
                IntervalQualifier::HourToMinute => ("INTERVAL_DT", 10),
                IntervalQualifier::HourToSecond => ("INTERVAL_DT", 11),
                IntervalQualifier::MinuteToSecond => ("INTERVAL_DT", 12),
                other => return json_obj([("unmapped", J::from(format!("{other:?}")))]),
            };
            let mut v = vec![
                ("code", code.into()),
                ("interval", J::from(q)),
                ("precision", n(i.precision())),
            ];
            if code == "INTERVAL_DT" {
                v.push(("fractional_precision", n(i.fractional_precision())));
            }
            v
        }
        Static::Variant(v) => vec![
            ("code", "VARIANT".into()),
            ("encoding", J::from(v.encoding())),
        ],
        Static::Json => vec![("code", "JSON".into())],
        other => vec![("unmapped", J::from(format!("{other:?}")))],
    };
    let p = st.params();
    let flags: Vec<(&str, J)> = [
        (
            "UNSPECIFIED_FRACTIONAL_PRECISION",
            p.unspecified_fractional_precision,
        ),
        ("UNSPECIFIED_LENGTH", p.unspecified_length),
        ("UNSPECIFIED_PRECISION", p.unspecified_precision),
        ("UNSPECIFIED_SCALE", p.unspecified_scale),
    ]
    .into_iter()
    .filter(|(_, on)| *on)
    .map(|(k, _)| (k, J::Bool(true)))
    .collect();
    if !flags.is_empty() {
        out.push(("metas", json_obj(flags)));
    }
    if !st.is_nullable() {
        out.push(("not_nullable", J::Bool(true)));
    }
    json_obj(out)
}

pub(crate) fn json_obj<'a>(kv: impl IntoIterator<Item = (&'a str, J)>) -> J {
    J::Object(kv.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

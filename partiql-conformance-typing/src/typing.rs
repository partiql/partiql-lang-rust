//! The shared typing tests of `partiql-tests` (its `partiql-tests-typing` directory): the
//! catalogs, the cases, and a runner that holds a typer to the cases' result types.
//!
//! - catalogs (`catalogs/*.ion`): each document holds `catalog::{name, tables: [{path, type,
//!   ambiguous?}]}`, every table type written in the format's type syntax, already resolved;
//! - cases (`cases/**.ion`): `{name, statement, session: {catalog, path?}, assert}`, where
//!   `assert` is `{result: TypeCheckSuccess, type}` or `{result: TypeCheckFail, ..}`, possibly
//!   nested in lists that group them;
//! - types: see `typing-schema.isl` and the README there. A type is compared exactly, except
//!   that a parameter the statement left out (listed in `unspecified`) whose default SQL leaves
//!   to the implementation (`decimal` and `numeric` precision, `varchar`, `blob` and `clob`
//!   length, `float` precision) is not compared.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ion_rs::{Element, IonType, Struct};
use partiql_catalog::typed::{Name, Namespace, Session, Table, TypedCatalog};
use partiql_types::{ArrayType, BagType, MapType, PartiqlShape, Static, StructField, StructType};
use serde_json::{Map, Value as J};

use crate::catalog::FixtureCatalog;
use crate::golden::{err, walk, Error};
use crate::ir::canonical_shape;
use crate::ledger;
use crate::runner::CASE_FILTER_VAR;

/// The typing format version this runner reads (`typing_format_version` in the schema).
pub const FORMAT_VERSION: i64 = 1;

/// Types nest at most this deep (the format's bound).
const MAX_DEPTH: usize = 32;

/// `partiql-tests-typing` in the `partiql-tests` submodule.
pub fn typing_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../partiql-conformance-tests/partiql-tests/partiql-tests-typing")
}

/// Checks that the schema under `root` is the format version this runner reads.
pub fn check_version(root: &Path) -> Result<(), Error> {
    let p = root.join("typing-schema.isl");
    let bytes = fs::read(&p).map_err(|e| err(format!("read {}: {e}", p.display())))?;
    let doc = Element::read_all(bytes).map_err(|e| err(format!("{}: {e}", p.display())))?;
    let version = doc
        .elements()
        .find(|e| e.annotations().contains("schema_header"))
        .and_then(Element::as_struct)
        .and_then(|s| s.get("typing_format_version"))
        .and_then(Element::as_i64);
    match version {
        Some(FORMAT_VERSION) => Ok(()),
        v => Err(err(format!(
            "{}: typing_format_version {v:?}, this runner reads {FORMAT_VERSION}",
            p.display()
        ))),
    }
}

fn text<'a>(e: &'a Element, what: &str) -> Result<&'a str, Error> {
    e.as_text()
        .ok_or_else(|| err(format!("{what}: not a string or symbol")))
}

fn count(e: Option<&Element>, what: &str) -> Result<usize, Error> {
    e.and_then(Element::as_usize)
        .ok_or_else(|| err(format!("{what}: not a non-negative integer")))
}

fn as_struct<'a>(e: &'a Element, what: &str) -> Result<&'a Struct, Error> {
    if !e.annotations().is_empty() {
        return Err(err(format!("{what}: unexpected annotations")));
    }
    e.as_struct()
        .ok_or_else(|| err(format!("{what}: not a struct")))
}

/// Checks that `s` has only the fields in `allowed`, each at most once.
fn closed(s: &Struct, allowed: &[&str], what: &str) -> Result<(), Error> {
    let mut seen = BTreeSet::new();
    for (k, _) in s.fields() {
        let k = k.text().unwrap_or_default();
        if !allowed.contains(&k) {
            return Err(err(format!("{what}: unknown field `{k}`")));
        }
        if !seen.insert(k.to_string()) {
            return Err(err(format!("{what}: repeated field `{k}`")));
        }
    }
    Ok(())
}

fn req<'a>(s: &'a Struct, k: &str, what: &str) -> Result<&'a Element, Error> {
    s.get(k)
        .ok_or_else(|| err(format!("{what}: missing `{k}`")))
}

/// The parameters a type lists in `unspecified`.
fn unspecified(s: &Struct, what: &str) -> Result<BTreeSet<String>, Error> {
    let mut out = BTreeSet::new();
    if let Some(u) = s.get("unspecified") {
        let u = u
            .as_sequence()
            .ok_or_else(|| err(format!("{what}.unspecified: not a list")))?;
        for p in u.elements() {
            if !out.insert(text(p, what)?.to_string()) {
                return Err(err(format!("{what}.unspecified: repeated entry")));
            }
        }
    }
    Ok(out)
}

fn obj<const N: usize>(entries: [(&str, J); N]) -> J {
    J::Object(
        entries
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect::<Map<_, _>>(),
    )
}

/// A format type in the canonical form of [`canonical_shape`], without unspecified-parameter
/// flags. A parameter that is not compared is left out and named in an `exempt` list.
pub fn canonical(e: &Element, what: &str) -> Result<J, Error> {
    canonical_at(e, what, 1)
}

fn canonical_at(e: &Element, what: &str, depth: usize) -> Result<J, Error> {
    if depth > MAX_DEPTH {
        return Err(err(format!("{what}: nests deeper than {MAX_DEPTH}")));
    }
    if e.ion_type() == IonType::Symbol {
        if !e.annotations().is_empty() {
            return Err(err(format!("{what}: unexpected annotations")));
        }
        let code = match text(e, what)? {
            "dynamic" => "DYNAMIC",
            "unknown" => "UNKNOWN",
            "bool" => "BOOL",
            "tinyint" => "TINYINT",
            "smallint" => "SMALLINT",
            "integer" => "INTEGER",
            "bigint" => "BIGINT",
            "real" => "REAL",
            "double" => "DOUBLE",
            "string" => "STRING",
            "date" => "DATE",
            "struct" => "STRUCT",
            other => return Err(err(format!("{what}: unknown type `{other}`"))),
        };
        return Ok(obj([("code", J::from(code))]));
    }
    let s = as_struct(e, what)?;
    let ty = text(req(s, "type", what)?, what)?;
    let n = |k: &str| -> Result<J, Error> {
        Ok(J::from(count(s.get(k), &format!("{what}.{k}"))? as u64))
    };
    let un = unspecified(s, what)?;
    let allow_unspecified = |params: &[&str]| -> Result<(), Error> {
        match un.iter().find(|p| !params.contains(&p.as_str())) {
            Some(p) => Err(err(format!("{what}: `{p}` is not a parameter of `{ty}`"))),
            None => Ok(()),
        }
    };
    // `(code, entries, the parameters exempt from comparison when unspecified)`.
    let (code, mut out, exempt): (&str, Vec<(&str, J)>, &[&str]) = match ty {
        "decimal" | "numeric" => {
            closed(s, &["type", "precision", "scale", "unspecified"], what)?;
            allow_unspecified(&["precision", "scale"])?;
            let code = if ty == "decimal" {
                "DECIMAL"
            } else {
                "NUMERIC"
            };
            (
                code,
                vec![("precision", n("precision")?), ("scale", n("scale")?)],
                &["precision"],
            )
        }
        "float" => {
            closed(s, &["type", "precision", "unspecified"], what)?;
            allow_unspecified(&["precision"])?;
            (
                "FLOAT",
                vec![("precision", n("precision")?)],
                &["precision"],
            )
        }
        "char" | "varchar" | "blob" | "clob" => {
            closed(s, &["type", "length", "unspecified"], what)?;
            allow_unspecified(&["length"])?;
            let (code, exempt): (&str, &[&str]) = match ty {
                "char" => ("CHAR", &[]),
                "varchar" => ("VARCHAR", &["length"]),
                "blob" => ("BLOB", &["length"]),
                _ => ("CLOB", &["length"]),
            };
            (code, vec![("length", n("length")?)], exempt)
        }
        "time" | "time_tz" | "timestamp" | "timestamp_tz" => {
            closed(s, &["type", "precision", "unspecified"], what)?;
            allow_unspecified(&["precision"])?;
            let code = match ty {
                "time" => "TIME",
                "time_tz" => "TIMEZ",
                "timestamp" => "TIMESTAMP",
                _ => "TIMESTAMPZ",
            };
            (code, vec![("precision", n("precision")?)], &[])
        }
        "array" | "bag" => {
            closed(s, &["type", "element"], what)?;
            let el = canonical_at(
                req(s, "element", what)?,
                &format!("{what}.element"),
                depth + 1,
            )?;
            let code = if ty == "array" { "ARRAY" } else { "BAG" };
            (code, vec![("element", el)], &[])
        }
        "map" => {
            closed(s, &["type", "key", "value"], what)?;
            let k = canonical_at(req(s, "key", what)?, &format!("{what}.key"), depth + 1)?;
            let v = canonical_at(req(s, "value", what)?, &format!("{what}.value"), depth + 1)?;
            ("MAP", vec![("key", k), ("value", v)], &[])
        }
        "row" => {
            closed(s, &["type", "fields"], what)?;
            let fields = req(s, "fields", what)?
                .as_sequence()
                .ok_or_else(|| err(format!("{what}.fields: not a list")))?;
            let mut fs = Vec::new();
            for (i, f) in fields.elements().enumerate() {
                let at = format!("{what}.fields[{i}]");
                let f = as_struct(f, &at)?;
                closed(f, &["name", "type"], &at)?;
                let name = req(f, "name", &at)?
                    .as_string()
                    .ok_or_else(|| err(format!("{at}.name: not a string")))?;
                let t = canonical_at(req(f, "type", &at)?, &format!("{at}.type"), depth + 1)?;
                fs.push(J::Array(vec![J::from(name), t]));
            }
            ("ROW", vec![("fields", J::Array(fs))], &[])
        }
        "interval" => {
            closed(
                s,
                &[
                    "type",
                    "qualifier",
                    "precision",
                    "fractional_precision",
                    "unspecified",
                ],
                what,
            )?;
            let q = text(req(s, "qualifier", what)?, what)?;
            let (code, q, seconds) = match q {
                "year" => ("INTERVAL_YM", 0, false),
                "month" => ("INTERVAL_YM", 1, false),
                "year_to_month" => ("INTERVAL_YM", 6, false),
                "day" => ("INTERVAL_DT", 2, false),
                "hour" => ("INTERVAL_DT", 3, false),
                "minute" => ("INTERVAL_DT", 4, false),
                "second" => ("INTERVAL_DT", 5, true),
                "day_to_hour" => ("INTERVAL_DT", 7, false),
                "day_to_minute" => ("INTERVAL_DT", 8, false),
                "day_to_second" => ("INTERVAL_DT", 9, true),
                "hour_to_minute" => ("INTERVAL_DT", 10, false),
                "hour_to_second" => ("INTERVAL_DT", 11, true),
                "minute_to_second" => ("INTERVAL_DT", 12, true),
                other => return Err(err(format!("{what}: unknown qualifier `{other}`"))),
            };
            let mut v = vec![("interval", J::from(q)), ("precision", n("precision")?)];
            match (seconds, s.get("fractional_precision")) {
                (true, Some(_)) => {
                    allow_unspecified(&["precision", "fractional_precision"])?;
                    v.push(("fractional_precision", n("fractional_precision")?));
                }
                (false, None) => {
                    allow_unspecified(&["precision"])?;
                    // As partiql-types holds it: no fractional precision without seconds.
                    if code == "INTERVAL_DT" {
                        v.push(("fractional_precision", J::from(0)));
                    }
                }
                (true, None) => return Err(err(format!("{what}: missing `fractional_precision`"))),
                (false, Some(_)) => {
                    return Err(err(format!(
                        "{what}: `fractional_precision` without a seconds field"
                    )))
                }
            }
            (code, v, &[])
        }
        "variant" => {
            closed(s, &["type", "encoding"], what)?;
            let enc = req(s, "encoding", what)?
                .as_string()
                .ok_or_else(|| err(format!("{what}.encoding: not a string")))?;
            ("VARIANT", vec![("encoding", J::from(enc))], &[])
        }
        other => return Err(err(format!("{what}: unknown type `{other}`"))),
    };
    let exempt: Vec<&str> = exempt.iter().copied().filter(|p| un.contains(*p)).collect();
    out.retain(|(k, _)| !exempt.contains(k));
    out.insert(0, ("code", J::from(code)));
    let mut m: Map<String, J> = out.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
    if !exempt.is_empty() {
        m.insert(
            "exempt".to_string(),
            J::Array(exempt.into_iter().map(J::from).collect()),
        );
    }
    Ok(J::Object(m))
}

/// Whether a produced type, in the canonical form of [`canonical_shape`], is the expected one
/// ([`canonical`]): equal, ignoring unspecified-parameter flags, the parameters the expected type
/// exempts, and what the format leaves out of a type: nullability (`not_nullable`) and whether a
/// row field may be absent (the `optional` marker).
pub fn type_matches(want: &J, got: &J) -> bool {
    match (want, got) {
        (J::Object(w), J::Object(g)) => {
            let exempt: Vec<&str> = w
                .get("exempt")
                .and_then(J::as_array)
                .map(|a| a.iter().filter_map(J::as_str).collect())
                .unwrap_or_default();
            let wk: BTreeSet<&str> = w
                .keys()
                .map(String::as_str)
                .filter(|k| *k != "exempt")
                .collect();
            let gk: BTreeSet<&str> = g
                .keys()
                .map(String::as_str)
                .filter(|k| *k != "metas" && *k != "not_nullable" && !exempt.contains(k))
                .collect();
            wk == gk && wk.iter().all(|k| type_matches(&w[*k], &g[*k]))
        }
        (J::Array(w), J::Array(g)) => {
            // A row field `[name, type]` matches a produced `[name, type, "optional"]`.
            let g = match g.as_slice() {
                [name, _, J::String(m)] if m == "optional" && name.is_string() => &g[..2],
                _ => g.as_slice(),
            };
            w.len() == g.len() && w.iter().zip(g).all(|(a, b)| type_matches(a, b))
        }
        _ => want == got,
    }
}

/// A catalog table type as a shape. Every kind a table type can be in the format is read except
/// `float`, `interval` and `variant`, which no catalog uses and partiql-types holds otherwise.
pub fn shape(e: &Element, what: &str) -> Result<PartiqlShape, Error> {
    shape_at(e, what, 1)
}

fn shape_at(e: &Element, what: &str, depth: usize) -> Result<PartiqlShape, Error> {
    if depth > MAX_DEPTH {
        return Err(err(format!("{what}: nests deeper than {MAX_DEPTH}")));
    }
    if e.ion_type() == IonType::Symbol {
        if !e.annotations().is_empty() {
            return Err(err(format!("{what}: unexpected annotations")));
        }
        return Ok(match text(e, what)? {
            "dynamic" => PartiqlShape::Dynamic,
            "unknown" => PartiqlShape::Undefined,
            "bool" => PartiqlShape::of(Static::Bool),
            "tinyint" => PartiqlShape::of(Static::Int8),
            "smallint" => PartiqlShape::of(Static::Int16),
            "integer" => PartiqlShape::of(Static::Int32),
            "bigint" => PartiqlShape::of(Static::Int64),
            "real" => PartiqlShape::of(Static::Float32),
            "double" => PartiqlShape::of(Static::Float64),
            "string" => PartiqlShape::of(Static::String),
            "date" => PartiqlShape::of(Static::Date),
            "struct" => PartiqlShape::of(Static::Struct(StructType::new_any())),
            other => return Err(err(format!("{what}: unknown type `{other}`"))),
        });
    }
    let s = as_struct(e, what)?;
    if s.get("unspecified").is_some() {
        return Err(err(format!(
            "{what}: a table type has no unspecified parameter"
        )));
    }
    let n = |k: &str| count(s.get(k), &format!("{what}.{k}"));
    let ty = text(req(s, "type", what)?, what)?;
    let st = match ty {
        "decimal" | "numeric" => {
            closed(s, &["type", "precision", "scale"], what)?;
            let (p, sc) = (n("precision")?, n("scale")?);
            if ty == "decimal" {
                Static::DecimalP(p, sc)
            } else {
                Static::NumericP(p, sc)
            }
        }
        "char" | "varchar" | "blob" | "clob" => {
            closed(s, &["type", "length"], what)?;
            let l = n("length")?;
            match ty {
                "char" => Static::StringFixed(l),
                "varchar" => Static::StringVarying(l),
                "blob" => Static::Blob(l),
                _ => Static::Clob(l),
            }
        }
        "time" | "time_tz" | "timestamp" | "timestamp_tz" => {
            closed(s, &["type", "precision"], what)?;
            let p = n("precision")?;
            match ty {
                "time" => Static::Time(p),
                "time_tz" => Static::TimeTz(p),
                "timestamp" => Static::Timestamp(p),
                _ => Static::TimestampTz(p),
            }
        }
        "array" | "bag" => {
            closed(s, &["type", "element"], what)?;
            let el = shape_at(
                req(s, "element", what)?,
                &format!("{what}.element"),
                depth + 1,
            )?;
            if ty == "array" {
                Static::Array(ArrayType::new(Box::new(el)))
            } else {
                Static::Bag(BagType::new(Box::new(el)))
            }
        }
        "map" => {
            closed(s, &["type", "key", "value"], what)?;
            let k = shape_at(req(s, "key", what)?, &format!("{what}.key"), depth + 1)?;
            let v = shape_at(req(s, "value", what)?, &format!("{what}.value"), depth + 1)?;
            Static::Map(MapType::new(k, v).map_err(|e| err(format!("{what}: {e:?}")))?)
        }
        "row" => {
            closed(s, &["type", "fields"], what)?;
            let fields = req(s, "fields", what)?
                .as_sequence()
                .ok_or_else(|| err(format!("{what}.fields: not a list")))?;
            let mut out = Vec::new();
            for (i, f) in fields.elements().enumerate() {
                let at = format!("{what}.fields[{i}]");
                let f = as_struct(f, &at)?;
                closed(f, &["name", "type"], &at)?;
                let name = req(f, "name", &at)?
                    .as_string()
                    .ok_or_else(|| err(format!("{at}.name: not a string")))?;
                let t = shape_at(req(f, "type", &at)?, &format!("{at}.type"), depth + 1)?;
                out.push(StructField::new(name, t));
            }
            Static::Struct(StructType::new_row(out))
        }
        other => {
            return Err(err(format!(
                "{what}: type `{other}` is not read in a catalog table"
            )))
        }
    };
    Ok(PartiqlShape::of(st))
}

/// Reads every catalog document under `root/catalogs`, sorted by name, each catalog's tables in
/// document order. A catalog name or a table path given twice is an error.
pub fn load_catalogs(root: &Path) -> Result<Vec<FixtureCatalog>, Error> {
    let dir = root.join("catalogs");
    let mut files = Vec::new();
    walk(&dir, &dir, &mut files)?;
    let mut out: BTreeMap<String, FixtureCatalog> = BTreeMap::new();
    for f in files.iter().filter(|f| f.ends_with(".ion")) {
        let p = dir.join(f);
        let bytes = fs::read(&p).map_err(|e| err(format!("read {}: {e}", p.display())))?;
        let doc = Element::read_all(bytes).map_err(|e| err(format!("catalogs/{f}: {e}")))?;
        for (i, c) in doc.elements().enumerate() {
            let what = format!("catalogs/{f}[{i}]");
            let annotations: Vec<_> = c.annotations().iter().filter_map(|a| a.text()).collect();
            if annotations != ["catalog"] {
                return Err(err(format!("{what}: not annotated `catalog` alone")));
            }
            let s = c
                .as_struct()
                .ok_or_else(|| err(format!("{what}: not a struct")))?;
            closed(s, &["name", "tables"], &what)?;
            let name = req(s, "name", &what)?
                .as_string()
                .ok_or_else(|| err(format!("{what}.name: not a string")))?
                .to_string();
            let tables = req(s, "tables", &what)?
                .as_sequence()
                .ok_or_else(|| err(format!("{what}.tables: not a list")))?;
            let mut ts: Vec<Table> = Vec::new();
            for (j, t) in tables.elements().enumerate() {
                let at = format!("{what} {name}.tables[{j}]");
                let t = as_struct(t, &at)?;
                closed(t, &["path", "type", "ambiguous"], &at)?;
                let path = req(t, "path", &at)?
                    .as_sequence()
                    .ok_or_else(|| err(format!("{at}.path: not a list")))?
                    .elements()
                    .map(|p| {
                        p.as_string()
                            .map(str::to_string)
                            .ok_or_else(|| err(format!("{at}.path: not a list of strings")))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let tname = Name::of(path).ok_or_else(|| err(format!("{at}: empty path")))?;
                if ts.iter().any(|x| x.name() == &tname) {
                    return Err(err(format!("{at}: table {tname:?} given twice")));
                }
                let ty = shape(req(t, "type", &at)?, &format!("{at}.type"))?;
                ts.push(Table::new(tname, ty));
            }
            if out.contains_key(&name) {
                return Err(err(format!("{what}: catalog {name} given twice")));
            }
            out.insert(name.clone(), FixtureCatalog::new(name, ts));
        }
    }
    Ok(out.into_values().collect())
}

/// What a case asserts.
#[derive(Debug, Clone, PartialEq)]
pub enum Assertion {
    /// Type checking succeeds with this result type ([`canonical`] form).
    Success(J),
    /// Type checking fails.
    Fail,
}

/// One shared typing case.
#[derive(Debug, Clone, PartialEq)]
pub struct Case {
    /// The case's name, unique across the cases.
    pub name: String,
    /// The file it was read from, relative to `cases/`.
    pub file: String,
    /// The statement to type.
    pub statement: String,
    /// The session's current catalog.
    pub catalog: String,
    /// The session's current namespace (empty: the catalog's root).
    pub path: Vec<String>,
    /// What the case asserts.
    pub assertion: Assertion,
}

impl Case {
    /// The case's id in a ledger: its name with each run of whitespace written `_`.
    pub fn id(&self) -> String {
        ledger_id(&self.name)
    }
}

/// `name` with each run of whitespace written `_`, so that it is one ledger token.
pub fn ledger_id(name: &str) -> String {
    name.split_whitespace().collect::<Vec<_>>().join("_")
}

fn case(e: &Element, file: &str, what: &str) -> Result<Case, Error> {
    let s = as_struct(e, what)?;
    closed(s, &["name", "statement", "session", "assert"], what)?;
    let string = |k: &str| -> Result<String, Error> {
        req(s, k, what)?
            .as_string()
            .map(str::to_string)
            .ok_or_else(|| err(format!("{what}.{k}: not a string")))
    };
    let name = string("name")?;
    let what = format!("{what} ({name})");
    let statement = string("statement")?;
    let session = as_struct(req(s, "session", &what)?, &what)?;
    closed(session, &["catalog", "path"], &what)?;
    let catalog = req(session, "catalog", &what)?
        .as_string()
        .ok_or_else(|| err(format!("{what}: session catalog is not a string")))?
        .to_string();
    let path = match session.get("path") {
        None => Vec::new(),
        Some(p) => p
            .as_sequence()
            .ok_or_else(|| err(format!("{what}: session path is not a list")))?
            .elements()
            .map(|x| {
                x.as_string()
                    .map(str::to_string)
                    .ok_or_else(|| err(format!("{what}: session path is not a list of strings")))
            })
            .collect::<Result<_, _>>()?,
    };
    let a = as_struct(req(s, "assert", &what)?, &what)?;
    let assertion = match text(req(a, "result", &what)?, &what)? {
        "TypeCheckSuccess" => {
            closed(a, &["result", "type"], &what)?;
            Assertion::Success(canonical(req(a, "type", &what)?, &format!("{what}.type"))?)
        }
        "TypeCheckFail" => {
            closed(a, &["result", "location", "codes"], &what)?;
            Assertion::Fail
        }
        other => return Err(err(format!("{what}: unknown result `{other}`"))),
    };
    Ok(Case {
        name,
        file: file.to_string(),
        statement,
        catalog,
        path,
        assertion,
    })
}

fn cases_in(e: &Element, file: &str, what: &str, out: &mut Vec<Case>) -> Result<(), Error> {
    match e.ion_type() {
        IonType::List => {
            let items = e.as_sequence().expect("a list");
            if items.is_empty() {
                return Err(err(format!("{what}: an empty group")));
            }
            for (i, x) in items.elements().enumerate() {
                cases_in(x, file, &format!("{what}[{i}]"), out)?;
            }
            Ok(())
        }
        _ => {
            out.push(case(e, file, what)?);
            Ok(())
        }
    }
}

/// Reads every case under `root/cases`, in file and document order. Two cases with the same
/// ledger id ([`Case::id`]) are an error.
pub fn load_cases(root: &Path) -> Result<Vec<Case>, Error> {
    let dir = root.join("cases");
    let mut files = Vec::new();
    walk(&dir, &dir, &mut files)?;
    let mut out = Vec::new();
    for f in files.iter().filter(|f| f.ends_with(".ion")) {
        let p = dir.join(f);
        let bytes = fs::read(&p).map_err(|e| err(format!("read {}: {e}", p.display())))?;
        let doc = Element::read_all(bytes).map_err(|e| err(format!("cases/{f}: {e}")))?;
        for (i, e) in doc.elements().enumerate() {
            cases_in(e, f, &format!("cases/{f}[{i}]"), &mut out)?;
        }
    }
    let mut ids = BTreeSet::new();
    for c in &out {
        // The id must read back from a ledger line as itself (not a comment, no trailing `:`).
        let back = ledger::parse(&c.id())
            .ok()
            .and_then(|m| m.into_keys().next());
        if back.as_deref() != Some(c.id().as_str()) {
            return Err(err(format!(
                "cases/{}: case {:?} has no ledger id that reads back ({:?})",
                c.file,
                c.name,
                c.id()
            )));
        }
        if !ids.insert(c.id()) {
            return Err(err(format!(
                "cases/{}: case id {} given twice",
                c.file,
                c.id()
            )));
        }
    }
    Ok(out)
}

/// The outcome of typing a statement, as a typer under test reports it.
#[derive(Debug, Clone, PartialEq)]
pub enum Typed {
    /// The typer cannot handle the statement (it does not parse, or uses a construct the typer
    /// does not implement); the case fails with this reason, whatever it asserts.
    Unsupported(String),
    /// Type checking ran: the result type (if the statement has one) and the codes of the
    /// errors reported (empty when type checking succeeded).
    Checked {
        /// The statement's result type.
        root: Option<PartiqlShape>,
        /// The codes of the errors reported.
        errors: Vec<String>,
    },
}

/// A typer under test, for the shared cases.
pub trait TypeChecker {
    /// Types `statement` in `session`.
    fn check(&self, statement: &str, session: &Session) -> Typed;
}

/// Holds an outcome to a case's assertion. Returns why it fails.
pub fn verdict(case: &Case, typed: &Typed) -> Result<(), String> {
    let (root, errors) = match typed {
        Typed::Unsupported(why) => return Err(format!("unsupported: {why}")),
        Typed::Checked { root, errors } => (root, errors),
    };
    match &case.assertion {
        Assertion::Fail if errors.is_empty() => {
            Err("type checking succeeded, where it must fail".to_string())
        }
        Assertion::Fail => Ok(()),
        Assertion::Success(_) if !errors.is_empty() => {
            Err(format!("type checking failed: {}", errors.join(", ")))
        }
        Assertion::Success(want) => match root {
            None => Err("no result type".to_string()),
            Some(r) => {
                let got = canonical_shape(r);
                if type_matches(want, &got) {
                    Ok(())
                } else {
                    Err(format!("result type differs: want {want}, got {got}"))
                }
            }
        },
    }
}

/// The session a case is typed in, over `catalogs`.
pub fn session(case: &Case, catalogs: &[Arc<dyn TypedCatalog>]) -> Result<Session, Error> {
    Session::builder()
        .catalog(case.catalog.clone())
        .namespace(Namespace::of(case.path.iter().cloned()))
        .catalogs(catalogs.iter().cloned())
        .build()
        .map_err(|e| err(format!("{}: session: {e:?}", case.name)))
}

/// Runs `checker` over the cases whose ids contain `filter` (all when `None`). Returns each
/// case's outcome by id.
pub fn run(
    cases: &[Case],
    catalogs: &[Arc<dyn TypedCatalog>],
    checker: &dyn TypeChecker,
    filter: Option<&str>,
) -> Result<BTreeMap<String, Result<(), String>>, Error> {
    let mut out = BTreeMap::new();
    for c in cases {
        let id = c.id();
        if filter.is_some_and(|f| !id.contains(f)) {
            continue;
        }
        let s = session(c, catalogs)?;
        out.insert(id, verdict(c, &checker.check(&c.statement, &s)));
    }
    Ok(out)
}

/// The pass list of the shared cases.
pub fn pass_list_path() -> PathBuf {
    ledger::ledger_root().join("cases.txt")
}

/// The pending list of the shared cases: those the typer does not pass yet, with the reason.
pub fn pending_list_path() -> PathBuf {
    ledger::ledger_root().join("cases-pending.txt")
}

/// Runs `checker` over the shared cases (honouring [`CASE_FILTER_VAR`]) and holds the outcomes
/// to the pass list ([`ledger::ratchet`]) and the pending list ([`ledger::pending`]). Returns
/// the number of cases run and passing.
pub fn check_cases(checker: &dyn TypeChecker) -> Result<(usize, usize), String> {
    let root = typing_root();
    let e = |e: Error| e.to_string();
    check_version(&root).map_err(e)?;
    let cases = load_cases(&root).map_err(e)?;
    let catalogs: Vec<Arc<dyn TypedCatalog>> = load_catalogs(&root)
        .map_err(e)?
        .into_iter()
        .map(|c| Arc::new(c) as Arc<dyn TypedCatalog>)
        .collect();
    let filter = std::env::var(CASE_FILTER_VAR).ok();
    let outcomes = run(&cases, &catalogs, checker, filter.as_deref()).map_err(e)?;
    let listed = ledger::read(&pass_list_path()).map_err(e)?;
    let pending = ledger::read(&pending_list_path()).map_err(e)?;
    let known: BTreeSet<String> = cases.iter().map(Case::id).collect();
    let run: BTreeSet<String> = outcomes.keys().cloned().collect();
    let passing: BTreeSet<String> = outcomes
        .iter()
        .filter(|(_, o)| o.is_ok())
        .map(|(id, _)| id.clone())
        .collect();
    let mut differences = Vec::new();
    if let Err(p) = ledger::ratchet(&listed, &known, &run, &passing) {
        differences.extend(p);
    }
    if let Err(p) = ledger::pending(&pending, &listed, &known, &run, &passing) {
        differences.extend(p);
    }
    if !differences.is_empty() {
        let mut msg = "cases ledger:\n".to_string();
        for (id, what) in differences {
            msg.push_str(&format!("  {id}: {what}"));
            if let Some(Err(why)) = outcomes.get(&id) {
                msg.push_str(&format!(" ({why})"));
            }
            msg.push('\n');
        }
        return Err(msg);
    }
    Ok((run.len(), passing.len()))
}

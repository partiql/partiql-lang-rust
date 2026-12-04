//! The comparator: a produced plan and its problems against a golden record.
//!
//! A plan is compared as trees ([`partiql_ir::tree`] against the record's `plan`) on node kind,
//! child roles in order, each node's type, and the key attributes: names (path symbols and
//! keys, tables, routines), variable scope and offset, routine parameter and return types, cast
//! targets, literal values, and the flags and enum attributes of [`COMPARED_ATTRS`]. Types are
//! compared in the canonical form of [`crate::ir::canonical_shape`], so a dropped
//! unspecified-precision flag, a ROW against a STRUCT, reordered row fields or a decimal of
//! another precision all differ. Not compared: a routine's `specific` name (the reference does
//! not expose one), and a `RexError`'s type (it is always DYNAMIC; the reference types some
//! UNKNOWN).
//!
//! Problems compare as a multiset on (code, severity, location), as the reference suite's own
//! assertion does; kind and properties are not compared.

use std::collections::BTreeMap;

use partiql_ir::{Action, Plan, RexOp, Source, TreeNode};
use partiql_types::PartiqlShape;
use partiql_value::{DateTime, Value};
use serde_json::Value as J;

use crate::golden::{ExpectedProblems, Location, Problem, Record};
use crate::ir::{
    canonical_record_type, canonical_shape, date, json_obj, literal, offset, time, BuildError,
    Node, Types,
};

/// Attributes compared as text between a record and `partiql_ir::tree` of its
/// plan: numbers, booleans and enum names, which both sides spell alike up to
/// case.
pub const COMPARED_ATTRS: [&str; 16] = [
    "version",
    "ignore_nulls",
    "scope",
    "offset",
    "all",
    "scalar",
    "distinct",
    "join_type",
    "order",
    "nulls",
    "index",
    "catalog_id",
    "table_id",
    "test",
    "comparison",
    "quantifier",
];

/// Name attributes `partiql_ir::tree` spells with `name_text`, by node kind.
const NAME_ATTRS: [(&str, &str); 7] = [
    ("RexPathSymbol", "symbol"),
    ("Exclusion.StructSymbol", "symbol"),
    ("Exclusion.StructKey", "key"),
    ("RexDispatch", "name"),
    ("WithListElement", "name"),
    ("WindowFunctionNode", "name"),
    ("RelWindow", "name"),
];

/// The parts of `partiql_ir`'s spelling of a qualified name (each part a Rust string literal,
/// joined by `.`), each still quoted and escaped; `None` when the text is not such a spelling.
fn split_qualified(text: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let b = text.as_bytes();
    let mut i = 0;
    loop {
        if b.get(i) != Some(&b'"') {
            return None;
        }
        let start = i;
        i += 1;
        loop {
            match b.get(i)? {
                b'\\' => i += 2,
                b'"' => break,
                _ => i += 1,
            }
        }
        i += 1;
        out.push(text.get(start..i)?.to_string());
        match b.get(i) {
            None => return Some(out),
            Some(b'.') => i += 1,
            Some(_) => return None,
        }
    }
}

fn attr_text(v: &J) -> Option<String> {
    match v {
        J::Bool(b) => Some(b.to_string()),
        J::Number(n) => Some(n.to_string()),
        J::String(s) => Some(s.clone()),
        _ => None,
    }
}

/// Checks every entry of the record's `types` against [`canonical_shape`] of
/// the shape [`crate::ir`] builds for it. Returns the first difference.
pub fn types(record: &Record) -> Result<(), String> {
    let o = record.raw.as_object().ok_or("record: not an object")?;
    let types = o.get("types").and_then(J::as_array).ok_or("types")?;
    let built = Types::new(o).map_err(|e| e.to_string())?;
    for (i, shape) in built.shapes.iter().enumerate() {
        let want = canonical_record_type(types, i)?;
        let got = canonical_shape(shape);
        if want != got {
            return Err(format!("types[{i}]: record {want} vs built {got}"));
        }
    }
    Ok(())
}

/// Checks that `tree` (`partiql_ir::tree` of a plan) has
/// the record's shape: the same node kinds; the same child roles in the same
/// order; equal node types (canonical form; a RexError is DYNAMIC); equal
/// shape attributes (cast targets, map key and value types, routine
/// parameters and returns); equal [`COMPARED_ATTRS`], name attributes, table
/// and routine names (a table's without its catalog, which the reference does
/// not record); and literal values equal to the record's. A routine's
/// parameter count must match, and a text attribute the comparator does not
/// know (a window's binding names, say, which the records do not carry) is a
/// difference. Returns the first difference.
pub fn plan_tree(record: &Record, tree: &TreeNode<'_>) -> Result<(), String> {
    compare_tree(record, tree, false)
}

/// [`plan_tree`] for a plan built by [`crate::ir::build_plan_substituting`]: a
/// NULL literal stands for a record literal partiql-value cannot hold. For the
/// round trip only; a producer's plan is compared with [`plan_tree`].
pub fn plan_tree_with_substitutes(record: &Record, tree: &TreeNode<'_>) -> Result<(), String> {
    compare_tree(record, tree, true)
}

fn compare_tree(record: &Record, tree: &TreeNode<'_>, substituted: bool) -> Result<(), String> {
    let o = record.raw.as_object().ok_or("record: not an object")?;
    let types = o.get("types").and_then(J::as_array).ok_or("types")?;
    let rel_types = o
        .get("rel_types")
        .and_then(J::as_array)
        .ok_or("rel_types")?;
    let built = Types::new(o).map_err(|e| e.to_string())?;
    let cx = Cx {
        types,
        rel_types,
        built: &built,
        substituted,
    };
    cx.node(o.get("plan").ok_or("plan")?, tree, "")
}

struct Cx<'a> {
    types: &'a [J],
    rel_types: &'a [J],
    built: &'a Types,
    substituted: bool,
}

impl Cx<'_> {
    fn ty(&self, v: &J) -> Result<J, String> {
        let i = v.as_u64().ok_or("type index")? as usize;
        canonical_record_type(self.types, i)
    }

    fn node(&self, record_node: &J, tree: &TreeNode<'_>, path: &str) -> Result<(), String> {
        let n = Node::of(record_node, path).map_err(|e| e.to_string())?;
        let at = format!("{path}/{}", n.kind);
        if n.kind != tree.kind {
            return Err(format!("{path}: kind {} vs {}", n.kind, tree.kind));
        }
        self.node_type(&n, tree, &at)?;
        self.attrs(&n, tree, &at)?;
        let ours: Vec<&str> = n.children.iter().map(|(r, _)| *r).collect();
        let theirs: Vec<&str> = tree.children.iter().map(|(r, _)| r.as_str()).collect();
        if ours != theirs {
            return Err(format!("{at}: children {ours:?} vs {theirs:?}"));
        }
        for ((role, child), (_, t)) in n.children.iter().zip(&tree.children) {
            self.node(child, t, &format!("{at}.{role}"))?;
        }
        Ok(())
    }

    fn node_type(&self, n: &Node<'_>, tree: &TreeNode<'_>, at: &str) -> Result<(), String> {
        match (tree.ty, n.ty) {
            (None, None) => Ok(()),
            (Some(partiql_ir::NodeType::Rex(shape)), Some(t)) => {
                let got = canonical_shape(shape);
                let want = if n.kind == "RexError" {
                    json_obj([("code", J::from("DYNAMIC"))])
                } else {
                    self.ty(t)?
                };
                if got != want {
                    return Err(format!("{at}: type {want} vs {got}"));
                }
                Ok(())
            }
            (Some(partiql_ir::NodeType::Rel(rt)), Some(t)) => {
                let i = t.as_u64().ok_or("rel type index")? as usize;
                let e = self
                    .rel_types
                    .get(i)
                    .and_then(J::as_object)
                    .ok_or("rel type")?;
                let fields = e.get("fields").and_then(J::as_array).ok_or("rel fields")?;
                let ordered = e.get("ordered").and_then(J::as_bool);
                if fields.len() != rt.fields().len() || ordered != Some(rt.is_ordered()) {
                    return Err(format!("{at}: relation type differs"));
                }
                for (f, g) in fields.iter().zip(rt.fields()) {
                    let pair = f.as_array().ok_or("rel field")?;
                    let want = self.ty(pair.get(1).ok_or("rel field type")?)?;
                    if pair[0].as_str() != Some(g.name()) || want != canonical_shape(g.ty()) {
                        return Err(format!("{at}: relation field {} differs", g.name()));
                    }
                }
                Ok(())
            }
            _ => Err(format!("{at}: one side has a type, the other not")),
        }
    }

    fn attrs(&self, n: &Node<'_>, tree: &TreeNode<'_>, at: &str) -> Result<(), String> {
        let theirs_text = |k: &str| {
            tree.attrs
                .iter()
                .find(|(a, _)| a == k)
                .map(|(_, a)| match a {
                    partiql_ir::Attr::Text(t) => t.clone(),
                    other => format!("{other:?}"),
                })
        };
        for k in COMPARED_ATTRS {
            let ours = n.opt_attr(k).and_then(attr_text);
            let theirs = theirs_text(k);
            // Enum names differ only in case between the two spellings (`INNER` / `Inner`).
            if ours.as_deref().map(str::to_ascii_lowercase)
                != theirs.as_deref().map(str::to_ascii_lowercase)
            {
                return Err(format!("{at}: attribute {k} {ours:?} vs {theirs:?}"));
            }
        }
        for (kind, k) in NAME_ATTRS {
            if n.kind == kind {
                let ours = n.opt_attr(k).and_then(J::as_str).map(partiql_ir::name_text);
                if ours != theirs_text(k) {
                    return Err(format!("{at}: {k} {ours:?} vs {:?}", theirs_text(k)));
                }
            }
        }
        let parts = |v: Option<&J>| -> Vec<String> {
            v.and_then(J::as_array)
                .map(|a| a.iter().filter_map(J::as_str).map(str::to_string).collect())
                .unwrap_or_default()
        };
        if n.kind == "RexTable" {
            // The reference plan names a table without its catalog (a query may scan a table
            // of a catalog other than the session's), so the catalog is not compared.
            let want = parts(n.opt_attr("table"));
            let got = match tree.source {
                Some(Source::Rex(rex)) => match rex.op() {
                    RexOp::Table { table, .. } => Some(
                        table
                            .namespace()
                            .iter()
                            .cloned()
                            .chain(std::iter::once(table.name().to_string()))
                            .collect::<Vec<_>>(),
                    ),
                    _ => None,
                },
                _ => None,
            };
            if got.as_ref() != Some(&want) {
                return Err(format!("{at}: table {want:?} vs {got:?}"));
            }
        }
        if n.kind == "RoutineRef" {
            // A dispatch candidate in the records has only a name: no catalog, path or return
            // type. What the record does not say is not compared.
            let name = n.opt_attr("name").and_then(J::as_str).unwrap_or_default();
            let got = theirs_text("name").as_deref().and_then(split_qualified);
            let Some(got) = got else {
                return Err(format!("{at}: routine name {:?}", theirs_text("name")));
            };
            let quoted = |s: &str| format!("{s:?}");
            let ok = match (
                n.opt_attr("catalog").and_then(J::as_str),
                n.opt_attr("path"),
            ) {
                (Some(cat), Some(_)) => {
                    let mut all = vec![quoted(cat)];
                    all.extend(parts(n.opt_attr("path")).iter().map(|p| quoted(p)));
                    got == all
                }
                (Some(cat), None) => {
                    got.first() == Some(&quoted(cat)) && got.last() == Some(&quoted(name))
                }
                (None, Some(_)) => {
                    let want: Vec<String> = parts(n.opt_attr("path"))
                        .iter()
                        .map(|p| quoted(p))
                        .collect();
                    got.len() == want.len() + 1 && got[1..] == want[..]
                }
                (None, None) => got.len() >= 2 && got.last() == Some(&quoted(name)),
            };
            if !ok {
                return Err(format!(
                    "{at}: routine {name:?} (catalog {:?}, path {:?}) vs {got:?}",
                    n.opt_attr("catalog"),
                    n.opt_attr("path")
                ));
            }
        }
        for (k, a) in &tree.attrs {
            match a {
                partiql_ir::Attr::Shape(shape) => {
                    let ours = match k.strip_prefix("params[").and_then(|r| r.strip_suffix(']')) {
                        Some(i) => {
                            let i: usize = i.parse().map_err(|_| format!("{at}: {k}"))?;
                            n.opt_attr("params").and_then(|p| p.get(i))
                        }
                        None => n.opt_attr(k),
                    };
                    let want = match ours {
                        Some(t) => self.ty(t)?,
                        // A dispatch candidate carries no return type: not compared.
                        None if k == "returns" && n.kind == "RoutineRef" => continue,
                        None => return Err(format!("{at}: record has no {k}")),
                    };
                    let got = canonical_shape(shape);
                    if want != got {
                        return Err(format!("{at}: {k} {want} vs {got}"));
                    }
                }
                partiql_ir::Attr::Value(v) => {
                    let ours = n
                        .opt_attr(k)
                        .ok_or_else(|| format!("{at}: record has no {k}"))?;
                    let want = literal(self.built, ours, at).map_err(|e| e.to_string());
                    match want {
                        Ok(want) if &want == *v => check_literal_json(ours, v, at)?,
                        // A literal substituted by `build_plan_substituting`.
                        Err(e)
                            if self.substituted
                                && e.starts_with("unrepresentable")
                                && matches!(v, Value::Null) => {}
                        other => return Err(format!("{at}: literal {other:?} vs {v:?}")),
                    }
                }
                partiql_ir::Attr::Text(_) => {
                    let base = k.split_once('[').map_or(k.as_str(), |(b, _)| b);
                    let known = COMPARED_ATTRS.contains(&base)
                        || NAME_ATTRS
                            .iter()
                            .any(|(kind, a)| *kind == n.kind && *a == base)
                        || matches!(
                            (n.kind, base),
                            ("RexTable", "table") | ("RoutineRef", "name" | "specific")
                        );
                    if !known {
                        return Err(format!(
                            "{at}: attribute {k} the record has no counterpart for"
                        ));
                    }
                }
                _ => {}
            }
        }
        let tree_params = tree
            .attrs
            .iter()
            .filter(|(k, _)| k.starts_with("params["))
            .count();
        let record_params = n
            .opt_attr("params")
            .and_then(J::as_array)
            .map_or(0, Vec::len);
        if tree_params != record_params {
            return Err(format!("{at}: {record_params} parameters vs {tree_params}"));
        }
        Ok(())
    }
}

/// Re-reads a literal from the record and checks the built value against it
/// part by part (absence, scalars, the components of datetimes, collection
/// items and tuple fields in order), independently of the deserializer's
/// literal mapping, so a wrong or swapped constructor argument shows.
fn check_literal_json(record: &J, v: &Value, at: &str) -> Result<(), String> {
    let mismatch = || Err(format!("{at}: literal {record} vs {v:?}"));
    let o = record.as_object().ok_or("literal")?;
    if o.get("null").and_then(J::as_bool) == Some(true) {
        return if matches!(v, Value::Null) {
            Ok(())
        } else {
            mismatch()
        };
    }
    if o.get("missing").and_then(J::as_bool) == Some(true) {
        return if matches!(v, Value::Missing) {
            Ok(())
        } else {
            mismatch()
        };
    }
    let raw = o.get("v").ok_or("literal without v")?;
    let e = |x: BuildError| x.to_string();
    let ok = match (raw, v) {
        (J::Bool(b), Value::Boolean(c)) => b == c,
        (J::String(t), Value::Integer(i)) => t.parse::<i64>().ok() == Some(*i),
        (J::String(t), Value::Decimal(d)) => d.to_string() == *t,
        // REAL literals widen to f64 exactly; compare through the record's own precision.
        (J::String(t), Value::Real(f)) => {
            t.parse::<f64>().ok().map(|x| x.to_bits()) == Some(f.0.to_bits())
                || t.parse::<f32>().ok().map(|x| f64::from(x).to_bits()) == Some(f.0.to_bits())
        }
        (J::String(t), Value::String(s)) => s.as_str() == t,
        (J::Object(h), Value::Blob(b)) => {
            h.get("hex").and_then(J::as_str)
                == Some(&b.iter().map(|x| format!("{x:02x}")).collect::<String>())
        }
        (J::Object(h), Value::String(s)) if h.contains_key("hex") => {
            h.get("hex").and_then(J::as_str)
                == Some(&s.bytes().map(|x| format!("{x:02x}")).collect::<String>())
        }
        (J::Array(items), Value::List(l)) => {
            items.len() == l.len()
                && items
                    .iter()
                    .zip(l.iter())
                    .try_for_each(|(r, x)| check_literal_json(r, x, at))
                    .is_ok()
        }
        (J::Array(items), Value::Bag(b)) => {
            items.len() == b.len()
                && items
                    .iter()
                    .zip(b.iter())
                    .try_for_each(|(r, x)| check_literal_json(r, x, at))
                    .is_ok()
        }
        (J::Array(fields), Value::Tuple(t)) => {
            fields.len() == t.len()
                && fields.iter().zip(t.pairs()).all(|(f, (name, x))| {
                    f.get(0).and_then(J::as_str) == Some(name.as_str())
                        && f.get(1)
                            .is_some_and(|r| check_literal_json(r, x, at).is_ok())
                })
        }
        (J::String(text), Value::DateTime(dt)) => match &**dt {
            DateTime::Date(d) => {
                date(text, at).map_err(e)? == (d.year(), u8::from(d.month()), d.day())
            }
            DateTime::Time(t) => {
                time(text, at).map_err(e)? == (t.hour(), t.minute(), t.second(), t.nanosecond())
            }
            DateTime::TimeWithTz(t, off) => {
                let (rest, mins) = offset(text, at).map_err(e)?;
                time(&rest, at).map_err(e)? == (t.hour(), t.minute(), t.second(), t.nanosecond())
                    && i32::from(off.whole_minutes()) == mins
            }
            DateTime::Timestamp(ts) => {
                let (d, t) = text.split_once('T').ok_or("timestamp")?;
                date(d, at).map_err(e)? == (ts.year(), u8::from(ts.month()), ts.day())
                    && time(t, at).map_err(e)?
                        == (ts.hour(), ts.minute(), ts.second(), ts.nanosecond())
            }
            DateTime::TimestampWithTz(ts) => {
                let (rest, mins) = offset(text, at).map_err(e)?;
                let (d, t) = rest.split_once('T').ok_or("timestamp")?;
                date(d, at).map_err(e)? == (ts.year(), u8::from(ts.month()), ts.day())
                    && time(t, at).map_err(e)?
                        == (ts.hour(), ts.minute(), ts.second(), ts.nanosecond())
                    && i32::from(ts.offset().whole_minutes()) == mins
            }
            _ => false,
        },
        _ => false,
    };
    if ok {
        Ok(())
    } else {
        mismatch()
    }
}

/// What a producer (a typer under test) returns for one case.
#[derive(Debug, Clone, Default)]
pub struct Output {
    /// The plan, or `None` when the statement did not parse or plan.
    pub plan: Option<Plan>,
    /// The problems reported, in any order.
    pub problems: Vec<Problem>,
}

type ProblemKey<'a> = (&'a str, &'a str, Option<Location>);

fn key(p: &Problem) -> ProblemKey<'_> {
    (&p.code, &p.severity, p.location)
}

fn tally(ps: &[Problem]) -> BTreeMap<ProblemKey<'_>, usize> {
    let mut m = BTreeMap::new();
    for p in ps {
        *m.entry(key(p)).or_default() += 1;
    }
    m
}

/// Checks that `actual` holds the same problems as `expected`, as a multiset on (code,
/// severity, location). Returns the first difference.
pub fn problems(expected: &[Problem], actual: &[Problem]) -> Result<(), String> {
    let (want, got) = (tally(expected), tally(actual));
    for (k, n) in &want {
        let m = got.get(k).copied().unwrap_or(0);
        if m != *n {
            return Err(format!("problem {k:?}: expected {n}, got {m}"));
        }
    }
    for (k, m) in &got {
        if !want.contains_key(k) {
            return Err(format!("problem {k:?}: expected 0, got {m}"));
        }
    }
    Ok(())
}

/// A canonical type without the unspecified-parameter flags, at any depth.
fn without_flags(t: J) -> J {
    match t {
        J::Object(o) => J::Object(
            o.into_iter()
                .filter(|(k, _)| k != "metas")
                .map(|(k, v)| (k, without_flags(v)))
                .collect(),
        ),
        J::Array(a) => J::Array(a.into_iter().map(without_flags).collect()),
        other => other,
    }
}

/// The type of a plan's result: its query's type.
pub fn root_type(plan: &Plan) -> Option<&PartiqlShape> {
    #[allow(unreachable_patterns)]
    match plan.action() {
        Action::Query { rex, .. } => Some(rex.ty()),
        _ => None,
    }
}

/// Checks a typer case's own expectations: the expected root type (canonical form) and the
/// asserted problems (each one among `problems`, or among its warnings). Returns the first
/// difference.
pub fn expectations(
    record: &Record,
    root: Option<&PartiqlShape>,
    problems: &[Problem],
) -> Result<(), String> {
    let Some(e) = &record.expected else {
        return Ok(());
    };
    if let Some(i) = e.root_type {
        // As in the reference suite, the expected type is compared without its
        // unspecified-parameter flags (a case writes `DECIMAL(38, 0)` for a cast to a bare
        // `DECIMAL`); the full comparison of the plan compares them.
        let want = without_flags(canonical_record_type(record.types(), i)?);
        match root.map(|r| without_flags(canonical_shape(r))) {
            Some(got) if got == want => {}
            Some(got) => return Err(format!("root type {want} vs {got}")),
            None => return Err(format!("root type {want} vs no plan")),
        }
    }
    // A warnings assertion lists only WARNING problems (checked on load), so matching on
    // (code, severity, location) finds them among the warnings.
    let listed = match &e.problems {
        Some(ExpectedProblems::Contains(l) | ExpectedProblems::WarningsContain(l)) => l,
        Some(ExpectedProblems::Custom) | None => return Ok(()),
    };
    for p in listed {
        let found = problems.iter().any(|q| key(q) == key(p));
        if !found {
            return Err(format!("expected problem {:?} not reported", key(p)));
        }
    }
    Ok(())
}

/// Checks the catalog of every table `plan` scans, which the reference does not record:
/// the session's catalog if it has a table of that name, otherwise one of the catalogs among
/// `catalogs` that do. A table no catalog holds is a difference. Returns the first.
pub fn table_catalogs(
    record: &Record,
    plan: &Plan,
    catalogs: &[std::sync::Arc<dyn partiql_catalog::typed::TypedCatalog>],
) -> Result<(), String> {
    use partiql_catalog::typed::{Name, Session};
    fn walk<'a>(n: &TreeNode<'a>, out: &mut Vec<&'a partiql_ir::QualifiedName>) {
        if let Some(Source::Rex(rex)) = n.source {
            if let RexOp::Table { table, .. } = rex.op() {
                out.push(table);
            }
        }
        for (_, c) in &n.children {
            walk(c, out);
        }
    }
    let tree = partiql_ir::tree(plan);
    let mut tables = Vec::new();
    walk(&tree, &mut tables);
    let session = Session::empty();
    for t in tables {
        let parts = t
            .namespace()
            .iter()
            .cloned()
            .chain(std::iter::once(t.name().to_string()));
        let Some(name) = Name::of(parts) else {
            return Err(format!("table {t:?}: empty name"));
        };
        let holders: Vec<&str> = catalogs
            .iter()
            .filter(|c| c.get_table(&session, &name).is_some())
            .map(|c| c.name())
            .collect();
        let ok = if holders.contains(&record.catalog.as_str()) {
            t.catalog() == record.catalog
        } else {
            holders.contains(&t.catalog())
        };
        if !ok {
            return Err(format!(
                "table {t:?}: catalog {:?}, but the table is in {holders:?} (session {:?})",
                t.catalog(),
                record.catalog
            ));
        }
    }
    Ok(())
}

/// Compares a producer's output with the golden record: a plan exactly when the reference
/// has one, equal trees ([`plan_tree`]), equal problems ([`problems`]), and the case's own
/// expectations ([`expectations`]). Returns the first difference.
pub fn output(record: &Record, out: &Output) -> Result<(), String> {
    match (&out.plan, record.status.has_plan()) {
        (Some(plan), true) => {
            plan_tree(record, &partiql_ir::tree(plan)).map_err(|e| format!("plan: {e}"))?
        }
        (None, false) => {}
        (Some(_), false) => {
            return Err(format!(
                "a plan, where the reference has none ({})",
                record.status.name()
            ))
        }
        (None, true) => return Err("no plan, where the reference has one".to_string()),
    }
    problems(&record.problems, &out.problems)?;
    expectations(record, out.plan.as_ref().and_then(root_type), &out.problems)
}

#[cfg(test)]
mod tests {
    use super::check_literal_json;
    use partiql_value::{DateTime, List, Tuple, Value};
    use serde_json::json;
    use std::num::NonZeroU8;

    /// The literal re-check stands on its own: a value that differs from the record in one
    /// component fails it, whatever the literal mapping produced.
    #[test]
    fn literal_recheck_catches_a_wrong_component() {
        let date = json!({"t": 0, "v": "2024-02-29"});
        let good = Value::from(DateTime::from_ymd(2024, NonZeroU8::new(2).unwrap(), 29));
        let bad = Value::from(DateTime::from_ymd(2024, NonZeroU8::new(2).unwrap(), 28));
        assert!(check_literal_json(&date, &good, "t").is_ok());
        assert!(check_literal_json(&date, &bad, "t").is_err());

        let time = json!({"t": 0, "v": "01:02:03.5"});
        let good = Value::from(DateTime::from_hms_nano(1, 2, 3, 500_000_000));
        let bad = Value::from(DateTime::from_hms_nano(1, 2, 4, 500_000_000));
        assert!(check_literal_json(&time, &good, "t").is_ok());
        assert!(check_literal_json(&time, &bad, "t").is_err());

        let row = json!({"t": 0, "v": [["a", {"t": 1, "v": "1"}], ["b", {"t": 1, "v": "2"}]]});
        let mut ab = Tuple::new();
        ab.insert("a", Value::from(1));
        ab.insert("b", Value::from(2));
        let mut ba = Tuple::new();
        ba.insert("b", Value::from(2));
        ba.insert("a", Value::from(1));
        assert!(check_literal_json(&row, &Value::from(ab), "t").is_ok());
        assert!(check_literal_json(&row, &Value::from(ba), "t").is_err());

        let list = json!({"t": 0, "v": [{"t": 1, "v": "1"}, {"t": 1, "v": "2"}]});
        let good = Value::from(List::from(vec![Value::from(1), Value::from(2)]));
        let swapped = Value::from(List::from(vec![Value::from(2), Value::from(1)]));
        assert!(check_literal_json(&list, &good, "t").is_ok());
        assert!(check_literal_json(&list, &swapped, "t").is_err());
    }
}

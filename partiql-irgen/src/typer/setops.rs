//! Set operations: `UNION`, `INTERSECT` and `EXCEPT` of two SELECT lists.
//!
//! As in the reference typing results, each column (the row of a SELECT list) has the supertype
//! of the two sides' columns ([`common_supertype`]: rows merge field by field, a field whose names
//! differ is named `_`), and each side's projection is rebuilt to that type: a field of a
//! different type is cast to the field's supertype, and a renamed field takes the new name. Sides
//! of a different degree, a column without a supertype, or a supertype with `DYNAMIC` in it make
//! the operation fail.
//!
//! A row is never cast whole: a field whose value is itself a row of other names or types
//! (`{'x': a}` against `{'y': a}`) is rebuilt field by field in the same way, when it is a
//! struct constructor. A side whose projection, or a nested row in it, needs retyping and is
//! no constructor (a variable or path of a row type) reports [`ProblemCode::NotImplemented`].
//!
//! A side's EXCLUDE variables keep the types of their bindings: the side is no `SELECT` of its
//! own (see [`super::exclude`]).

use partiql_ir::{Rel as IrRel, RelOp as IrRelOp, RelType, Rex as IrRex, RexOp, StructEntry};
use partiql_types::lattice::common_supertype;
use partiql_types::{PartiqlShape, ShapeKind, Static};
use partiql_value::Value;

use super::clip;
use super::scope::Scopes;
use super::{shapes, TypedRel, Typer};
use crate::internal::{Rel, SetKind};
use crate::problems::ProblemCode;

impl Typer<'_> {
    /// `left <kind> [ALL] right`, typed over `outer` (each side is a query of its own).
    pub(super) fn set_op(
        &mut self,
        rel: &Rel,
        kind: SetKind,
        all: bool,
        left: &Rel,
        right: &Rel,
        outer: &Scopes,
    ) -> TypedRel {
        let lhs = self.rel(left, outer);
        let rhs = self.rel(right, outer);
        // Past the plan size limit the sides are error nodes, not a schema mismatch.
        if self.aborted || self.exhausted() {
            return self.error_rel(rel);
        }
        let columns = match column_supertypes(lhs.rel.ty(), rhs.rel.ty(), kind) {
            Ok(columns) => columns,
            Err(why) => {
                // As in the reference typing results: the problem, then an internal error, and
                // the statement is not typed further.
                self.report(ProblemCode::SetOpSchemaIncompatible, why);
                self.report(
                    ProblemCode::InternalError,
                    "typing stopped at a set operation whose sides have no common column types",
                );
                self.abort();
                return self.error_rel(rel);
            }
        };
        let coerced = match self.coerce_side(lhs.rel, &columns) {
            Some(left) => self
                .coerce_side(rhs.rel, &columns)
                .map(|right| (left, right)),
            None => None,
        };
        let Some((left, right)) = coerced else {
            // Past the plan size limit that is reported already.
            if !self.exhausted() {
                self.report(
                    ProblemCode::NotImplemented,
                    "not implemented yet: retyping a set operation's side whose projection, or a \
                     row in it, is no struct constructor",
                );
            }
            return self.error_rel(rel);
        };
        let ty = super::relation(&rel.bindings, columns, false);
        let rel_out = match kind {
            SetKind::Union => IrRel::union(ty, left, right, all),
            SetKind::Intersect => IrRel::intersect(ty, left, right, all),
            SetKind::Except => IrRel::except(ty, left, right, all),
        };
        let n = rel.bindings.len();
        TypedRel {
            rel: rel_out,
            missing: vec![false; n],
            qualifiers: vec![None; n],
        }
    }

    /// A side of a set operation retyped to `columns`: its projection's fields cast and renamed
    /// (through a `DISTINCT` and nested set operations); `None` for a side this cannot rebuild.
    fn coerce_side(&mut self, rel: IrRel, columns: &[PartiqlShape]) -> Option<IrRel> {
        if rel.ty().fields().iter().map(|f| f.ty()).eq(columns.iter()) {
            return Some(rel);
        }
        let (ty, op) = rel.into_parts();
        let (fields, ordered) = ty.into_parts();
        let fields: Vec<_> = fields
            .into_iter()
            .zip(columns)
            .map(|(f, t)| partiql_ir::RelField::new(f.name(), t.clone()))
            .collect();
        // The retyped schema is a new one in the plan.
        if !self.charge(columns.iter().map(shapes::size).sum()) {
            return None;
        }
        let ty = RelType::new(fields, ordered);
        Some(match op {
            IrRelOp::Project {
                input, projections, ..
            } => {
                if projections.len() != columns.len() {
                    return None;
                }
                let mut out = Vec::with_capacity(projections.len());
                for (p, t) in projections.into_iter().zip(columns) {
                    out.push(self.coerce_value(p, t)?);
                }
                IrRel::project(ty, *input, out)
            }
            IrRelOp::Distinct { input, .. } => {
                IrRel::distinct(ty, self.coerce_side(*input, columns)?)
            }
            IrRelOp::Union {
                left, right, all, ..
            } => IrRel::union(
                ty,
                self.coerce_side(*left, columns)?,
                self.coerce_side(*right, columns)?,
                all,
            ),
            IrRelOp::Intersect {
                left, right, all, ..
            } => IrRel::intersect(
                ty,
                self.coerce_side(*left, columns)?,
                self.coerce_side(*right, columns)?,
                all,
            ),
            IrRelOp::Except {
                left, right, all, ..
            } => IrRel::except(
                ty,
                self.coerce_side(*left, columns)?,
                self.coerce_side(*right, columns)?,
                all,
            ),
            _ => return None,
        })
    }

    /// A projected value retyped to `target`. To a row: a struct constructor rebuilt field by
    /// field, each field given the target's name and its value retyped the same way (`None` for
    /// a value that is no constructor); to another type: the value cast to it.
    fn coerce_value(&mut self, rex: IrRex, target: &PartiqlShape) -> Option<IrRex> {
        if rex.ty() == target {
            return Some(rex);
        }
        let Some(targets) = shapes::row_fields(target) else {
            // The cast carries its target twice (its type and its target).
            if !self.charge(1 + 2 * shapes::size(target)) {
                return None;
            }
            return Some(IrRex::cast(target.clone(), rex, target.clone()));
        };
        let (_, op) = rex.into_parts();
        let RexOp::Struct { fields, .. } = op else {
            return None;
        };
        if fields.len() != targets.len() {
            return None;
        }
        // The rebuilt row is a new type in the plan.
        if !self.charge(shapes::size(target)) {
            return None;
        }
        let mut entries = Vec::with_capacity(fields.len());
        for (entry, (name, ty)) in fields.into_iter().zip(targets) {
            let (key, value) = entry.into_parts();
            let key = match key.op() {
                RexOp::Lit {
                    value: Value::String(s),
                    ..
                } if s.as_str() == name => key,
                RexOp::Lit {
                    value: Value::String(_),
                    ..
                } => {
                    if !self.charge(1 + shapes::text_units(name.len())) {
                        return None;
                    }
                    IrRex::lit(PartiqlShape::of(Static::String), Value::from(name))
                }
                _ => return None,
            };
            let value = self.coerce_value(value, ty)?;
            entries.push(StructEntry::new(key, value));
        }
        Some(IrRex::struct_(target.clone(), entries))
    }
}

/// The supertype of each pair of the two sides' columns, or why there is none: the sides differ
/// in degree, or a pair has no supertype or one with `DYNAMIC` in it.
fn column_supertypes(
    left: &RelType,
    right: &RelType,
    kind: SetKind,
) -> Result<Vec<PartiqlShape>, String> {
    let op = kind.keyword();
    let degree = |n: usize, m: usize| format!("the sides of {op} have {n} and {m} columns");
    if left.degree() != right.degree() {
        return Err(degree(left.degree(), right.degree()));
    }
    let name = |t: &PartiqlShape| t.kind().map_or("DYNAMIC", |k| k.name());
    let mut out = Vec::with_capacity(left.degree());
    for (l, r) in left.fields().iter().zip(right.fields()) {
        // A SELECT list is one row: its fields are the columns.
        let rows = shapes::row_fields(l.ty()).zip(shapes::row_fields(r.ty()));
        if let Some((lf, rf)) = &rows {
            if lf.len() != rf.len() {
                return Err(degree(lf.len(), rf.len()));
            }
        }
        let columns: Vec<(String, &PartiqlShape, &PartiqlShape)> = match &rows {
            Some((lf, rf)) => lf
                .iter()
                .zip(rf)
                .map(|((n, lt), (_, rt))| (format!(" ({})", clip(n)), *lt, *rt))
                .collect(),
            None => vec![(String::new(), l.ty(), r.ty())],
        };
        let t = common_supertype(l.ty(), r.ty());
        if t.as_ref().is_some_and(|t| !has_dynamic(t)) {
            out.push(t.expect("checked"));
            continue;
        }
        for (i, (n, lt, rt)) in columns.iter().enumerate() {
            let col = format!("column {}{n} of the sides of {op}", i + 1);
            match common_supertype(lt, rt) {
                None => {
                    return Err(format!(
                        "{col} has no common type ({} and {})",
                        name(lt),
                        name(rt)
                    ))
                }
                Some(PartiqlShape::Dynamic) => return Err(format!("{col} has type DYNAMIC")),
                Some(t) if has_dynamic(&t) => return Err(format!("{col} has DYNAMIC in its type")),
                Some(_) => {}
            }
        }
        return Err(format!("the sides of {op} have no common column types"));
    }
    Ok(out)
}

/// Whether `shape` is `DYNAMIC` (or `VARIANT`, or a union) or holds one in a field, element, key
/// or value.
fn has_dynamic(shape: &PartiqlShape) -> bool {
    match shape {
        PartiqlShape::Dynamic | PartiqlShape::AnyOf(_) => true,
        PartiqlShape::Undefined => false,
        PartiqlShape::Static(st) => match st.ty() {
            Static::Struct(s) => s.fields().any(|f| has_dynamic(f.ty())),
            Static::Array(a) => has_dynamic(a.element_type()),
            Static::Bag(b) => has_dynamic(b.element_type()),
            Static::Map(m) => has_dynamic(m.key_type()) || has_dynamic(m.value_type()),
            _ => shape.kind() == Some(ShapeKind::Variant),
        },
        _ => true,
    }
}

//! Set operations: `UNION`, `INTERSECT` and `EXCEPT` of two SELECT lists.
//!
//! As in the reference typing results, each column (the row of a SELECT list) has the supertype
//! of the two sides' columns ([`common_supertype`]: rows merge field by field, a field whose names
//! differ is named `_`), and each side's projection is rebuilt to that type: a field of a
//! different type is cast to the field's supertype, and a renamed field takes the new name. Sides
//! of a different degree, a column without a supertype, or a supertype with `DYNAMIC` in it make
//! the operation fail: it reports the problem and is typed as having no columns, so an
//! enclosing set operation fails too, and the `SELECT VALUE` over them stops typing.
//!
//! A row value is never cast whole (only an absent one, below): a field whose value is itself a row
//! of other names or types (`{'x': a}` against `{'y': a}`) is rebuilt field by field in the same
//! way, when it is a struct constructor. A side whose projection, or a nested row in it, needs
//! retyping and is no constructor (a variable or path of a row type), or that holds a row in a
//! collection or map whose type differs, reports [`ProblemCode::NotImplemented`]. An absent value
//! (`NULL`, `MISSING`) is cast to its target, a row too: it holds no names, so the cast renames
//! nothing.
//!
//! A side's EXCLUDE variables are typed as the result of the `SELECT` over the set operation, as
//! the variables of a query block are typed as their `SELECT`'s, except in a scalar subquery (see
//! [`super::exclude`]).
//!
//! An `OUTER` set operation, as in the reference typing results, neither checks its sides
//! against each other nor casts them: `OUTER INTERSECT` and `OUTER EXCEPT` have the left side's
//! columns, and each column of an `OUTER UNION` has the type of both sides' columns when that is
//! one type, else `DYNAMIC` (a row's fields compare in order).
//! It reports no problem of its own. A failed side has no columns: an `OUTER INTERSECT` or
//! `OUTER EXCEPT` whose left side failed, or an `OUTER UNION` of two failed sides, then fails
//! too; an `OUTER UNION` of one failed side reports [`ProblemCode::NotImplemented`]. As a side of
//! another set operation, an `OUTER` one keeps its flag and is retyped with its sides like any
//! other; one whose own sides' types differ reports [`ProblemCode::NotImplemented`].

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
    /// `left [OUTER] <kind> [ALL] right` (`OUTER` when `is_outer`), typed over `outer` (each
    /// side is a query of its own).
    pub(super) fn set_op(
        &mut self,
        rel: &Rel,
        kind: SetKind,
        all: bool,
        is_outer: bool,
        (left, right): (&Rel, &Rel),
        outer: &Scopes,
    ) -> TypedRel {
        // Whether each side is a set operation that failed (see `Typer::set_op_failed`).
        let lhs = self.rel(left, outer);
        let left_failed = std::mem::take(&mut self.set_op_failed).is_some();
        let rhs = self.rel(right, outer);
        let right_failed = std::mem::take(&mut self.set_op_failed).is_some();
        // Past the plan size limit the sides are error nodes, not a schema mismatch.
        if self.aborted || self.exhausted() {
            return self.error_rel(rel);
        }
        if is_outer {
            return self.outer_set_op(rel, kind, all, (lhs, left_failed), (rhs, right_failed));
        }
        if left_failed || right_failed {
            // As in the reference typing results (`tpc_ds/query33`): a failed side has no
            // columns, so the sides differ in degree unless both failed.
            if !(left_failed && right_failed) {
                self.report(
                    ProblemCode::SetOpSchemaIncompatible,
                    format!(
                        "a side of {} is a set operation that failed, so it has no columns",
                        kind.keyword()
                    ),
                );
            }
            self.set_op_failed = Some(NO_COMMON_COLUMN_TYPES);
            return self.error_rel(rel);
        }
        let columns = match column_supertypes(lhs.rel.ty(), rhs.rel.ty(), kind) {
            Ok(columns) => columns,
            Err(why) => {
                // As in the reference typing results: the problem; the enclosing `SELECT VALUE`
                // then reports an internal error and the statement is not typed further.
                self.report(ProblemCode::SetOpSchemaIncompatible, why);
                self.set_op_failed = Some(NO_COMMON_COLUMN_TYPES);
                return self.error_rel(rel);
            }
        };
        // The reference typer casts the sides of a nested set operation to the columns even
        // when its own type has them; that differs only for an `OUTER` one whose sides differ.
        if !nested_sides_share_types(&lhs.rel) || !nested_sides_share_types(&rhs.rel) {
            // TODO(https://github.com/partiql/partiql-lang-rust/issues/800): cast those sides too.
            self.report(
                ProblemCode::NotImplemented,
                format!(
                    "not implemented yet: a side of {} that is an OUTER set operation whose sides \
                     differ in type",
                    kind.keyword()
                ),
            );
            return self.error_rel(rel);
        }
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
                     row in it, is no struct constructor or holds a row in a collection or map",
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
            hidden: Vec::new(),
        }
    }

    /// `left OUTER <kind> [ALL] right` of the typed sides, each with whether it is a set operation
    /// that failed (see the module docs).
    fn outer_set_op(
        &mut self,
        rel: &Rel,
        kind: SetKind,
        all: bool,
        (lhs, left_failed): (TypedRel, bool),
        (rhs, right_failed): (TypedRel, bool),
    ) -> TypedRel {
        // A failed side has no columns: what has none then too.
        let no_columns = match kind {
            SetKind::Union if left_failed && right_failed => {
                Some("an OUTER UNION of two failed set operations: it has no columns")
            }
            SetKind::Intersect if left_failed => {
                Some("an OUTER INTERSECT over a failed set operation: it has no columns")
            }
            SetKind::Except if left_failed => {
                Some("an OUTER EXCEPT over a failed set operation: it has no columns")
            }
            _ => None,
        };
        if let Some(what) = no_columns {
            // As for a failed set operation: its `SELECT VALUE` has no columns to construct its
            // values from.
            self.set_op_failed = Some(what);
            return self.error_rel(rel);
        }
        let columns = match kind {
            SetKind::Union if left_failed || right_failed => {
                // TODO(https://github.com/partiql/partiql-lang-rust/issues/800): the reference
                // types this union's column as DYNAMIC, named `_0`.
                self.report(
                    ProblemCode::NotImplemented,
                    "not implemented yet: an OUTER UNION with a side that is a failed set \
                     operation",
                );
                return self.error_rel(rel);
            }
            SetKind::Union => match outer_union_columns(lhs.rel.ty(), rhs.rel.ty()) {
                Some(columns) => columns,
                None => {
                    // Not reached: the sides of SELECT lists are one column of the same name
                    // (see `Converter::set_operand`).
                    // TODO(https://github.com/partiql/partiql-lang-rust/issues/800): the
                    // reference types a column missing on one side as DYNAMIC, and names a
                    // column whose names differ `_i` (0-based).
                    self.report(
                        ProblemCode::NotImplemented,
                        "not implemented yet: an OUTER UNION of sides of other degrees or column \
                         names",
                    );
                    return self.error_rel(rel);
                }
            },
            SetKind::Intersect | SetKind::Except => lhs
                .rel
                .ty()
                .fields()
                .iter()
                .map(|f| f.ty().clone())
                .collect(),
        };
        let ty = super::relation(&rel.bindings, columns, false);
        let (left, right) = (lhs.rel, rhs.rel);
        let rel_out = match kind {
            SetKind::Union => IrRel::outer_union(ty, left, right, all),
            SetKind::Intersect => IrRel::outer_intersect(ty, left, right, all),
            SetKind::Except => IrRel::outer_except(ty, left, right, all),
        };
        let n = rel.bindings.len();
        TypedRel {
            rel: rel_out,
            missing: vec![false; n],
            qualifiers: vec![None; n],
            hidden: Vec::new(),
        }
    }

    /// A side of a set operation retyped to `columns`: its projection's fields cast and renamed
    /// (through a `DISTINCT` and nested set operations); `None` for a side this cannot rebuild.
    /// The side's nested `OUTER` set operations have sides of the same types (checked by the
    /// caller with [`nested_sides_share_types`]).
    fn coerce_side(&mut self, rel: IrRel, columns: &[PartiqlShape]) -> Option<IrRel> {
        if rel.ty().fields().iter().map(|f| f.ty()).eq(columns.iter()) {
            return Some(rel);
        }
        let (ty, op) = rel.into_parts();
        let (fields, ordered) = ty.into_parts();
        // The types the side's projection was typed with: a replaced WITH reference has its
        // copy's type here, not in its node.
        let seen: Vec<PartiqlShape> = if self.bound_references {
            fields.iter().map(|f| f.ty().clone()).collect()
        } else {
            Vec::new()
        };
        let fields: Vec<_> = fields
            .into_iter()
            .zip(columns)
            .map(|(f, t)| partiql_ir::RelField::new(f.name(), t.clone()))
            .collect();
        // The retyped schema is a new one in the plan.
        if !self.charge(schema_units(columns.iter().map(shapes::size))) {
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
                for (i, (p, t)) in projections.into_iter().zip(columns).enumerate() {
                    out.push(self.coerce_value(p, t, seen.get(i))?);
                }
                IrRel::project(ty, *input, out)
            }
            IrRelOp::Distinct { input, .. } => {
                IrRel::distinct(ty, self.coerce_side(*input, columns)?)
            }
            // An `OUTER` set operation keeps its flag; its sides are retyped as the reference
            // typer retypes them, to the enclosing operation's columns.
            op @ (IrRelOp::Union { .. } | IrRelOp::Intersect { .. } | IrRelOp::Except { .. }) => {
                map_set_op_sides(ty, op, |side| self.coerce_side(side, columns))?
            }
            _ => return None,
        })
    }

    /// A projected value retyped to `target`. An absent value (`NULL`, `MISSING`): cast to it,
    /// a row too. Another value, to a row: a struct constructor rebuilt field by field, each
    /// field given the target's name and its value retyped the same way (`None` for a value that
    /// is no constructor); to a type that holds a row in a collection or map: `None`; to any
    /// other type: the value cast to it.
    ///
    /// `seen` is the type the value was typed with, when bounding WITH references: an error node
    /// of that type already the target's stands for a replaced copy the first typing kept as it
    /// is, so it is kept too (an error node is always DYNAMIC in the plan).
    fn coerce_value(
        &mut self,
        rex: IrRex,
        target: &PartiqlShape,
        seen: Option<&PartiqlShape>,
    ) -> Option<IrRex> {
        if rex.ty() == target {
            return Some(rex);
        }
        if seen.is_some_and(|s| s == target && self.is_replaced_reference(&rex, s)) {
            return Some(rex);
        }
        // An absent value (`NULL`, `MISSING`) holds no row, so its cast changes no names: it is
        // cast to any target, a row too. A row inside a collection or map would be cast whole:
        // not rebuilt yet.
        let absent = matches!(rex.ty(), PartiqlShape::Undefined);
        let targets = match shapes::row_fields(target) {
            Some(targets) if !absent => targets,
            _ => {
                if !absent && has_row(target) {
                    return None;
                }
                // The cast carries its target twice (its type and its target).
                if !self.charge(shapes::cast_units(shapes::size(target))) {
                    return None;
                }
                return Some(IrRex::cast(target.clone(), rex, target.clone()));
            }
        };
        let (ty, op) = rex.into_parts();
        let seen_fields = if self.bound_references {
            shapes::row_fields(&ty)
        } else {
            None
        };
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
        for (i, (entry, (name, ty))) in fields.into_iter().zip(targets).enumerate() {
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
                    if !self.charge(shapes::text_units(name.len()).saturating_add(1)) {
                        return None;
                    }
                    IrRex::lit(PartiqlShape::of(Static::String), Value::from(name))
                }
                _ => return None,
            };
            let seen = seen_fields.as_ref().and_then(|f| f.get(i)).map(|(_, t)| *t);
            let value = self.coerce_value(value, ty, seen)?;
            entries.push(StructEntry::new(key, value));
        }
        Some(IrRex::struct_(target.clone(), entries))
    }
}

/// The columns of `left OUTER UNION right`: the type of both sides' columns when that is one
/// type, else `DYNAMIC`; `None` when the sides differ in degree or in their columns' names,
/// which sides of SELECT lists do not (each is one column, of the same name).
fn outer_union_columns(left: &RelType, right: &RelType) -> Option<Vec<PartiqlShape>> {
    if left.degree() != right.degree() {
        return None;
    }
    left.fields()
        .iter()
        .zip(right.fields())
        .map(|(l, r)| {
            (l.name() == r.name()).then(|| {
                if l.ty() == r.ty() {
                    l.ty().clone()
                } else {
                    PartiqlShape::Dynamic
                }
            })
        })
        .collect()
}

/// Whether the sides of every `OUTER` set operation in `rel` (through a `DISTINCT` and nested set
/// operations) have the same column types. Only an `OUTER` one's sides can differ: those of any
/// other were cast to its columns when it was typed, and its sides checked, so the walk stops
/// there and costs one step per `OUTER` operation in a row.
fn nested_sides_share_types(rel: &IrRel) -> bool {
    match rel.op() {
        IrRelOp::Union {
            left,
            right,
            outer: true,
            ..
        }
        | IrRelOp::Intersect {
            left,
            right,
            outer: true,
            ..
        }
        | IrRelOp::Except {
            left,
            right,
            outer: true,
            ..
        } => {
            let (l, r) = (left.ty().fields(), right.ty().fields());
            l.len() == r.len()
                && l.iter().zip(r).all(|(l, r)| l.ty() == r.ty())
                && nested_sides_share_types(left)
                && nested_sides_share_types(right)
        }
        IrRelOp::Distinct { input, .. } => nested_sides_share_types(input),
        _ => true,
    }
}

/// What a set operation with no columns is, for the internal error that stops typing at it.
const NO_COMMON_COLUMN_TYPES: &str = "a set operation whose sides have no common column types";

/// The cost of a retyped schema whose columns' types have the sizes `sizes`.
fn schema_units(sizes: impl Iterator<Item = usize>) -> usize {
    sizes.fold(0, usize::saturating_add)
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
    let mut out = Vec::with_capacity(left.degree());
    for (i, (l, r)) in left.fields().iter().zip(right.fields()).enumerate() {
        // A SELECT list is one row: its fields are the columns.
        let columns = match (shapes::row_fields(l.ty()), shapes::row_fields(r.ty())) {
            (Some(lf), Some(rf)) if lf.len() != rf.len() => return Err(degree(lf.len(), rf.len())),
            (Some(lf), Some(rf)) => lf
                .into_iter()
                .zip(rf)
                .map(|((n, lt), (_, rt))| (Some(n.to_string()), lt, rt))
                .collect(),
            _ => vec![(None, l.ty(), r.ty())],
        };
        match common_supertype(l.ty(), r.ty()) {
            Some(t) if !has_dynamic(&t) => out.push(t),
            _ => {
                let why = columns.iter().enumerate().find_map(|(j, (n, lt, rt))| {
                    let index = if n.is_some() { j } else { i };
                    explain(n.clone().unwrap_or_default(), lt, rt).map(|(path, why)| {
                        let path = if path.is_empty() {
                            String::new()
                        } else {
                            format!(" ({})", clip(&path))
                        };
                        format!("column {}{path} of the sides of {op} {why}", index + 1)
                    })
                });
                // Not expected: some pair above has no supertype, or one with DYNAMIC in it.
                return Err(
                    why.unwrap_or_else(|| format!("the sides of {op} have no common column types"))
                );
            }
        }
    }
    Ok(out)
}

/// `op`, a set operation, with each side mapped by `f` and rebuilt as the same operator with
/// the same `ALL` and `OUTER` flags and the type `ty`; `None` when `f` declines a side, or when
/// `op` is not a set operation. The one place set operations are taken apart and rebuilt, so
/// their flags are kept alike wherever a side is retyped.
pub(super) fn map_set_op_sides(
    ty: RelType,
    op: IrRelOp,
    mut f: impl FnMut(IrRel) -> Option<IrRel>,
) -> Option<IrRel> {
    type Build = fn(RelType, IrRel, IrRel, bool) -> IrRel;
    let (left, right, all, build): (_, _, _, Build) = match op {
        IrRelOp::Union {
            left,
            right,
            all,
            outer,
            ..
        } => (
            left,
            right,
            all,
            if outer {
                IrRel::outer_union
            } else {
                IrRel::union
            },
        ),
        IrRelOp::Intersect {
            left,
            right,
            all,
            outer,
            ..
        } => (
            left,
            right,
            all,
            if outer {
                IrRel::outer_intersect
            } else {
                IrRel::intersect
            },
        ),
        IrRelOp::Except {
            left,
            right,
            all,
            outer,
            ..
        } => (
            left,
            right,
            all,
            if outer {
                IrRel::outer_except
            } else {
                IrRel::except
            },
        ),
        _ => return None,
    };
    let left = f(*left)?;
    let right = f(*right)?;
    Some(build(ty, left, right, all))
}

/// Why the values at `path` of two types have no supertype without `DYNAMIC` in it, and the
/// path of the nested field or element where that is so (rows are compared field by field,
/// arrays and bags by their element types, at `[*]`); `None` when they have one. Maps are not
/// looked into: a path has no step that names a map's key or value, so there is no path to
/// print; nor are structs that are not rows, which normalization leaves without fields.
fn explain(path: String, left: &PartiqlShape, right: &PartiqlShape) -> Option<(String, String)> {
    let name = |t: &PartiqlShape| t.kind().map_or("DYNAMIC", |k| k.name());
    if let (Some(lf), Some(rf)) = (shapes::row_fields(left), shapes::row_fields(right)) {
        if lf.len() != rf.len() {
            let why = format!("has rows of {} and {} fields", lf.len(), rf.len());
            return Some((path, why));
        }
        let nested = lf.iter().zip(&rf).find_map(|((n, lt), (_, rt))| {
            let path = if path.is_empty() {
                n.to_string()
            } else {
                format!("{path}.{n}")
            };
            explain(path, lt, rt)
        });
        if nested.is_some() {
            return nested;
        }
    }
    // Collections compare their element types, at the path's `[*]`: an array's with a bag's
    // too, as an array and a bag merge into a bag.
    if let (Some(le), Some(re)) = (left.element_type(), right.element_type()) {
        if let Some(nested) = explain(format!("{path}[*]"), le, re) {
            return Some(nested);
        }
    }
    match common_supertype(left, right) {
        None => Some((
            path,
            format!("has no common type ({} and {})", name(left), name(right)),
        )),
        Some(PartiqlShape::Dynamic) => Some((path, "has type DYNAMIC".to_string())),
        Some(t) if has_dynamic(&t) => Some((path, "has DYNAMIC in its type".to_string())),
        Some(_) => None,
    }
}

/// Whether `shape` is or holds a `ROW` (in a field, element or value).
fn has_row(shape: &PartiqlShape) -> bool {
    let PartiqlShape::Static(st) = shape else {
        return false;
    };
    match st.ty() {
        Static::Struct(s) => {
            shape.kind() == Some(ShapeKind::Row) || s.fields().any(|f| has_row(f.ty()))
        }
        Static::Array(a) => has_row(a.element_type()),
        Static::Bag(b) => has_row(b.element_type()),
        Static::Map(m) => has_row(m.value_type()),
        _ => false,
    }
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

#[cfg(test)]
mod tests {
    use super::{outer_union_columns, schema_units, shapes, Typer};
    use crate::problems::{Problem, ProblemCode};
    use partiql_ir::{Rex as IrRex, RexOp, StructEntry};
    use partiql_types::{PartiqlShape, Static, StructField};
    use partiql_value::Value;

    fn row(name: &str) -> PartiqlShape {
        shapes::builder().new_row([StructField::new(name, PartiqlShape::of(Static::Int32))])
    }

    /// `{'x': 1}`, typed `ROW(x INT)`.
    fn constructor() -> IrRex {
        let key = IrRex::lit(PartiqlShape::of(Static::String), Value::from("x"));
        let value = IrRex::lit(PartiqlShape::of(Static::Int32), Value::from(1));
        IrRex::struct_(row("x"), vec![StructEntry::new(key, value)])
    }

    #[test]
    fn a_renamed_key_is_charged() {
        let session = crate::typer::tests::session();
        let target = row("y");
        // With room for it, the key takes the target's name.
        let mut problems: Vec<Problem> = Vec::new();
        let mut typer = Typer::new(&session, &mut problems, 0);
        let rex = typer
            .coerce_value(constructor(), &target, None)
            .expect("rebuilt");
        let RexOp::Struct { fields, .. } = rex.op() else {
            panic!("not a struct");
        };
        let key = match fields[0].key().op() {
            RexOp::Lit {
                value: Value::String(s),
                ..
            } => Some(s.as_str()),
            _ => None,
        };
        assert_eq!(key, Some("y"), "{:?}", fields[0].key());
        assert!(problems.is_empty());
        // With room for the rebuilt row only, the renamed key's charge fails.
        let mut problems: Vec<Problem> = Vec::new();
        let at = crate::MAX_PLAN_SIZE - shapes::size(&target);
        let mut typer = Typer::new(&session, &mut problems, at);
        assert!(typer.coerce_value(constructor(), &target, None).is_none());
        assert!(typer.exhausted());
        // Exactly the row, then the key `y`.
        assert_eq!(typer.size, crate::MAX_PLAN_SIZE + shapes::text_units(1) + 1);
        assert_eq!(
            crate::typer::tests::codes(&problems),
            [ProblemCode::LimitExceeded]
        );
    }

    #[test]
    fn set_operation_costs_saturate() {
        assert_eq!(schema_units([usize::MAX, 1].into_iter()), usize::MAX);
        assert_eq!(schema_units([2, 3].into_iter()), 5);
    }

    /// A nested set operation retyped to its parent's columns keeps its `OUTER` and `ALL` flags.
    #[test]
    fn a_retyped_set_operation_keeps_its_flags() {
        use partiql_ir::{Rel as IrRel, RelField, RelOp as IrRelOp, RelType};
        type Build = fn(RelType, IrRel, IrRel, bool) -> IrRel;
        let int = PartiqlShape::of(Static::Int32);
        let bigint = PartiqlShape::of(Static::Int64);
        let schema = |t: &PartiqlShape| RelType::new(vec![RelField::new("a", t.clone())], false);
        // `SELECT 1 AS a FROM <<1>>`, one INT column.
        let side = || {
            let input = IrRel::scan(
                RelType::new(vec![], false),
                IrRex::lit(PartiqlShape::of(Static::Int32), Value::from(1)),
            );
            let one = IrRex::lit(PartiqlShape::of(Static::Int32), Value::from(1));
            IrRel::project(schema(&int), input, vec![one])
        };
        let builds: [(Build, bool); 6] = [
            (IrRel::union, false),
            (IrRel::intersect, false),
            (IrRel::except, false),
            (IrRel::outer_union, true),
            (IrRel::outer_intersect, true),
            (IrRel::outer_except, true),
        ];
        let session = crate::typer::tests::session();
        for (build, outer) in builds {
            for all in [false, true] {
                let mut problems: Vec<Problem> = Vec::new();
                let mut typer = Typer::new(&session, &mut problems, 0);
                let rel = build(schema(&int), side(), side(), all);
                // Retyped to BIGINT: rebuilt through the set operation's arm, not returned as is.
                let out = typer
                    .coerce_side(rel, std::slice::from_ref(&bigint))
                    .expect("rebuilt");
                assert_eq!(out.ty().fields()[0].ty(), &bigint);
                let flags = match out.op() {
                    IrRelOp::Union { all, outer, .. }
                    | IrRelOp::Intersect { all, outer, .. }
                    | IrRelOp::Except { all, outer, .. } => (*all, *outer),
                    other => panic!("not a set operation: {other:?}"),
                };
                assert_eq!(flags, (all, outer), "{out:?}");
                assert!(problems.is_empty());
            }
        }
    }

    #[test]
    fn outer_union_columns_need_the_same_degree_and_names() {
        use partiql_ir::{RelField, RelType};
        let rel = |fields: &[(&str, PartiqlShape)]| {
            RelType::new(
                fields
                    .iter()
                    .map(|(n, t)| RelField::new(n.to_string(), t.clone()))
                    .collect(),
                false,
            )
        };
        let one = rel(&[("_1", row("x"))]);
        assert_eq!(outer_union_columns(&one, &one), Some(vec![row("x")]));
        assert_eq!(
            outer_union_columns(&one, &rel(&[("_1", row("y"))])),
            Some(vec![PartiqlShape::Dynamic])
        );
        // Another degree, or another name.
        let two = rel(&[("_1", row("x")), ("_2", row("x"))]);
        assert_eq!(outer_union_columns(&one, &two), None);
        assert_eq!(outer_union_columns(&one, &rel(&[("_2", row("x"))])), None);
    }
}

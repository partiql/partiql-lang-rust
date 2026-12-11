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
//! A side's EXCLUDE variables keep the types of their bindings: the side is no `SELECT` of its
//! own (see [`super::exclude`]).
//!
//! An `OUTER` set operation, as the reference typer types it, neither checks its sides against
//! each other nor casts them, and reports no problem of its own. A failed side has no columns.
//! `OUTER INTERSECT` and `OUTER EXCEPT` have the left side's columns. An `OUTER UNION` has as
//! many columns as its wider side: the `i`-th (from 0) is named as both sides name it, else
//! `_i`, and has the type of both sides' columns when that is one type, else `DYNAMIC` (a row's
//! fields compare in order); a column on one side only is `DYNAMIC`, named `_i`. One with no
//! columns (over a failed left side, or of two failed sides) fails too.
//!
//! As a side of another set operation, an `OUTER` one keeps its flag and is retyped with its
//! sides, also when they differ, as the reference typer retypes them: under an `OUTER`
//! operation a value is cast only where a `CAST` from its type to the column's is allowed, and
//! is kept as it is otherwise; a row is rebuilt with the column's names and fields, or kept as
//! it is when it has another number of fields. One over a failed side (an error node) reports
//! [`ProblemCode::NotImplemented`], as the reference typer does too, and is an error: the
//! reference goes on typing past it.

use partiql_ir::{
    Rel as IrRel, RelField, RelOp as IrRelOp, RelType, Rex as IrRex, RexOp, StructEntry,
};
use partiql_types::lattice::{can_cast, common_supertype};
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
        // The reference typer reports that it cannot retype a failed side, here one of an
        // `OUTER` side (a set operation over a failed side that is not `OUTER` fails itself).
        // It then goes on typing, reporting that again for each such side it retypes; here the
        // operation is an error instead.
        if over_failed_side(&lhs.rel) || over_failed_side(&rhs.rel) {
            self.report(
                ProblemCode::NotImplemented,
                format!(
                    "not implemented yet: retyping a side of {} that is an OUTER set operation \
                     over a failed side",
                    kind.keyword()
                ),
            );
            return self.error_rel(rel);
        }
        let coerced = match self.coerce_side(lhs.rel, &columns, false) {
            Some(left) => self
                .coerce_side(rhs.rel, &columns, false)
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
        // A failed side has no columns.
        let left_fields = if left_failed {
            &[][..]
        } else {
            lhs.rel.ty().fields()
        };
        let right_fields = if right_failed {
            &[][..]
        } else {
            rhs.rel.ty().fields()
        };
        let fields = match kind {
            SetKind::Union => outer_union_fields(left_fields, right_fields),
            SetKind::Intersect | SetKind::Except => left_fields.to_vec(),
        };
        if fields.is_empty() {
            // As for a failed set operation: its `SELECT VALUE` has no columns to construct its
            // values from.
            self.set_op_failed = Some(match kind {
                SetKind::Union => "an OUTER UNION of two failed set operations: it has no columns",
                SetKind::Intersect => {
                    "an OUTER INTERSECT over a failed set operation: it has no columns"
                }
                SetKind::Except => "an OUTER EXCEPT over a failed set operation: it has no columns",
            });
            return self.error_rel(rel);
        }
        let n = fields.len();
        let ty = RelType::new(fields, false);
        let (left, right) = (lhs.rel, rhs.rel);
        let rel_out = match kind {
            SetKind::Union => IrRel::outer_union(ty, left, right, all),
            SetKind::Intersect => IrRel::outer_intersect(ty, left, right, all),
            SetKind::Except => IrRel::outer_except(ty, left, right, all),
        };
        TypedRel {
            rel: rel_out,
            missing: vec![false; n],
            qualifiers: vec![None; n],
            hidden: Vec::new(),
        }
    }

    /// A side of a set operation retyped to `columns`: its projection's fields cast and renamed
    /// (through a `DISTINCT` and nested set operations); `None` for a side this cannot rebuild.
    /// `under_outer`: the side is under an `OUTER` set operation, whose sides need not have the
    /// columns' types, so a value is retyped by [`Typer::coerce_outer_value`].
    fn coerce_side(
        &mut self,
        rel: IrRel,
        columns: &[PartiqlShape],
        under_outer: bool,
    ) -> Option<IrRel> {
        // The reference typer retypes every side; one of the columns' types is so already,
        // unless an `OUTER` operation in it has sides of other types.
        if rel.ty().fields().iter().map(|f| f.ty()).eq(columns.iter())
            && nested_sides_share_types(&rel)
        {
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
        // A side's own sides: under an `OUTER` one, too, when it is one.
        let below = |outer: bool| under_outer || outer;
        Some(match op {
            IrRelOp::Project {
                input, projections, ..
            } => {
                if projections.len() != columns.len() {
                    return None;
                }
                let mut out = Vec::with_capacity(projections.len());
                let mut types = Vec::with_capacity(projections.len());
                for (i, (p, t)) in projections.into_iter().zip(columns).enumerate() {
                    if under_outer {
                        let (rex, ty) = self.coerce_outer_value(p, t, seen.get(i))?;
                        out.push(rex);
                        types.push(ty);
                    } else {
                        out.push(self.coerce_value(p, t, seen.get(i))?);
                    }
                }
                // Under an `OUTER` operation a value kept as it is keeps its type.
                let ty = if under_outer {
                    let (fields, ordered) = ty.into_parts();
                    let fields = fields
                        .into_iter()
                        .zip(types)
                        .map(|(f, t)| partiql_ir::RelField::new(f.name(), t))
                        .collect();
                    RelType::new(fields, ordered)
                } else {
                    ty
                };
                IrRel::project(ty, *input, out)
            }
            IrRelOp::Distinct { input, .. } => {
                let input = self.coerce_side(*input, columns, under_outer)?;
                // The rows of its input, also those kept as they are.
                let ty = if under_outer {
                    let (fields, ordered) = ty.into_parts();
                    let fields = fields
                        .into_iter()
                        .zip(input.ty().fields())
                        .map(|(f, g)| partiql_ir::RelField::new(f.name(), g.ty().clone()))
                        .collect();
                    RelType::new(fields, ordered)
                } else {
                    ty
                };
                IrRel::distinct(ty, input)
            }
            // An `OUTER` set operation keeps its flag; its sides are retyped as the reference
            // typer retypes them, to the enclosing operation's columns.
            IrRelOp::Union {
                left,
                right,
                all,
                outer,
                ..
            } => {
                let left = self.coerce_side(*left, columns, below(outer))?;
                let right = self.coerce_side(*right, columns, below(outer))?;
                if outer {
                    IrRel::outer_union(ty, left, right, all)
                } else {
                    IrRel::union(ty, left, right, all)
                }
            }
            IrRelOp::Intersect {
                left,
                right,
                all,
                outer,
                ..
            } => {
                let left = self.coerce_side(*left, columns, below(outer))?;
                let right = self.coerce_side(*right, columns, below(outer))?;
                if outer {
                    IrRel::outer_intersect(ty, left, right, all)
                } else {
                    IrRel::intersect(ty, left, right, all)
                }
            }
            IrRelOp::Except {
                left,
                right,
                all,
                outer,
                ..
            } => {
                let left = self.coerce_side(*left, columns, below(outer))?;
                let right = self.coerce_side(*right, columns, below(outer))?;
                if outer {
                    IrRel::outer_except(ty, left, right, all)
                } else {
                    IrRel::except(ty, left, right, all)
                }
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

    /// A projected value of a side under an `OUTER` set operation retyped to `target`, as the
    /// reference typer retypes it, and its type then. A value of another type is kept as it is
    /// when no `CAST` from its kind to the target's is allowed ([`can_cast`]); a row to a row is
    /// rebuilt field by field as by [`Typer::coerce_value`], each field retyped the same way and
    /// the row typed `target` (even when a field is kept), or kept as it is when it has another
    /// number of fields; any other value is cast. `None` as for [`Typer::coerce_value`]: a row
    /// that is no struct constructor, a type that holds a row in a collection or map, and a
    /// type of no kind.
    fn coerce_outer_value(
        &mut self,
        rex: IrRex,
        target: &PartiqlShape,
        seen: Option<&PartiqlShape>,
    ) -> Option<(IrRex, PartiqlShape)> {
        if rex.ty() == target
            || seen.is_some_and(|s| s == target && self.is_replaced_reference(&rex, s))
        {
            return Some((rex, target.clone()));
        }
        // A replaced WITH reference is an error node of the type its copy has (`seen`): it is
        // kept or cast as its copy is.
        let source = match seen {
            Some(s) if self.is_replaced_reference(&rex, s) => s.clone(),
            _ => rex.ty().clone(),
        };
        let (from, to) = (source.kind()?, target.kind()?);
        if !can_cast(from, to) {
            return Some((rex, source));
        }
        if from != ShapeKind::Row || to != ShapeKind::Row {
            // An absent value holds no row: cast to any target (see `coerce_value`).
            if from != ShapeKind::Unknown && to != ShapeKind::Row && has_row(target) {
                return None;
            }
            if !self.charge(shapes::cast_units(shapes::size(target))) {
                return None;
            }
            return Some((
                IrRex::cast(target.clone(), rex, target.clone()),
                target.clone(),
            ));
        }
        let (Some(sources), Some(targets)) =
            (shapes::row_fields(&source), shapes::row_fields(target))
        else {
            return None;
        };
        if sources.len() != targets.len() {
            return Some((rex, source));
        }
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
            let (value, _) = self.coerce_outer_value(value, ty, seen)?;
            entries.push(StructEntry::new(key, value));
        }
        Some((IrRex::struct_(target.clone(), entries), target.clone()))
    }
}

/// The columns of `left OUTER UNION right`, of the sides' columns `left` and `right` (none for
/// a failed side), as the reference typer types them: as many as the wider side has; the
/// `i`-th (from 0) is named as both sides name it, else `_i`, and has the type of both sides'
/// columns when that is one type, else `DYNAMIC`; one on one side only is `DYNAMIC`, named `_i`.
fn outer_union_fields(left: &[RelField], right: &[RelField]) -> Vec<RelField> {
    (0..left.len().max(right.len()))
        .map(|i| match (left.get(i), right.get(i)) {
            (Some(l), Some(r)) => {
                let name = if l.name() == r.name() {
                    l.name().to_string()
                } else {
                    format!("_{i}")
                };
                let ty = if l.ty() == r.ty() {
                    l.ty().clone()
                } else {
                    PartiqlShape::Dynamic
                };
                RelField::new(name, ty)
            }
            // The missing column is `_i`, DYNAMIC: so are both names' and types' union.
            _ => RelField::new(format!("_{i}"), PartiqlShape::Dynamic),
        })
        .collect()
}

/// Whether an `OUTER` set operation in `rel` (through a `DISTINCT` and nested `OUTER` set
/// operations) has a side that is an error node: a failed set operation, or a side that could
/// not be planned or typed at all. Any other set operation
/// over a failed side failed itself, so the walk stops there.
fn over_failed_side(rel: &IrRel) -> bool {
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
            let failed = |side: &IrRel| matches!(side.op(), IrRelOp::Scan { rex, .. } if matches!(rex.op(), RexOp::Error { .. }));
            failed(left) || failed(right) || over_failed_side(left) || over_failed_side(right)
        }
        IrRelOp::Distinct { input, .. } => over_failed_side(input),
        _ => false,
    }
}

/// Whether the sides of every `OUTER` set operation in `rel` (through a `DISTINCT` and nested set
/// operations) have the same column types. Only an `OUTER` one's sides can differ: those of any
/// other were retyped to its columns when it was typed (a value kept under an `OUTER` one is
/// kept again by a retyping to the same columns), so the walk stops there and costs one step
/// per `OUTER` operation in a row.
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

/// Why the values at `path` of two types have no supertype without `DYNAMIC` in it, and the
/// path of the nested field where that is so (rows are compared field by field); `None` when
/// they have one.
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
    use super::{outer_union_fields, schema_units, shapes, Typer};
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
                    .coerce_side(rel, std::slice::from_ref(&bigint), false)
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

    /// Under an `OUTER` operation a replaced WITH reference (an error node) is kept or cast as
    /// its copy's type (`seen`) is, not as its own DYNAMIC.
    #[test]
    fn a_replaced_reference_is_retyped_as_its_copy() {
        let session = crate::typer::tests::session();
        let mut problems: Vec<Problem> = Vec::new();
        let mut typer = Typer::new(&session, &mut problems, 0).bounding_references();
        let array = shapes::builder().new_array_of(PartiqlShape::of(Static::Int32));
        let int = PartiqlShape::of(Static::Int32);
        // An ARRAY casts to no INT: kept, of the copy's type.
        let (rex, ty) = typer
            .coerce_outer_value(IrRex::error(), &int, Some(&array))
            .expect("kept");
        assert!(matches!(rex.op(), RexOp::Error { .. }), "{rex:?}");
        assert_eq!(ty, array);
        // A row of another number of fields: kept too.
        let two = shapes::builder().new_row([
            StructField::new("x", int.clone()),
            StructField::new("y", int.clone()),
        ]);
        let (rex, ty) = typer
            .coerce_outer_value(IrRex::error(), &row("x"), Some(&two))
            .expect("kept");
        assert!(matches!(rex.op(), RexOp::Error { .. }), "{rex:?}");
        assert_eq!(ty, two);
        // A BIGINT casts to an INT (so would the node's own DYNAMIC: the cases above tell them
        // apart).
        let (rex, ty) = typer
            .coerce_outer_value(IrRex::error(), &int, Some(&PartiqlShape::of(Static::Int64)))
            .expect("cast");
        assert!(matches!(rex.op(), RexOp::Cast { .. }), "{rex:?}");
        assert_eq!(ty, int);
        assert!(problems.is_empty());
    }

    #[test]
    fn outer_union_columns_are_as_wide_as_the_wider_side() {
        use partiql_ir::RelField;
        let fields = |fields: &[(&str, PartiqlShape)]| -> Vec<RelField> {
            fields
                .iter()
                .map(|(n, t)| RelField::new(n.to_string(), t.clone()))
                .collect()
        };
        let dynamic = PartiqlShape::Dynamic;
        let one = fields(&[("_1", row("x"))]);
        assert_eq!(outer_union_fields(&one, &one), one);
        // Another type: DYNAMIC; another name: `_i`, from 0.
        assert_eq!(
            outer_union_fields(&one, &fields(&[("_1", row("y"))])),
            fields(&[("_1", dynamic.clone())])
        );
        assert_eq!(
            outer_union_fields(&one, &fields(&[("_2", row("x"))])),
            fields(&[("_0", row("x"))])
        );
        // A column on one side only, either side: DYNAMIC, named `_i`.
        let two = fields(&[("_1", row("x")), ("b", row("x"))]);
        let want = fields(&[("_1", row("x")), ("_1", dynamic.clone())]);
        assert_eq!(outer_union_fields(&one, &two), want);
        assert_eq!(outer_union_fields(&two, &one), want);
        // A failed side has no columns.
        assert_eq!(
            outer_union_fields(&one, &[]),
            fields(&[("_0", dynamic.clone())])
        );
        assert_eq!(outer_union_fields(&[], &one), fields(&[("_0", dynamic)]));
        assert!(outer_union_fields(&[], &[]).is_empty());
    }
}

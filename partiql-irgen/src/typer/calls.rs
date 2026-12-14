//! Typing of calls, casts, `CASE`, `COALESCE` and `NULLIF`, as in the reference typing results.
//!
//! - A call resolves its routine ([`routines`]) and is a call of the chosen overload, typed by
//!   its instance's return type, with each coerced argument wrapped in a `CAST` to the
//!   parameter's type; or a dispatch typed `DYNAMIC`. When an argument (after coercion) always
//!   evaluates to `MISSING` and the routine is missing-call, `ALWAYS_MISSING` is reported and
//!   the call stays. An unknown routine, arguments no overload takes and an ambiguous name
//!   report `FUNCTION_NOT_FOUND`, `FUNCTION_TYPE_MISMATCH` and `FUNCTION_AMBIGUOUS`.
//! - `CAST(x AS t)` is typed `t` when the cast table allows it
//!   ([`partiql_types::lattice::can_cast`]), else reports `UNDEFINED_CAST`.
//! - `CASE` drops the branches whose condition cannot be a boolean (not `BOOL`, `DYNAMIC` or
//!   `VARIANT`), is its first branch's result when that branch's condition is the literal
//!   `TRUE`, and is typed by [`Accumulator`] over the remaining results and the default; so is
//!   `COALESCE` over its arguments, and `NULLIF` over its first argument.
//!
//! An argument "always evaluates to `MISSING`" when it is the literal `MISSING`, an error node
//! for a problem the typer reported, or a value read from such a value where the reference keeps
//! its type: a variable bound to it, a row's field, a scalar subquery's column, an array's
//! element (see [`super::missing`]; a collection constructor's element is not marked itself).

use partiql_catalog::typed::{hidden_routine_name, IdentPart, HIDDEN_ROUTINE_PREFIX};
use partiql_ir::{CaseBranch, Rex as IrRex, RexOp, RoutineRef};
use partiql_types::lattice::{can_cast, common_supertype};
use partiql_types::{PartiqlShape, ShapeKind, Static, StructField};
use partiql_value::Value;

use super::routines::{self, Resolution};
use super::{clip, shapes, Missing, Typed, Typer};
use crate::internal::Callee;
use crate::problems::ProblemCode;

impl Typer<'_> {
    /// A call of `callee` with the typed `args`.
    pub(super) fn call(&mut self, callee: &Callee, args: Vec<Typed>) -> Typed {
        let routine = match callee {
            Callee::Named(id) => {
                if id.has_qualifier() {
                    return self.error(
                        ProblemCode::NotImplemented,
                        "not implemented yet: qualified function names",
                        PartiqlShape::Dynamic,
                    );
                }
                let part = id.identifier().clone();
                // A name only an operator may use is out of reach of query text.
                if part.text().starts_with(HIDDEN_ROUTINE_PREFIX) {
                    return self.error(
                        ProblemCode::FunctionNotFound,
                        format!("function {} not found", clip(&id.to_string())),
                        PartiqlShape::Dynamic,
                    );
                }
                part
            }
            Callee::Builtin(name) => IdentPart::delimited(hidden_routine_name(name)),
            Callee::BuiltinNamed(name) => IdentPart::delimited(hidden_routine_name(name)),
        };
        let types: Vec<PartiqlShape> = args.iter().map(|a| a.ty.clone()).collect();
        // Messages name an operator or special form as the query writes it.
        let shown = || match callee {
            Callee::Named(_) => clip(routine.text()),
            Callee::Builtin(name) => written(name),
            Callee::BuiltinNamed(name) => written(name),
        };
        match routines::resolve(self.session, &routine, &types) {
            Resolution::Static {
                routine: r,
                coercions,
                returns,
                missing_call,
            } => {
                if !self.charge(routine_size(&r)) {
                    return self.exhausted_node();
                }
                let mut always_missing = false;
                let mut out = Vec::with_capacity(args.len());
                for (arg, coercion) in args.into_iter().zip(coercions) {
                    match coercion {
                        None => {
                            always_missing |= arg.missing.is_always();
                            out.push(arg.rex);
                        }
                        Some(target) => {
                            // A coercion is a node of its own; a cast value is not "always
                            // missing" any more, as in the reference typing results.
                            if !self.charge(shapes::cast_units(shapes::size(&target))) {
                                return self.exhausted_node();
                            }
                            out.push(IrRex::cast(target.clone(), arg.rex, target));
                        }
                    }
                }
                if always_missing && missing_call {
                    self.report_always_missing(&shown());
                }
                Typed::of(IrRex::call(returns, *r, out))
            }
            Resolution::Dynamic { name, candidates } => {
                let size = candidates
                    .iter()
                    .map(routine_size)
                    .fold(shapes::text_units(name.len()), usize::saturating_add);
                if !self.charge(size) {
                    return self.exhausted_node();
                }
                let args = args.into_iter().map(|a| a.rex).collect();
                Typed::of(IrRex::dispatch(
                    PartiqlShape::Dynamic,
                    name,
                    candidates,
                    args,
                ))
            }
            Resolution::NotFound => self.error(
                ProblemCode::FunctionNotFound,
                format!(
                    "function {} not found for {} argument{}",
                    shown(),
                    types.len(),
                    if types.len() == 1 { "" } else { "s" }
                ),
                PartiqlShape::Dynamic,
            ),
            Resolution::TypeMismatch(candidates) => self.error(
                ProblemCode::FunctionTypeMismatch,
                format!(
                    "no overload of {} takes ({}); candidates: {}",
                    shown(),
                    kinds_text(&types),
                    clip(&candidates.join(", "))
                ),
                PartiqlShape::Dynamic,
            ),
            Resolution::Ambiguous(what) => self.error(
                ProblemCode::FunctionAmbiguous,
                format!(
                    "function {} is ambiguous: {}",
                    shown(),
                    clip(&what.join(", "))
                ),
                PartiqlShape::Dynamic,
            ),
        }
    }

    /// `CAST(operand AS target)`.
    pub(super) fn cast(&mut self, operand: Typed, target: &PartiqlShape) -> Typed {
        let from = operand.ty.kind().unwrap_or(ShapeKind::Dynamic);
        let to = target.kind().unwrap_or(ShapeKind::Dynamic);
        if !can_cast(from, to) {
            return self.error(
                ProblemCode::UndefinedCast,
                format!("no CAST from {} to {}", from.name(), to.name()),
                PartiqlShape::Dynamic,
            );
        }
        // The node carries the target twice (its type and its target). One node: past the limit,
        // the next expression typed is an error node, so its result is not needed here.
        self.charge(shapes::size(target));
        Typed::of(IrRex::cast(target.clone(), operand.rex, target.clone()))
    }

    /// `CASE WHEN c1 THEN r1 ... ELSE default END` over typed branches.
    pub(super) fn case(&mut self, branches: Vec<(Typed, Typed)>, default: Typed) -> Typed {
        let kept: Vec<(Typed, Typed)> = branches
            .into_iter()
            .filter(|(c, _)| can_be_taken(c))
            .collect();
        let mut acc = Accumulator::default();
        for (_, r) in &kept {
            acc.add(r);
        }
        acc.add(&default);
        let (ty, retype) = acc.result();
        let missing = acc.missing();
        // Each value retyped to the result where it is an absent literal, with the marks the
        // CASE has when it collapses to that value (only `collapsed` reads them; the other
        // branches drop them): the value's own, or the result's for a retyped absent literal.
        let fit = |t: Typed| -> (IrRex, Missing) {
            let m = if retype && is_absent_literal(&t.rex) {
                missing.clone()
            } else {
                t.missing
            };
            (retype_absent(t.rex, &ty, retype), m)
        };
        let mut kept = kept.into_iter();
        let mut out: Vec<CaseBranch> = Vec::with_capacity(kept.len());
        if let Some((c, r)) = kept.next() {
            if is_true_literal(&c.rex) {
                // As in the reference typing results: a first branch whose condition is `TRUE`
                // is the whole CASE.
                let kept = self.replaced_reference(&r);
                return Self::collapsed(fit(r), kept);
            }
            out.push(CaseBranch::new(c.rex, fit(r).0));
        }
        for (c, r) in kept {
            out.push(CaseBranch::new(c.rex, fit(r).0));
        }
        let kept = self.replaced_reference(&default);
        let default = fit(default);
        if out.is_empty() {
            // No branch can be taken: the CASE is its default.
            return Self::collapsed(default, kept);
        }
        Typed {
            missing,
            ..Typed::of(IrRex::case(ty, None, out, Some(default.0)))
        }
    }

    /// A CASE that is one of its values: typed as that value, which keeps a replaced WITH
    /// reference's type (`kept`) as its parents see it.
    fn collapsed((rex, missing): (IrRex, Missing), kept: Option<PartiqlShape>) -> Typed {
        match kept {
            Some(ty) => Typed { rex, ty, missing },
            None => Typed {
                missing,
                ..Typed::of(rex)
            },
        }
    }

    /// The type of `t` when it is a WITH reference replaced for its depth.
    fn replaced_reference(&self, t: &Typed) -> Option<PartiqlShape> {
        self.is_replaced_reference(&t.rex, &t.ty)
            .then(|| t.ty.clone())
    }

    /// `COALESCE(args)`.
    pub(super) fn coalesce(&mut self, args: Vec<Typed>) -> Typed {
        let mut acc = Accumulator::default();
        for a in &args {
            acc.add(a);
        }
        let (ty, retype) = acc.result();
        let missing = acc.missing();
        let args = args
            .into_iter()
            .map(|a| retype_absent(a.rex, &ty, retype))
            .collect();
        Typed {
            missing,
            ..Typed::of(IrRex::coalesce(ty, args))
        }
    }

    /// `NULLIF(value, nullifier)`: typed by `value` alone.
    pub(super) fn null_if(&mut self, value: Typed, nullifier: Typed) -> Typed {
        let mut acc = Accumulator::default();
        acc.add(&value);
        let (ty, _) = acc.result();
        Typed {
            missing: acc.missing(),
            ..Typed::of(IrRex::null_if(ty, value.rex, nullifier.rex))
        }
    }

    /// The struct of a star item over a value that is not a row:
    /// `CASE WHEN x IS STRUCT THEN x ELSE {'_n': x} END`.
    pub(super) fn star_case(&mut self, operand: Typed, index: usize) -> Typed {
        // The operand is read three times: two copies, charged before they are made.
        if !self.charge(super::plan_size(&operand.rex).saturating_mul(2)) {
            return self.exhausted_node();
        }
        let condition = self.call(&Callee::Builtin("is_struct"), vec![operand.clone()]);
        // These charges build one node each: past the limit, the next expression typed stops.
        self.charge(shapes::size(&condition.ty).saturating_add(1));
        let name = format!("_{index}");
        let key = IrRex::lit(PartiqlShape::of(Static::String), Value::from(name.as_str()));
        let row = shapes::builder().new_row([StructField::new(&name, operand.ty.clone())]);
        self.charge(shapes::size(&row).saturating_add(2));
        let default = Typed::of(IrRex::struct_(
            row,
            vec![partiql_ir::StructEntry::new(key, operand.rex.clone())],
        ));
        let result = self.case(vec![(condition, operand)], default);
        self.charge(shapes::size(&result.ty).saturating_add(1));
        result
    }

    fn exhausted_node(&self) -> Typed {
        Typed {
            rex: IrRex::error(),
            ty: PartiqlShape::Dynamic,
            missing: Missing::No,
        }
    }
}

/// How the query writes the operator or special form a builtin routine stands for (its hidden
/// name without the prefix), for messages.
fn written(name: &str) -> String {
    let op = match name {
        "plus" | "pos" => "+",
        "minus" | "neg" => "-",
        "times" => "*",
        "divide" => "/",
        "concat" => "||",
        "bitwise_and" => "&",
        "eq" => "=",
        "lt" => "<",
        "lte" => "<=",
        "gt" => ">",
        "gte" => ">=",
        "and" => "AND",
        "or" => "OR",
        "not" => "NOT",
        "like" => "LIKE",
        "like_escape" => "LIKE ... ESCAPE",
        "between" => "BETWEEN",
        "in_collection" | "sql_in_collection" => "IN",
        "overlaps" => "OVERLAPS",
        "is_null" => "IS NULL",
        "is_missing" => "IS MISSING",
        "is_true" => "IS TRUE",
        "is_false" => "IS FALSE",
        "is_unknown" => "IS UNKNOWN",
        "position" => "POSITION",
        "current_user" => "CURRENT_USER",
        "current_date" => "CURRENT_DATE",
        _ => {
            let prefixes = [
                ("is_", "IS "),
                ("trim", "TRIM"),
                ("extract_", "EXTRACT "),
                ("date_add_", "DATE_ADD "),
                ("date_diff_", "DATE_DIFF "),
                ("coll_", "COLL_"),
            ];
            for (p, w) in prefixes {
                if let Some(rest) = name.strip_prefix(p) {
                    return match p {
                        "trim" => w.to_string(),
                        _ => format!("{w}{}", rest.to_ascii_uppercase()),
                    };
                }
            }
            return clip(name);
        }
    };
    op.to_string()
}

/// The plan-size units of a routine reference: its parameter and return types and its name.
pub(super) fn routine_size(r: &RoutineRef) -> usize {
    let types = r
        .params()
        .iter()
        .map(shapes::size)
        .fold(shapes::size(r.returns()), usize::saturating_add);
    let name = r
        .name()
        .to_string()
        .len()
        .saturating_add(r.specific().len());
    types.saturating_add(shapes::text_units(name))
}

pub(super) fn kinds_text(types: &[PartiqlShape]) -> String {
    types
        .iter()
        .map(|t| t.kind().map_or("?", |k| k.name()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Whether a node is the literal `NULL` or `MISSING`.
fn is_absent_literal(rex: &IrRex) -> bool {
    matches!(
        rex.op(),
        RexOp::Lit {
            value: Value::Null | Value::Missing,
            ..
        }
    )
}

/// Whether a `CASE` branch of `condition` can be taken: its condition is a `BOOL`, or may be one.
/// Other branches are dropped.
pub(super) fn can_be_taken(condition: &Typed) -> bool {
    matches!(
        condition.ty.kind(),
        Some(ShapeKind::Bool | ShapeKind::Dynamic | ShapeKind::Variant)
    )
}

pub(super) fn is_true_literal(rex: &IrRex) -> bool {
    matches!(
        (rex.op(), rex.ty().kind()),
        (
            RexOp::Lit {
                value: Value::Boolean(true),
                ..
            },
            Some(ShapeKind::Bool)
        )
    )
}

/// With `retype`, a `NULL` or `MISSING` literal retyped to the result type `ty`; any other node
/// as it is (no coercion is added, as in the reference typing results).
fn retype_absent(rex: IrRex, ty: &PartiqlShape, retype: bool) -> IrRex {
    if retype && is_absent_literal(&rex) {
        let (_, op) = rex.into_parts();
        IrRex::from_parts(ty.clone(), op)
    } else {
        rex
    }
}

/// The result type of `CASE` and `COALESCE` (SQL:1999 9.3 as the reference typing results
/// apply it): the supertype of the values that are not `NULL` or `MISSING` literals, step by
/// step, `DYNAMIC` once a step has none or a value is `DYNAMIC`; then
/// - no such value: `DYNAMIC`;
/// - a `DYNAMIC`, row, struct or collection supertype: the one type of the values if they all
///   have it, else `DYNAMIC`;
/// - all `DECIMAL`: `DECIMAL` of the largest precision and the largest scale;
/// - all `CHAR`, `VARCHAR` or `STRING`: `STRING` if one is, else `VARCHAR` if one is, else
///   `CHAR`, of the largest length;
/// - else the supertype.
///
/// In the last three cases the `NULL` and `MISSING` literals among the values are retyped to
/// the result ([`Accumulator::result`]'s flag).
///
/// The result keeps the first value's MISSING marks ([`Accumulator::missing`]) when all the
/// values have one type that is not recomputed (`DECIMAL` and text are): the reference types
/// the result as that value.
#[derive(Default)]
pub(super) struct Accumulator {
    supertype: Option<PartiqlShape>,
    types: Vec<PartiqlShape>,
    /// The first value's marks, while all the values have its type.
    first: Option<Missing>,
    same: bool,
}

impl Accumulator {
    pub(super) fn add(&mut self, t: &Typed) {
        if is_absent_literal(&t.rex) {
            return;
        }
        let ty = &t.ty;
        if self.types.is_empty() {
            self.first = Some(t.missing.clone());
            self.same = true;
        } else if self.same && self.types[0] != *ty {
            self.same = false;
        }
        self.types.push(ty.clone());
        self.supertype = Some(match self.supertype.take() {
            None => ty.clone(),
            Some(s) if s.kind() == Some(ShapeKind::Dynamic) => s,
            Some(_) if ty.kind() == Some(ShapeKind::Dynamic) => ty.clone(),
            Some(s) if &s == ty => s,
            Some(s) => common_supertype(&s, ty).unwrap_or(PartiqlShape::Dynamic),
        });
    }

    /// The result type, and whether absent literals are retyped to it.
    pub(super) fn result(&self) -> (PartiqlShape, bool) {
        let Some(s) = &self.supertype else {
            return (PartiqlShape::Dynamic, false);
        };
        let ty = match s.kind() {
            Some(
                ShapeKind::Dynamic
                | ShapeKind::Row
                | ShapeKind::Struct
                | ShapeKind::Bag
                | ShapeKind::Array,
            )
            | None => return (shapes::any_of(&self.types), false),
            Some(ShapeKind::Decimal) => self.decimal().unwrap_or_else(|| s.clone()),
            Some(ShapeKind::Char | ShapeKind::Varchar | ShapeKind::String) => {
                self.text().unwrap_or_else(|| s.clone())
            }
            _ => s.clone(),
        };
        (ty, true)
    }

    /// The MISSING marks of the result: the first value's when all the values have its type
    /// and the result is that type (not a recomputed `DECIMAL` or text type). This is for parity
    /// with the reference typer, which types the result as that first value. The value at run
    /// time can differ: `COALESCE(a, b)` with `a` always MISSING and `b` NULL is NULL, yet it is
    /// marked as always MISSING. No typing record has that shape.
    pub(super) fn missing(&self) -> Missing {
        match (&self.first, self.types.first().and_then(PartiqlShape::kind)) {
            (
                _,
                Some(ShapeKind::Decimal | ShapeKind::Char | ShapeKind::Varchar | ShapeKind::String),
            ) => Missing::No,
            (Some(first), _) if self.same => first.clone(),
            _ => Missing::No,
        }
    }

    fn decimal(&self) -> Option<PartiqlShape> {
        let (mut p, mut s) = (0, 0);
        for t in &self.types {
            match static_of(t)? {
                Static::DecimalP(tp, ts) => {
                    p = p.max(*tp);
                    s = s.max(*ts);
                }
                _ => return None,
            }
        }
        Some(PartiqlShape::of(Static::DecimalP(p, s)))
    }

    fn text(&self) -> Option<PartiqlShape> {
        let (mut string, mut varchar, mut len) = (false, false, 0);
        for t in &self.types {
            match static_of(t)? {
                Static::String => string = true,
                Static::StringVarying(n) => {
                    varchar = true;
                    len = len.max(*n);
                }
                Static::StringFixed(n) => len = len.max(*n),
                _ => return None,
            }
        }
        Some(PartiqlShape::of(if string {
            Static::String
        } else if varchar {
            Static::StringVarying(len)
        } else {
            Static::StringFixed(len)
        }))
    }
}

fn static_of(t: &PartiqlShape) -> Option<&Static> {
    match t {
        PartiqlShape::Static(s) => Some(s.ty()),
        _ => None,
    }
}

//! The typer: types the untyped plan bottom-up, resolving variables, and builds the
//! [`partiql_ir`] plan.
//!
//! Typing rules (calls, casts and `CASE` forms: see [`calls`]; routine resolution: see
//! [`routines`]):
//! - literals carry the type conversion gave them; `NULL` and `MISSING` are `Undefined`;
//! - a scan's binding is its source's element type (`DYNAMIC` for `DYNAMIC`, the value itself
//!   for a non-collection); a filter keeps its input's schema; a projection's bindings are its
//!   expressions' types; `SELECT VALUE` is a `BAG` of its constructor's type, or an `ARRAY`
//!   when its relation is ordered (a sort orders it; a projection, filter, limit, offset or
//!   distinct keeps its input's order; a join or an aggregation is unordered);
//! - a join's bindings are its left side's then its right side's, with their types (an outer
//!   join does not widen them); the right side of an inner or left join sees the left side's
//!   bindings one scope out. A right side that refers to them is planned as a correlate over a
//!   filter of the right side by the condition; else the condition is typed over both sides;
//! - an aggregation binds its calls' results (`$agg_0`, ...) then its keys; each call is the
//!   overload exactly matching its arguments' types, else the last one that takes them (with
//!   casts); a name of several parts that names no binding may name a key by its qualifier;
//! - LIMIT and OFFSET take a number; a scalar subquery is the type of its row's single column;
//! - paths: see [`Typer::path_key`], [`Typer::path_symbol`], [`Typer::path_index`];
//! - a struct constructor whose keys are all string literals is a `ROW` of its fields in order
//!   (duplicates kept), else a `STRUCT`; a collection's element type is
//!   [`shapes::collapse_literals`] of its values' types (`DYNAMIC` when empty);
//! - `TUPLEUNION` concatenates the fields of `ROW` arguments; the `TUPLEUNION` of `SELECT *`
//!   and `x.*` items becomes a struct constructor when every argument is a row;
//! - `FROM x AS v AT i` binds `v` as a scan does, then `i` as a `BIGINT`; `UNPIVOT`: see
//!   [`Typer::unpivot`]; `PIVOT` is an open `STRUCT`;
//! - `UNION`, `INTERSECT` and `EXCEPT`: see [`setops`]; EXCLUDE: see [`exclude`]; `WITH`: see
//!   [`with`].
//!
//! Table schemas are first normalized to the typer's type set ([`shapes::normalize`]).
//!
//! A failed expression reports a problem and becomes an error node, typed `Dynamic` in the plan;
//! for typing its parents, some failures count as `Undefined` (an unresolved variable, a key
//! step on a non-struct or a key a row does not have) and the others as `Dynamic`.

mod calls;
mod exclude;
mod missing;
mod routines;
mod scope;
mod setops;
pub(crate) mod shapes;
mod with;

use std::rc::Rc;

use partiql_catalog::typed::{resolve_table, IdentPart, Identifier, ResolveError, Session};
use partiql_ir::{
    Collation, JoinType, Measure, QualifiedName, Rel as IrRel, RelField, RelType, Rex as IrRex,
    RexOp, StructEntry, WindowFunction, WindowSignature,
};
use partiql_types::{PartiqlShape, ShapeKind, Static, StructField};
use partiql_value::Value;

use crate::internal::{
    self, AggCall, CollKind, JoinKind, LitType, Rel, RelOp, Rex, TupleUnionArg, VarScope,
};
use crate::problems::{Problem, ProblemCode};
use missing::Missing;
use routines::AggResolution;
use scope::{Binding, Root, Schema, Scopes, Strategy};

/// A typed expression: the plan node and the type its parents see (which differs from the
/// node's own type only for an error node).
#[derive(Debug, Clone)]
struct Typed {
    rex: IrRex,
    ty: PartiqlShape,
    /// Which parts of the value always evaluate to `MISSING` (see [`missing`] and [`calls`]).
    missing: Missing,
}

impl Typed {
    fn of(rex: IrRex) -> Self {
        let ty = rex.ty().clone();
        Typed {
            rex,
            ty,
            missing: Missing::No,
        }
    }
}

pub(crate) struct Typer<'s> {
    session: &'s Session,
    problems: &'s mut Vec<Problem>,
    /// Whether a size limit was reported (it is reported once).
    limited: bool,
    /// Whether typing stopped (a set operation's sides have no common type): the rest of the
    /// statement is not typed, reports nothing more, and the statement is an error node.
    aborted: bool,
    /// The size of the plan built so far for the statement, from the work of converting it
    /// ([`crate::MAX_PLAN_SIZE`]).
    size: usize,
    /// When the relation just typed is a set operation with no columns, what it is: one whose
    /// sides have no common column types (or have such a set operation as a side), or an `OUTER`
    /// one over failed sides. Its enclosing `SELECT VALUE` then stops typing (see
    /// [`Typer::stop_at_failed_set_op`]).
    set_op_failed: Option<&'static str>,
    /// How many calls, casts, simple CASE comparisons and aggregation calls the expression being
    /// typed is an argument or operand of (see [`with`]: what retyping an inlined WITH element
    /// does not reach). The set of such contexts is the one `tpc_ds/query75` records, kept for
    /// parity; others (a searched CASE branch, a constructor, a path root) have no record and
    /// are not opaque.
    opaque: usize,
    /// The `ALWAYS_MISSING` problems reported outside of any [`Typer::opaque`] context so far:
    /// those that retyping the expression again would report again (see [`with`]).
    recurring_missing: usize,
    /// The exclusions (one per binding an EXCLUDE removes paths from) typed outside of any
    /// [`Typer::opaque`] context so far: those whose paths retyping the expression again reports
    /// as matching nothing (see [`with`]).
    recurring_exclusions: usize,
    /// The WITH elements typed so far, visible to the rest of the statement (see [`with`]).
    withs: Vec<with::Element>,
    /// Whether a reference to a WITH element is inlined ([`crate::PlannerOptions::inline_with`]).
    inline_with: bool,
    /// The levels of the plan known to sit above the relation or expression being typed: each
    /// relation, and each expression that always holds what it is made of in a node of its own
    /// (see [`own_level`]). It is a lower bound, so a WITH element inlined where it is
    /// referenced is bounded by the depth left there ([`Typer::with_reference`]) without
    /// replacing a copy that fits; the check of the whole plan bounds the rest.
    depth: usize,
    /// Whether a WITH reference is bounded by the depth left at it ([`Typer::bounding_references`]).
    bound_references: bool,
    /// Whether a WITH element's own query is being typed: its references are left to the check
    /// of the element where it sits, as when references are not bounded.
    in_element: bool,
    /// Whether a WITH element was inlined at a reference.
    inlined: bool,
    /// Why a set operation's side could not be retyped, and the names of the fields it sits in
    /// (innermost first, the column last), for its message.
    declined: Option<(String, Vec<String>)>,
    /// For each nested query block (`SELECT`, subquery, row-value subquery, `PIVOT`) being typed, innermost last,
    /// the number of scopes around it. A [`Rex::GroupKey`] `depth` blocks below a grouped
    /// projection reads the scopes around the `depth`-th block out: the projection's, as
    /// conversion counts the same blocks between the two.
    blocks: Vec<usize>,
}

impl<'s> Typer<'s> {
    /// A typer whose plan size starts at `size` (the conversion's work and copies: one budget
    /// for the statement).
    pub(crate) fn new(session: &'s Session, problems: &'s mut Vec<Problem>, size: usize) -> Self {
        // A limit reported while converting is not reported again.
        let limited = problems
            .iter()
            .any(|p| p.code() == ProblemCode::LimitExceeded);
        Typer {
            session,
            problems,
            limited,
            aborted: false,
            size,
            set_op_failed: None,
            opaque: 0,
            recurring_missing: 0,
            recurring_exclusions: 0,
            withs: Vec::new(),
            inline_with: true,
            depth: 0,
            bound_references: false,
            in_element: false,
            inlined: false,
            declined: None,
            blocks: Vec::new(),
        }
    }

    /// This typer, inlining a reference to a WITH element or not (see [`with`]).
    pub(crate) fn inlining_with(mut self, inline: bool) -> Self {
        self.inline_with = inline;
        self
    }

    /// The typer that replaces a WITH reference too deep where it is inlined (see
    /// [`Typer::with_reference`]). The check runs before the typer knows whether the plan keeps
    /// the copy (a CASE branch that cannot be taken, a call that does not resolve drop theirs), so
    /// a statement is typed so only when it is too deep without it.
    pub(crate) fn bounding_references(mut self) -> Self {
        self.bound_references = true;
        self
    }

    /// Whether typing inlined a WITH element at a reference (only then can bounding references
    /// change the plan).
    pub(crate) fn inlined(&self) -> bool {
        self.inlined
    }

    /// Adds `units` to the statement's plan size; past [`crate::MAX_PLAN_SIZE`] reports the limit
    /// (once) and returns `false`.
    fn charge(&mut self, units: usize) -> bool {
        self.size = self.size.saturating_add(units);
        if self.size > crate::MAX_PLAN_SIZE {
            self.limit_exceeded(&format!(
                "the plan would be too large (limit: {} units of plan nodes, type size and the work of converting the query)",
                crate::MAX_PLAN_SIZE
            ));
            return false;
        }
        true
    }

    fn exhausted(&self) -> bool {
        self.size > crate::MAX_PLAN_SIZE
    }

    fn limit_exceeded(&mut self, message: &str) {
        if !self.limited && !self.aborted {
            self.limited = true;
            self.problems
                .push(Problem::new(ProblemCode::LimitExceeded, message));
        }
    }

    /// Types the statement's expression, which sees no bindings and resolves tables first.
    pub(crate) fn statement(&mut self, root: &Rex) -> IrRex {
        let scopes = Scopes::default().push(Rc::new(vec![]));
        let rex = self.rex(root, &scopes, Strategy::Global).rex;
        if self.aborted {
            return IrRex::error();
        }
        // A failed set operation is always consumed by the query that holds it.
        debug_assert!(
            self.set_op_failed.is_none(),
            "a failed set operation was not consumed"
        );
        rex
    }

    /// After typing a query's relation: when it is a failed set operation, reports an internal
    /// error and stops typing, as the reference typing results do (`unionSchemaCases/009`): its
    /// `SELECT VALUE` has no column to construct its values from.
    fn stop_at_failed_set_op(&mut self) {
        if let Some(what) = std::mem::take(&mut self.set_op_failed) {
            self.report(
                ProblemCode::InternalError,
                format!("typing stopped at {what}"),
            );
            self.abort();
        }
    }

    /// Runs `f` with `levels` more plan levels known above what it types ([`Typer::depth`]).
    fn deeper<T>(&mut self, levels: usize, f: impl FnOnce(&mut Self) -> T) -> T {
        self.depth = self.depth.saturating_add(levels);
        let out = f(self);
        self.depth -= levels;
        out
    }

    /// Runs `f` as the typing of an argument or operand (see [`Typer::opaque`]).
    fn opaquely<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        self.opaque += 1;
        let out = f(self);
        self.opaque -= 1;
        out
    }

    /// Stops typing the statement: the rest is not typed and reports nothing more.
    fn abort(&mut self) {
        self.aborted = true;
    }

    /// Reports `code` and returns an error node that its parents see as `ty`: DYNAMIC or MISSING,
    /// as only a replaced WITH reference is seen as another type
    /// ([`Typer::is_replaced_reference`]).
    fn error(&mut self, code: ProblemCode, message: impl Into<String>, ty: PartiqlShape) -> Typed {
        debug_assert!(
            matches!(ty, PartiqlShape::Dynamic | PartiqlShape::Undefined),
            "an error node seen as {ty:?} would be taken for a replaced WITH reference"
        );
        self.report(code, message);
        // An error node always evaluates to `MISSING`, as in the reference typing results.
        Typed {
            rex: IrRex::error(),
            ty,
            missing: Missing::Always,
        }
    }

    /// Reports `code`; past [`crate::MAX_PROBLEMS`] problems, or when its message would take the
    /// plan past [`crate::MAX_PLAN_SIZE`], reports the limit (once) instead.
    /// (A simple `CASE` types its operand once per `WHEN`, repeating its problems, so nested
    /// ones would multiply them.)
    fn report(&mut self, code: ProblemCode, message: impl Into<String>) {
        if self.aborted {
            return;
        }
        if self.problems.len() >= crate::MAX_PROBLEMS {
            self.limit_exceeded("too many problems: no more are reported");
            return;
        }
        let problem = Problem::new(code, message);
        // A problem's message is kept until planning ends, so it counts toward the plan size;
        // one that would take the plan past it is not reported (the limit is, instead).
        if !self.charge(shapes::text_units(problem.message().len()).saturating_add(1)) {
            return;
        }
        self.problems.push(problem);
    }

    /// Types a relation, charging its schema to the plan size twice: once in the plan, once as
    /// the scope its parent sees. Past the plan size limit the relation is an error (a scan of
    /// an error node), as every other part past it is.
    fn rel(&mut self, rel: &Rel, outer: &Scopes) -> TypedRel {
        // Each relation is a level of the plan above what it holds.
        let out = self.deeper(1, |t| t.rel_at(rel, outer));
        let schema_size = out
            .rel
            .ty()
            .fields()
            .iter()
            .map(|f| shapes::size(f.ty()))
            .fold(names_size(&out.rel), usize::saturating_add);
        if !self.charge(shapes::cast_units(schema_size)) {
            return self.error_rel(rel);
        }
        out
    }

    fn rel_at(&mut self, rel: &Rel, outer: &Scopes) -> TypedRel {
        match &rel.op {
            RelOp::Scan(rex) => {
                let t = self.rex(rex, &outer.push(Rc::new(vec![])), Strategy::Global);
                let element = shapes::source_element(&t.ty);
                let missing = source_missing(&t);
                let ty = relation(&rel.bindings, [element], false);
                TypedRel {
                    rel: IrRel::scan(ty, t.rex),
                    missing: vec![missing],
                    qualifiers: vec![None],
                    hidden: Vec::new(),
                    hides: None,
                }
            }
            RelOp::Iterate(rex) => {
                let t = self.rex(rex, &outer.push(Rc::new(vec![])), Strategy::Global);
                let element = shapes::source_element(&t.ty);
                let missing = source_missing(&t);
                // The position is typed BIGINT, never MISSING, whatever the source, as in the
                // reference typing results. At run time it is MISSING over a bag or a value that
                // is no collection (spec 5.1.1); the type does not narrow for that.
                let ty = relation(
                    &rel.bindings,
                    [element, PartiqlShape::of(Static::Int64)],
                    false,
                );
                TypedRel {
                    rel: IrRel::iterate(ty, t.rex),
                    missing: vec![missing, Missing::No],
                    qualifiers: vec![None, None],
                    hidden: Vec::new(),
                    hides: None,
                }
            }
            RelOp::Unpivot(rex) => self.unpivot(rel, rex, outer),
            RelOp::Filter(input, predicate) => {
                // The predicate's type is not checked, as in the reference typing results.
                let input = self.rel(input, outer);
                let p = self.rex(predicate, &input.scope(outer), Strategy::Local);
                TypedRel {
                    rel: IrRel::filter(input.rel.ty().clone(), input.rel, p.rex),
                    missing: input.missing,
                    qualifiers: input.qualifiers,
                    hidden: input.hidden,
                    hides: input.hides,
                }
            }
            RelOp::Project(input, projections) => {
                let input = self.rel(input, outer);
                let scopes = input.scope(outer);
                let typed: Vec<Typed> = projections
                    .iter()
                    .map(|p| self.rex(p, &scopes, Strategy::Local))
                    .collect();
                // A projection keeps its input's order.
                let ordered = input.rel.ty().is_ordered();
                let ty = relation(&rel.bindings, typed.iter().map(|t| t.ty.clone()), ordered);
                let missing = typed.iter().map(|t| t.missing.clone()).collect();
                TypedRel {
                    rel: IrRel::project(ty, input.rel, typed.into_iter().map(|t| t.rex).collect()),
                    missing,
                    qualifiers: vec![None; rel.bindings.len()],
                    hidden: Vec::new(),
                    hides: None,
                }
            }
            RelOp::Join(left, right, condition, kind) => {
                self.join(left, right, condition, *kind, outer)
            }
            RelOp::Aggregate(input, calls, groups) => {
                self.aggregate(rel, input, calls, groups, outer)
            }
            RelOp::Sort(input, keys) => {
                let input = self.rel(input, outer);
                let scopes = input.scope(outer);
                let collations = keys
                    .iter()
                    .map(|k| {
                        let t = self.rex(&k.rex, &scopes, Strategy::Local);
                        Collation::new(t.rex, k.order, k.nulls)
                    })
                    .collect();
                let (fields, _) = input.rel.ty().clone().into_parts();
                // A sort orders its input.
                TypedRel {
                    rel: IrRel::sort(RelType::new(fields, true), input.rel, collations),
                    missing: input.missing,
                    qualifiers: input.qualifiers,
                    hidden: input.hidden,
                    hides: input.hides,
                }
            }
            RelOp::Window(input, call, partitions, keys) => {
                self.window(rel, input, call, partitions, keys, outer)
            }
            RelOp::Limit(input, limit) => {
                let input = self.rel(input, outer);
                let (limit, _) = self.limit_value("LIMIT", limit, &input, outer);
                TypedRel {
                    rel: IrRel::limit(input.rel.ty().clone(), input.rel, limit),
                    missing: input.missing,
                    qualifiers: input.qualifiers,
                    hidden: input.hidden,
                    hides: input.hides,
                }
            }
            RelOp::Offset(input, offset) => {
                let input = self.rel(input, outer);
                let (offset, failed) = self.limit_value("OFFSET", offset, &input, outer);
                let ty = input.rel.ty().clone();
                // As in the reference typing results, an OFFSET that is not a number is planned as
                // a LIMIT of the error node.
                let rel = if failed {
                    IrRel::limit(ty, input.rel, offset)
                } else {
                    IrRel::offset(ty, input.rel, offset)
                };
                TypedRel {
                    rel,
                    missing: input.missing,
                    qualifiers: input.qualifiers,
                    hidden: input.hidden,
                    hides: input.hides,
                }
            }
            RelOp::Distinct(input) => {
                let input = self.rel(input, outer);
                TypedRel {
                    rel: IrRel::distinct(input.rel.ty().clone(), input.rel),
                    missing: input.missing,
                    qualifiers: input.qualifiers,
                    hidden: input.hidden,
                    hides: input.hides,
                }
            }
            RelOp::SetOp {
                kind,
                all,
                outer: is_outer,
                left,
                right,
            } => self.set_op(rel, *kind, *all, *is_outer, (left, right), outer),
            RelOp::Exclude(input, paths) => self.exclude(input, paths, outer),
            RelOp::With(input, elements) => self.with(input, elements, outer),
            RelOp::Error => self.error_rel(rel),
        }
    }

    /// Types an expression, charging its node and type to the plan size. Once the plan is too
    /// large, the rest of the statement is planned as error nodes, which costs nothing more.
    fn rex(&mut self, rex: &Rex, scopes: &Scopes, strategy: Strategy) -> Typed {
        if self.exhausted() || self.aborted {
            return Typed {
                rex: IrRex::error(),
                ty: PartiqlShape::Dynamic,
                missing: Missing::No,
            };
        }
        let block = matches!(
            rex,
            Rex::Select(_) | Rex::Subquery(_) | Rex::RowSubquery(_) | Rex::Pivot(_)
        );
        if block {
            self.blocks.push(scopes.len());
        }
        let t = self.deeper(usize::from(own_level(rex)), |t| {
            t.rex_at(rex, scopes, strategy)
        });
        if block {
            self.blocks.pop();
        }
        // The node is built already; past the limit, the next expression typed is an error node.
        self.charge(
            shapes::size(t.rex.ty())
                .saturating_add(literal_size(&t.rex))
                .saturating_add(1),
        );
        t
    }

    fn rex_at(&mut self, rex: &Rex, scopes: &Scopes, strategy: Strategy) -> Typed {
        match rex {
            Rex::Lit(value, ty) => Typed {
                rex: IrRex::lit(lit_type(*ty), value.clone()),
                ty: lit_type(*ty),
                missing: Missing::always(matches!(value, Value::Missing)),
            },
            Rex::Var(id, scope) => {
                let strategy = match scope {
                    VarScope::Default => strategy,
                    VarScope::Local => Strategy::Local,
                };
                match self.resolve(id, scopes, strategy) {
                    Some(resolved) => self.rex(&resolved, scopes, strategy),
                    // A lookup the budget stopped is not reported as unresolved.
                    None if self.exhausted() => Typed {
                        rex: IrRex::error(),
                        ty: PartiqlShape::Dynamic,
                        missing: Missing::No,
                    },
                    None => self.error(
                        ProblemCode::VarRefNotFound,
                        var_not_found_message(&id.to_string(), &scopes.local_names_text()),
                        PartiqlShape::Undefined,
                    ),
                }
            }
            Rex::Local { depth, offset } => {
                let b = scopes
                    .get(*depth, *offset)
                    .expect("a resolved variable is in scope");
                let missing = b.missing.clone();
                Typed {
                    missing,
                    ..Typed::of(IrRex::var(b.ty.clone(), *depth, *offset))
                }
            }
            Rex::Table(name, schema) => Typed::of(IrRex::table(schema.clone(), name.clone())),
            Rex::With(index) => self.with_reference(*index),
            Rex::GroupKey {
                depth,
                alias,
                written,
                names,
                fields,
            } => self.group_key(*depth, alias, written, (names, fields), scopes, strategy),
            Rex::WindowValue(_) => self.error(
                ProblemCode::InternalError,
                "a window function call's value outside its query block",
                PartiqlShape::Dynamic,
            ),
            Rex::PathKey(root, key) => {
                let root = self.rex(root, scopes, strategy);
                let key = self.rex(key, scopes, strategy);
                self.path_key(root, key)
            }
            Rex::PathSymbol(root, symbol) => {
                let root = self.rex(root, scopes, strategy);
                self.path_symbol(root, symbol, scopes)
            }
            Rex::PathIndex(root, index) => {
                let root = self.rex(root, scopes, strategy);
                let index = self.rex(index, scopes, strategy);
                self.path_index(root, index)
            }
            Rex::Collection(kind, values) => {
                let values: Vec<Typed> = values
                    .iter()
                    .map(|v| self.rex(v, scopes, strategy))
                    .collect();
                let element = if values.is_empty() {
                    PartiqlShape::Dynamic
                } else {
                    shapes::collapse_literals(&values.iter().map(|v| &v.ty).collect::<Vec<_>>())
                };
                let missing = Missing::of_element(collection_element_missing(&values));
                let values = values.into_iter().map(|v| v.rex).collect();
                Typed {
                    missing,
                    ..Typed::of(match kind {
                        CollKind::Bag => IrRex::bag(shapes::builder().new_bag_of(element), values),
                        CollKind::Array => {
                            IrRex::array(shapes::builder().new_array_of(element), values)
                        }
                    })
                }
            }
            Rex::Struct(fields) => {
                let fields: Vec<(Typed, Typed)> = fields
                    .iter()
                    .map(|(k, v)| (self.rex(k, scopes, strategy), self.rex(v, scopes, strategy)))
                    .collect();
                // A row keeps its fields' marks; a `STRUCT` knows no fields.
                let missing = fields
                    .iter()
                    .map(|(k, v)| {
                        string_literal(&k.rex).map(|n| (n.to_string(), v.missing.clone()))
                    })
                    .collect::<Option<Vec<_>>>()
                    .map_or(Missing::No, Missing::row);
                Typed {
                    missing,
                    ..Typed::of(struct_of(fields))
                }
            }
            Rex::TupleUnion(args) => self.tuple_union(args, scopes, strategy),
            Rex::Call(callee, args) => {
                let args =
                    self.opaquely(|t| args.iter().map(|a| t.rex(a, scopes, strategy)).collect());
                self.call(callee, args)
            }
            Rex::Cast(operand, target) => {
                let operand = self.opaquely(|t| t.rex(operand, scopes, strategy));
                self.cast(operand, target)
            }
            Rex::Case(operand, branches, default) => {
                let mut typed = Vec::with_capacity(branches.len());
                // Whether the CASE is a node of its own: a branch that can be taken comes first and
                // its condition is no `TRUE` literal (see `Typer::case`). Only then is a value
                // known to sit under it ([`Typer::depth`]); a condition always is.
                let mut built = false;
                let mut first = true;
                for (when, then) in branches {
                    // A condition that holds a kept copy is taken and no TRUE literal, so the CASE
                    // is a node above it (any other condition is dropped, or follows a TRUE one
                    // that is the whole CASE).
                    let condition = self.deeper(1, |t| match operand {
                        // A simple CASE compares its operand with each WHEN value. (Under the `=`
                        // call, but not counted: it casts them first, unless they are DYNAMIC.)
                        Some(operand) => {
                            let args = t.opaquely(|t| {
                                vec![
                                    t.rex(operand, scopes, strategy),
                                    t.rex(when, scopes, strategy),
                                ]
                            });
                            let eq = t.call(&internal::Callee::Builtin("eq"), args);
                            // As for each expression: the next one typed stops past the limit.
                            t.charge(shapes::size(&eq.ty).saturating_add(1));
                            eq
                        }
                        None => t.rex(when, scopes, strategy),
                    });
                    // A branch that cannot be taken is dropped, so its value's level is moot.
                    let taken = calls::can_be_taken(&condition);
                    if first && taken {
                        first = false;
                        built = !calls::is_true_literal(&condition.rex);
                    }
                    let then = self.deeper(usize::from(built), |t| t.rex(then, scopes, strategy));
                    typed.push((condition, then));
                }
                // Not under the CASE when it is its default: then it is dropped, or it is the CASE.
                let default = self.deeper(usize::from(built), |t| t.rex(default, scopes, strategy));
                self.case(typed, default)
            }
            Rex::Coalesce(args) => {
                let args = args.iter().map(|a| self.rex(a, scopes, strategy)).collect();
                self.coalesce(args)
            }
            Rex::NullIf(value, nullifier) => {
                let value = self.rex(value, scopes, strategy);
                let nullifier = self.rex(nullifier, scopes, strategy);
                self.null_if(value, nullifier)
            }
            Rex::Select(rel) => {
                let typed = self.rel(rel, scopes);
                let (rel, element) = (typed.rel, typed.missing.into_iter().next());
                self.stop_at_failed_set_op();
                let row = rel
                    .ty()
                    .fields()
                    .first()
                    .map(|f| f.ty().clone())
                    .unwrap_or(PartiqlShape::Dynamic);
                let constructor = IrRex::var(row.clone(), 0, 0);
                // An ordered relation's values are an array.
                let ty = if rel.ty().is_ordered() {
                    shapes::builder().new_array_of(row)
                } else {
                    shapes::builder().new_bag_of(row)
                };
                let rel = self.retype_for_select(rel, &ty);
                // The collection is not marked itself; its element keeps the row's marks.
                Typed {
                    missing: Missing::of_element(element.unwrap_or_default()),
                    ..Typed::of(IrRex::select(ty, rel, constructor))
                }
            }
            Rex::Subquery(rel) => self.subquery(rel, scopes),
            Rex::RowSubquery(rel) => self.row_subquery(rel, scopes),
            Rex::Pivot(rel) => {
                // Not reachable otherwise: the converter builds a projection of the two.
                let (input, key, value) = match &rel.op {
                    RelOp::Project(input, parts) if parts.len() == 2 => {
                        (input, &parts[0], &parts[1])
                    }
                    _ => {
                        return self.error(
                            ProblemCode::InternalError,
                            "a PIVOT without its key and value",
                            PartiqlShape::Dynamic,
                        )
                    }
                };
                let input = self.rel(input, scopes);
                let inner = input.scope(scopes);
                let key = self.rex(key, &inner, Strategy::Local);
                let value = self.rex(value, &inner, Strategy::Local);
                // The fields are known only when the query runs.
                let ty = shapes::builder().new_struct_of_dyn();
                Typed::of(IrRex::pivot(ty, input.rel, key.rex, value.rex))
            }
            Rex::Failed(operand) => {
                // Typed for its problems only.
                let _ = self.rex(operand, scopes, strategy);
                Typed {
                    rex: IrRex::error(),
                    ty: PartiqlShape::Dynamic,
                    missing: Missing::No,
                }
            }
            Rex::Error => Typed {
                rex: IrRex::error(),
                ty: PartiqlShape::Dynamic,
                missing: Missing::No,
            },
        }
    }

    /// `UNPIVOT x AS v AT k`, as in the reference typing results: over a `ROW` the key is a
    /// `STRING` and the value the type of its fields when they all have one, else `DYNAMIC` (an
    /// empty row too); over an open `STRUCT` the key is a `STRING` and the value `DYNAMIC`; over
    /// a `DYNAMIC` value both are `DYNAMIC` (it may be a map, whose keys need not be strings),
    /// and over a `VARIANT` value too, following the reference typer's rule (no reference
    /// typing result covers `VARIANT`). Over another value (a `MAP` included) it reports
    /// [`ProblemCode::NotImplemented`], naming the value's type (by its kind name, as the
    /// typer's other messages do).
    fn unpivot(&mut self, rel: &Rel, rex: &Rex, outer: &Scopes) -> TypedRel {
        let t = self.rex(rex, &outer.push(Rc::new(vec![])), Strategy::Global);
        let string = || PartiqlShape::of(Static::String);
        let types = match t.ty.kind() {
            _ if shapes::is_dynamic(&t.ty) => Some((PartiqlShape::Dynamic, PartiqlShape::Dynamic)),
            Some(ShapeKind::Row) => match shapes::row_fields(&t.ty) {
                Some(fields) if !fields.is_empty() => {
                    Some((string(), shapes::any_of(fields.iter().map(|(_, ty)| *ty))))
                }
                Some(_) => Some((string(), PartiqlShape::Dynamic)),
                None => None,
            },
            Some(ShapeKind::Struct) => Some((string(), PartiqlShape::Dynamic)),
            // TODO: the reference typer binds a `MAP`'s key and value types, and a `STRING` key
            // and the value's own type for any other value.
            _ => None,
        };
        let Some((key, value)) = types else {
            // A shape without a kind is normalized to `DYNAMIC` before it gets here; the
            // parenthetical is left out rather than naming a type.
            let kind =
                t.ty.kind()
                    .map_or(String::new(), |k| format!(" ({})", k.name()));
            self.report(
                ProblemCode::NotImplemented,
                format!("not implemented yet: UNPIVOT of a value that is not a struct{kind}"),
            );
            return self.error_rel(rel);
        };
        // The value is the fields' one type when they share it, which keeps the first field's
        // marks (as a path step does).
        let value_missing = match shapes::row_fields(&t.ty) {
            Some(fields) => t
                .missing
                .field(&t.ty, &(0..fields.len()).collect::<Vec<_>>()),
            None => Missing::No,
        };
        let ty = relation(&rel.bindings, [key, value], false);
        TypedRel {
            rel: IrRel::unpivot(ty, t.rex),
            missing: vec![Missing::No, value_missing],
            qualifiers: vec![None, None],
            hidden: Vec::new(),
            hides: None,
        }
    }

    /// A join. The right side sees the left side's bindings as an outer scope for an inner or
    /// left join (not for a right or full join, which is always a join). When it refers to
    /// them, the join is a correlated join (a lateral join): the
    /// condition, typed over the right side with the left side as its outer scope, filters the
    /// right side. Otherwise the condition is typed over the bindings of both sides. A join's
    /// bindings are the left side's then the right side's, their types unchanged by an outer
    /// join, as in the reference typing results.
    fn join(
        &mut self,
        left: &Rel,
        right: &Rel,
        condition: &Rex,
        kind: JoinKind,
        outer: &Scopes,
    ) -> TypedRel {
        let lhs = self.rel(left, outer);
        let stack = match kind {
            JoinKind::Inner | JoinKind::Left => outer.push(lhs.schema()),
            JoinKind::Right | JoinKind::Full => outer.clone(),
        };
        let rhs = self.rel(right, &stack);
        let fields: Vec<RelField> = lhs
            .rel
            .ty()
            .fields()
            .iter()
            .chain(rhs.rel.ty().fields())
            .cloned()
            .collect();
        let ty = RelType::new(fields, false);
        let missing: Vec<Missing> = lhs.missing.iter().chain(&rhs.missing).cloned().collect();
        let qualifiers: Vec<_> = lhs
            .qualifiers
            .iter()
            .chain(&rhs.qualifiers)
            .cloned()
            .collect();
        let join_type = match kind {
            JoinKind::Inner => JoinType::Inner,
            JoinKind::Left => JoinType::Left,
            JoinKind::Right => JoinType::Right,
            JoinKind::Full => JoinType::Full,
        };
        // The right side of a right or full join does not see the left side: what it refers to
        // out of it is an enclosing query's binding, which a join may read.
        let lateral = matches!(kind, JoinKind::Inner | JoinKind::Left);
        let rel = if lateral && has_outer_reference(&rhs.rel) {
            let scopes = stack.push(rhs.schema());
            let c = self.rex(condition, &scopes, Strategy::Local);
            let rhs_ty = rhs.rel.ty().clone();
            let filtered = IrRel::filter(rhs_ty, rhs.rel, c.rex);
            IrRel::correlate(ty, lhs.rel, filtered, join_type)
        } else {
            let scopes = outer.push(schema_of(&ty, &missing, &qualifiers));
            let c = self.rex(condition, &scopes, Strategy::Local);
            IrRel::join(ty, lhs.rel, rhs.rel, c.rex, join_type)
        };
        TypedRel {
            rel,
            missing,
            qualifiers,
            hidden: Vec::new(),
            hides: None,
        }
    }

    /// An aggregation: each call resolves its aggregation ([`routines::resolve_agg`]; `COUNT(*)`
    /// is `count(1)`), its arguments cast as the resolution says; the bindings are the calls'
    /// return types then the keys' types, qualified as conversion says. When a call does not
    /// resolve, its problem is reported (after typing every call) and the aggregation is an
    /// error.
    fn aggregate(
        &mut self,
        rel: &Rel,
        input: &Rel,
        calls: &[AggCall],
        groups: &[Rex],
        outer: &Scopes,
    ) -> TypedRel {
        let input = self.rel(input, outer);
        let from = input.schema();
        let scopes = outer.push(from.clone());
        let mut measures = Vec::with_capacity(calls.len());
        let mut types = Vec::with_capacity(calls.len() + groups.len());
        let mut failures = Vec::new();
        for call in calls {
            let typed: Vec<Typed> = self.opaquely(|t| {
                call.args
                    .iter()
                    .map(|a| t.rex(a, &scopes, Strategy::Local))
                    .collect()
            });
            let arity = typed.len();
            let args = if arity == 0 && call.name.matches("count") {
                vec![Typed::of(IrRex::lit(
                    PartiqlShape::of(Static::Int32),
                    Value::from(1),
                ))]
            } else {
                typed
            };
            let arg_types: Vec<PartiqlShape> = args.iter().map(|a| a.ty.clone()).collect();
            let name = clip(call.name.text());
            match routines::resolve_agg(self.session, &call.name, arity, &arg_types) {
                AggResolution::Static {
                    routine,
                    casts,
                    returns,
                } => {
                    if !self.charge(calls::routine_size(&routine)) {
                        return self.error_rel(rel);
                    }
                    let mut cast_args = Vec::with_capacity(args.len());
                    for (a, cast) in args.into_iter().zip(casts) {
                        match cast {
                            None => cast_args.push(a.rex),
                            Some(target) => {
                                if !self.charge(shapes::cast_units(shapes::size(&target))) {
                                    return self.error_rel(rel);
                                }
                                cast_args.push(IrRex::cast(target.clone(), a.rex, target));
                            }
                        }
                    }
                    let args = cast_args;
                    measures.push(Measure::new(*routine, args, call.distinct));
                    types.push(returns);
                }
                AggResolution::NotFound => failures.push((
                    ProblemCode::FunctionNotFound,
                    format!("aggregation {name} not found for {arity} arguments"),
                )),
                AggResolution::TypeMismatch => failures.push((
                    ProblemCode::FunctionTypeMismatch,
                    format!(
                        "no overload of the aggregation {name} takes ({})",
                        calls::kinds_text(&arg_types)
                    ),
                )),
                AggResolution::Ambiguous(what) => failures.push((
                    ProblemCode::FunctionAmbiguous,
                    format!(
                        "aggregation {name} is ambiguous: {}",
                        clip(&what.join(", "))
                    ),
                )),
            }
        }
        if !failures.is_empty() {
            for (code, message) in failures {
                self.report(code, message);
            }
            return self.error_rel(rel);
        }
        // A call's result is unmarked; a key keeps its marks, as the reference keeps its type.
        let mut missing = vec![Missing::No; measures.len()];
        let groups: Vec<IrRex> = groups
            .iter()
            .map(|g| {
                let t = self.rex(g, &scopes, Strategy::Local);
                types.push(t.ty);
                missing.push(t.missing);
                t.rex
            })
            .collect();
        let ty = relation(&rel.bindings, types, false);
        let qualifier = rel.qualifier.clone().map(Rc::new);
        TypedRel {
            rel: IrRel::aggregate(ty, input.rel, measures, groups),
            missing,
            qualifiers: vec![qualifier; rel.bindings.len()],
            hidden: Vec::new(),
            hides: Some(from),
        }
    }

    /// A window function call over `input`, as the reference typing results (release 1.6.1)
    /// type it: each window reports [`ProblemCode::Experimental`], and `IGNORE NULLS`
    /// [`ProblemCode::FeatureNotSupported`] (the call is still typed). `RANK`, `DENSE_RANK` and
    /// `ROW_NUMBER` are `BIGINT`; `LEAD` and `LAG` take the types of their arguments and return
    /// the common type of the value and the default (as `COALESCE` of the two is typed);
    /// `PERCENT_RANK` and `CUME_DIST` have no signature there: they report
    /// [`ProblemCode::FunctionNotFound`] and are `DYNAMIC`. The window binds the input's bindings,
    /// then the call's value; it is unordered.
    fn window(
        &mut self,
        rel: &Rel,
        input: &Rel,
        call: &internal::WindowCall,
        partitions: &[Rex],
        keys: &[internal::SortKey],
        outer: &Scopes,
    ) -> TypedRel {
        self.report(ProblemCode::Experimental, "experimental: window operator");
        let input = self.rel(input, outer);
        let scopes = input.scope(outer);
        let args: Vec<Typed> = call
            .args
            .iter()
            .map(|a| self.rex(a, &scopes, Strategy::Local))
            .collect();
        if call.ignore_nulls {
            self.report(
                ProblemCode::FeatureNotSupported,
                "not supported: IGNORE NULLS",
            );
        }
        let (params, returns) = match (call.name, args.as_slice()) {
            ("rank" | "dense_rank" | "row_number", []) => (vec![], PartiqlShape::of(Static::Int64)),
            ("lead" | "lag", [value, _, default]) => {
                let mut acc = calls::Accumulator::default();
                acc.add(value);
                acc.add(default);
                let (returns, _) = acc.result();
                (args.iter().map(|a| a.ty.clone()).collect(), returns)
            }
            _ => {
                self.report(
                    ProblemCode::FunctionNotFound,
                    format!(
                        "window function {} is not supported (it has no signature)",
                        clip(&call.written)
                    ),
                );
                (vec![], PartiqlShape::Dynamic)
            }
        };
        let signature_size = params
            .iter()
            .chain([&returns])
            .map(shapes::size)
            .fold(1, usize::saturating_add);
        if !self.charge(signature_size) {
            return self.error_rel(rel);
        }
        let partitions = partitions
            .iter()
            .map(|p| self.rex(p, &scopes, Strategy::Local).rex)
            .collect();
        let collations = keys
            .iter()
            .map(|k| {
                let t = self.rex(&k.rex, &scopes, Strategy::Local);
                Collation::new(t.rex, k.order, k.nulls)
            })
            .collect();
        let (mut fields, _) = input.rel.ty().clone().into_parts();
        let name = rel.bindings.last().cloned().unwrap_or_default();
        fields.push(RelField::new(name, returns.clone()));
        let signature = WindowSignature::new(call.name, params, returns, call.ignore_nulls);
        let function = WindowFunction::new(signature, args.into_iter().map(|a| a.rex).collect());
        let mut missing = input.missing;
        // TODO: a window call's result is unmarked here; whether the reference typer keeps a
        // value's marks through `LAG` or `LEAD` is not checked yet.
        missing.push(Missing::No);
        let mut qualifiers = input.qualifiers;
        qualifiers.push(None);
        // The call's value is referenced by its position, not its name, which a binding of the
        // input may have too.
        let mut hidden = input.hidden;
        hidden.resize(qualifiers.len() - 1, false);
        hidden.push(true);
        TypedRel {
            rel: IrRel::window(
                RelType::new(fields, false),
                None,
                input.rel,
                vec![],
                vec![function],
                collations,
                partitions,
            ),
            missing,
            qualifiers,
            hidden,
            hides: input.hides,
        }
    }

    /// The relation of `rel`'s bindings that could not be typed: a scan of an error node.
    fn error_rel(&mut self, rel: &Rel) -> TypedRel {
        let ty = relation(
            &rel.bindings,
            rel.bindings.iter().map(|_| PartiqlShape::Dynamic),
            false,
        );
        TypedRel {
            rel: IrRel::scan(ty, IrRex::error()),
            missing: vec![Missing::No; rel.bindings.len()],
            qualifiers: vec![rel.qualifier.clone().map(Rc::new); rel.bindings.len()],
            hidden: Vec::new(),
            hides: None,
        }
    }

    /// The value of the `clause` (LIMIT or OFFSET), typed over `input` with tables first; one that
    /// is not a number (`TINYINT` .. `DOUBLE`, `NUMERIC`, `DECIMAL`; not `NULL`, `MISSING` or
    /// `DYNAMIC`) is an error node, and `true`.
    fn limit_value(
        &mut self,
        clause: &str,
        rex: &Rex,
        input: &TypedRel,
        outer: &Scopes,
    ) -> (IrRex, bool) {
        let t = self.rex(rex, &input.scope(outer), Strategy::Global);
        let numeric = matches!(
            t.ty.kind(),
            Some(
                ShapeKind::TinyInt
                    | ShapeKind::SmallInt
                    | ShapeKind::Integer
                    | ShapeKind::BigInt
                    | ShapeKind::Numeric
                    | ShapeKind::Decimal
                    | ShapeKind::Real
                    | ShapeKind::Double
            )
        );
        if numeric {
            return (t.rex, false);
        }
        let found = t.ty.kind().map_or("a value of unknown type", |k| k.name());
        self.report(
            ProblemCode::TypeUnexpected,
            format!("{clause} expects a number, found {found}"),
        );
        (IrRex::error(), true)
    }

    /// A subquery coerced to a row value ([`Rex::RowSubquery`]): typed `ARRAY` of an unspecified
    /// element, with no degree check, as in the reference typing results (release 1.6.1; no
    /// typing record has one). Where its rows are of unknown columns (`DYNAMIC`, `VARIANT`) it
    /// is typed the same: the reference does not plan one, and the type does not depend on the
    /// row.
    fn row_subquery(&mut self, rel: &Rel, scopes: &Scopes) -> Typed {
        // TODO: retype the subquery's EXCLUDE variables, as for a scalar subquery (see the
        // TODO in [`Typer::subquery`]).
        let rel = self.rel(rel, scopes).rel;
        self.stop_at_failed_set_op();
        let row = subquery_row(&rel);
        match row.kind() {
            Some(ShapeKind::Row | ShapeKind::Dynamic | ShapeKind::Variant) => {}
            _ => {
                return self.error(
                    ProblemCode::InternalError,
                    "a subquery whose rows are not rows cannot be coerced to a row value",
                    PartiqlShape::Dynamic,
                );
            }
        }
        let constructor = IrRex::var(row, 0, 0);
        let ty = shapes::builder().new_array_of_dyn();
        Typed::of(IrRex::subquery(ty, rel, constructor, false))
    }

    /// A GROUP BY key read in a query block nested in the grouped block's projection
    /// ([`Rex::GroupKey`]): `written`, where a scope nested in that projection binds a first
    /// name of the key's variables, or qualifies a binding by it (a nested aggregation's, whose
    /// qualified names are its own), or may have one of `fields` as a field of a binding, a
    /// FROM source a nested aggregation hides from the read counting as a binding; else
    /// the binding `alias` as the grouped projection sees it, which no nested scope can capture.
    /// The lookups are charged as name and field lookups are.
    fn group_key(
        &mut self,
        depth: u32,
        alias: &IdentPart,
        written: &Rex,
        (names, fields): (&[IdentPart], &[IdentPart]),
        scopes: &Scopes,
        strategy: Strategy,
    ) -> Typed {
        // Not reachable from a query: conversion makes a key read only in a nested block, at
        // its depth below the projection.
        let at = (self.blocks.len())
            .checked_sub(depth as usize)
            .filter(|_| depth > 0)
            .and_then(|i| self.blocks.get(i).copied())
            .filter(|at| *at > 0 && *at <= scopes.len());
        let Some(at) = at else {
            return self.error(
                ProblemCode::InternalError,
                "a GROUP BY key is read outside its query block",
                PartiqlShape::Dynamic,
            );
        };
        let (projection, nested) = scopes.split(at);
        let aggregated = nested.hidden_by_aggregations();
        let lookups = names
            .iter()
            .map(|p| {
                shapes::lookup_units(
                    nested
                        .binding_count()
                        .saturating_add(aggregated.binding_count()),
                    p.text().len(),
                )
            })
            .chain(fields.iter().map(|_| {
                nested
                    .field_count()
                    .saturating_add(aggregated.field_count())
            }))
            .chain([shapes::lookup_units(
                projection.binding_count(),
                alias.text().len(),
            )])
            .fold(0, usize::saturating_add);
        if !self.charge(lookups) {
            return Typed {
                rex: IrRex::error(),
                ty: PartiqlShape::Dynamic,
                missing: Missing::No,
            };
        }
        let own = |p: &IdentPart| {
            [&nested, &aggregated]
                .iter()
                .any(|s| s.find_root(p) != Root::Absent || s.qualifies(p))
        };
        let rebound = names.iter().any(own)
            || fields
                .iter()
                .any(|p| nested.may_have_field(p) || aggregated.may_have_field(p));
        if rebound {
            return self.rex(written, scopes, strategy);
        }
        match projection.find_root(alias) {
            Root::Found(depth, offset) => {
                let depth = u32::try_from(nested.len())
                    .ok()
                    .and_then(|n| depth.checked_add(n));
                match depth {
                    Some(depth) => self.rex(&Rex::Local { depth, offset }, scopes, strategy),
                    // Not reachable from a query: nesting is bounded far below `u32::MAX`.
                    None => self.error(
                        ProblemCode::InternalError,
                        "a GROUP BY key is nested too deep",
                        PartiqlShape::Dynamic,
                    ),
                }
            }
            // A name the aggregation binds twice (the projection itself would look it up
            // further, among tables and fields, which nested scopes may capture).
            Root::Ambiguous | Root::Absent => self.error(
                ProblemCode::VarRefNotFound,
                var_not_found_message(&alias.to_string(), &projection.local_names_text()),
                PartiqlShape::Undefined,
            ),
        }
    }

    /// A scalar subquery: typed as a `SELECT VALUE` over its relation, of the type of the single
    /// column of its row (`DYNAMIC` for a dynamic row).
    fn subquery(&mut self, rel: &Rel, scopes: &Scopes) -> Typed {
        // TODO: retype the subquery's EXCLUDE variables (`Typer::retype_exclusions`) as the
        // reference typer does, as the result of the subquery's `SELECT`; they keep their
        // bindings' types for now. [`Typer::row_subquery`] has the same gap.
        let typed = self.rel(rel, scopes);
        let (rel, marks) = (
            typed.rel,
            typed.missing.into_iter().next().unwrap_or_default(),
        );
        self.stop_at_failed_set_op();
        let row = subquery_row(&rel);
        let constructor = IrRex::var(row.clone(), 0, 0);
        // The single column keeps its marks.
        let mut missing = Missing::No;
        let ty = match row.kind() {
            Some(ShapeKind::Dynamic | ShapeKind::Variant) => PartiqlShape::Dynamic,
            Some(ShapeKind::Row) => {
                missing = marks.fields(&row).into_iter().next().unwrap_or_default();
                let fields = shapes::row_fields(&row).unwrap_or_default();
                if fields.len() != 1 {
                    self.report(
                        ProblemCode::DegreeViolationScalarSubquery,
                        format!("a scalar subquery selects one column, not {}", fields.len()),
                    );
                }
                fields
                    .first()
                    .map_or(PartiqlShape::Dynamic, |(_, t)| (*t).clone())
            }
            _ => {
                // The reference typing results plan no query with such a subquery.
                return self.error(
                    ProblemCode::InternalError,
                    "a subquery whose rows are not rows of known columns cannot be coerced",
                    PartiqlShape::Dynamic,
                );
            }
        };
        Typed {
            missing,
            ..Typed::of(IrRex::subquery(ty, rel, constructor, true))
        }
    }

    /// What `id` refers to, as an untyped expression over resolved variables and tables, or
    /// `None`.
    fn resolve(&mut self, id: &Identifier, scopes: &Scopes, strategy: Strategy) -> Option<Rex> {
        // Past the limit nothing resolves: a lookup that reaches it does not fall through to the
        // next.
        #[derive(Clone, Copy)]
        enum Lookup {
            Name,
            Table,
            Field,
        }
        let order = match strategy {
            Strategy::Local => [Lookup::Name, Lookup::Table, Lookup::Field],
            Strategy::Global => [Lookup::Table, Lookup::Name, Lookup::Field],
        };
        for lookup in order {
            if self.exhausted() {
                return None;
            }
            let found = match lookup {
                Lookup::Name => self.resolve_name(id, scopes),
                Lookup::Table => self.resolve_table(id),
                Lookup::Field => self.resolve_field(id, scopes),
            };
            if found.is_some() {
                return found;
            }
        }
        None
    }

    /// A binding whose value has a field named by `id`'s first part; all of `id` is a path on it.
    /// Charges the fields the lookup scans (every row field in scope), found or not.
    fn resolve_field(&mut self, id: &Identifier, scopes: &Scopes) -> Option<Rex> {
        let head = id.parts().next()?;
        if !self.charge(scopes.field_count()) {
            return None;
        }
        let (depth, offset) = scopes.match_struct(head)?;
        Some(internal::to_path(Rex::Local { depth, offset }, id.parts()))
    }

    /// A local binding named by `id`'s first part, the other parts a path on it; else, for a
    /// name of several parts, the binding it names with its qualifier.
    fn resolve_name(&mut self, id: &Identifier, scopes: &Scopes) -> Option<Rex> {
        let mut parts = id.parts();
        let head = parts.next()?;
        // A lookup scans the bindings in scope (an aggregation may bind many), each comparison
        // up to the name's length.
        let text = id
            .parts()
            .map(|p| p.text().len())
            .fold(0, usize::saturating_add);
        let per_binding = shapes::lookup_units(1, text);
        if !self.charge(shapes::lookup_units(scopes.binding_count(), text)) {
            return None;
        }
        let root = scopes.find_root(head);
        // A lookup that reaches the WITH elements' scope (they are not inlined, see [`with`])
        // scans them too, charged as a lookup among inlined elements is.
        let reached_elements = match root {
            Root::Found(depth, offset) => scopes.get(depth, offset).is_some_and(|b| b.with_element),
            Root::Absent => true,
            Root::Ambiguous => false,
        };
        let elements = scopes.with_element_count();
        if reached_elements && elements > 0 && !self.charge(elements.saturating_mul(per_binding)) {
            return None;
        }
        match root {
            Root::Found(depth, offset) => {
                return Some(internal::to_path(Rex::Local { depth, offset }, parts))
            }
            // As in the reference typing results, a name bound twice in the innermost scope that
            // binds it is not looked up further out, nor among the WITH elements; it may still
            // name a binding by its qualifier, below.
            Root::Ambiguous => {}
            Root::Absent => {
                // A WITH element's name is looked up after every scope's bindings (the reference
                // keeps the elements in the outermost scope); its other parts are a path on it.
                if let Some(index) = self.with_named(head, id) {
                    return Some(internal::to_path(Rex::With(index), parts));
                }
            }
        }
        let all: Vec<&partiql_catalog::typed::IdentPart> = id.parts().collect();
        if all.len() < 2 {
            return None;
        }
        let (depth, offset) = scopes.match_qualified(&all)?;
        Some(Rex::Local { depth, offset })
    }

    /// A table named by a prefix of `id`; the other parts are a path on it.
    fn resolve_table(&mut self, id: &Identifier) -> Option<Rex> {
        match resolve_table(self.session, id) {
            Ok(Some(found)) => {
                let t = found.table();
                let name = QualifiedName::new(
                    found.catalog(),
                    t.name().namespace().levels().iter().cloned(),
                    t.name().name(),
                );
                let root = Rex::Table(name, shapes::normalize(t.schema()));
                Some(internal::to_path(root, found.path()))
            }
            Ok(None) => None,
            // A regular catalog qualifier that matches several catalogs ignoring case is the
            // query's problem, not the planner's: the name is left to the later lookups, and is
            // reported as unresolved (`not found, or ambiguous`) only if none of them resolves it.
            Err(ResolveError::CatalogNameAmbiguous(_)) => None,
            Err(e) => {
                self.report(ProblemCode::InternalError, clip(&e.to_string()));
                None
            }
        }
    }

    /// A key step `root[key]` with a string key:
    /// - on `DYNAMIC` (or `VARIANT`): `DYNAMIC`;
    /// - a key that is not a `STRING`: never succeeds (seen as `DYNAMIC`);
    /// - on a non-struct: never succeeds (seen as `Undefined`);
    /// - a key that is not a string literal: `DYNAMIC`;
    /// - on a `STRUCT`: `DYNAMIC`; on a `ROW`: the type of its fields with exactly that name
    ///   (`DYNAMIC` if they differ), and never succeeds (`Undefined`) when there is none.
    fn path_key(&mut self, root: Typed, key: Typed) -> Typed {
        if shapes::is_dynamic(&root.ty) {
            return Typed::of(IrRex::path_key(PartiqlShape::Dynamic, root.rex, key.rex));
        }
        if root.ty.kind() == Some(ShapeKind::Map) {
            return self.error(
                ProblemCode::NotImplemented,
                "not implemented yet: map key access",
                PartiqlShape::Dynamic,
            );
        }
        if key.ty.kind() != Some(ShapeKind::String) {
            return self.error(
                ProblemCode::PathKeyNeverSucceeds,
                "the key of a key step is not a string",
                PartiqlShape::Dynamic,
            );
        }
        if !root.ty.is_struct() {
            return self.error(
                ProblemCode::PathKeyNeverSucceeds,
                "a key step on a value that is not a struct",
                PartiqlShape::Undefined,
            );
        }
        let Some(text) = string_literal(&key.rex) else {
            return Typed::of(IrRex::path_key(PartiqlShape::Dynamic, root.rex, key.rex));
        };
        let mut missing = Missing::No;
        let ty = match shapes::row_fields(&root.ty) {
            None => PartiqlShape::Dynamic,
            Some(fields) => {
                // The lookup scans the row's fields.
                if !self.charge(fields.len()) {
                    return Typed {
                        rex: IrRex::error(),
                        ty: PartiqlShape::Dynamic,
                        missing: Missing::No,
                    };
                }
                let found: Vec<usize> =
                    (0..fields.len()).filter(|&i| fields[i].0 == text).collect();
                if found.is_empty() {
                    return self.error(
                        ProblemCode::PathKeyNeverSucceeds,
                        format!("the row has no field {:?}", clip(text)),
                        PartiqlShape::Undefined,
                    );
                }
                missing = root.missing.field(&root.ty, &found);
                shapes::any_of(found.iter().map(|&i| fields[i].1))
            }
        };
        Typed {
            missing,
            ..Typed::of(IrRex::path_key(ty, root.rex, key.rex))
        }
    }

    /// A symbol step `root.symbol` (names compared ignoring case):
    /// - on `DYNAMIC` (or `VARIANT`): `DYNAMIC`;
    /// - on a non-struct: never succeeds (seen as `DYNAMIC`);
    /// - on a `STRUCT`: a `DYNAMIC` symbol step;
    /// - on a `ROW`: the type of the fields the symbol matches (`DYNAMIC` if they differ); when
    ///   they all have one name, a key step with that exact name; when names differ, a symbol
    ///   step; no field matches: an unresolved variable (seen as `DYNAMIC`).
    fn path_symbol(&mut self, root: Typed, symbol: &str, scopes: &Scopes) -> Typed {
        if shapes::is_dynamic(&root.ty) {
            return Typed::of(IrRex::path_symbol(PartiqlShape::Dynamic, root.rex, symbol));
        }
        if !root.ty.is_struct() {
            return self.error(
                ProblemCode::PathSymbolNeverSucceeds,
                format!(
                    "a symbol step .{} on a value that is not a struct",
                    clip(symbol)
                ),
                PartiqlShape::Dynamic,
            );
        }
        let Some(fields) = shapes::row_fields(&root.ty) else {
            return Typed::of(IrRex::path_symbol(PartiqlShape::Dynamic, root.rex, symbol));
        };
        // The lookup scans the row's fields.
        if !self.charge(fields.len()) {
            return Typed {
                rex: IrRex::error(),
                ty: PartiqlShape::Dynamic,
                missing: Missing::No,
            };
        }
        let positions: Vec<usize> = (0..fields.len())
            .filter(|&i| partiql_catalog::typed::equals_ignore_case(fields[i].0, symbol))
            .collect();
        let matched: Vec<(&str, &PartiqlShape)> = positions.iter().map(|&i| fields[i]).collect();
        if matched.is_empty() {
            // As in the reference typing results: reported as an unresolved variable, but seen
            // as DYNAMIC (a key step without a field is seen as `Undefined`).
            return self.error(
                ProblemCode::VarRefNotFound,
                format!(
                    "field {} not found (in scope: {})",
                    clip(symbol),
                    scopes.local_names_text()
                ),
                PartiqlShape::Dynamic,
            );
        }
        let ty = shapes::any_of(matched.iter().map(|(_, t)| *t));
        let missing = root.missing.field(&root.ty, &positions);
        let first = matched[0].0;
        let rex = if matched.iter().all(|(n, _)| *n == first) {
            let key = IrRex::lit(PartiqlShape::of(Static::String), Value::from(first));
            IrRex::path_key(ty, root.rex, key)
        } else {
            IrRex::path_symbol(ty, root.rex, symbol)
        };
        Typed {
            missing,
            ..Typed::of(rex)
        }
    }

    /// An index step `root[index]`:
    /// - on `DYNAMIC` (or `VARIANT`): `DYNAMIC`;
    /// - an index whose kind is not `TINYINT` .. `BIGINT` or `NUMERIC` (any `NUMERIC`, scaled or
    ///   not, as in the reference typing results), or a root that is not an `ARRAY`: never
    ///   succeeds (seen as `DYNAMIC`);
    /// - else the array's element type.
    fn path_index(&mut self, root: Typed, index: Typed) -> Typed {
        if shapes::is_dynamic(&root.ty) {
            return Typed::of(IrRex::path_index(
                PartiqlShape::Dynamic,
                root.rex,
                index.rex,
            ));
        }
        if root.ty.kind() == Some(ShapeKind::Map) {
            return self.error(
                ProblemCode::NotImplemented,
                "not implemented yet: map index access",
                PartiqlShape::Dynamic,
            );
        }
        let integer = matches!(
            index.ty.kind(),
            Some(
                ShapeKind::TinyInt
                    | ShapeKind::SmallInt
                    | ShapeKind::Integer
                    | ShapeKind::BigInt
                    | ShapeKind::Numeric
            )
        );
        if !integer || root.ty.kind() != Some(ShapeKind::Array) {
            return self.error(
                ProblemCode::PathIndexNeverSucceeds,
                "an index step on a value that is not an array, or with an index that is not an integer",
                PartiqlShape::Dynamic,
            );
        }
        let ty = root
            .ty
            .element_type()
            .cloned()
            .unwrap_or(PartiqlShape::Dynamic);
        Typed {
            missing: root.missing.element(),
            ..Typed::of(IrRex::path_index(ty, root.rex, index.rex))
        }
    }

    /// `TUPLEUNION(args)`. When every argument is a row-typed struct constructor or the operand
    /// of a star item (`x.*`, `SELECT *`) that is a row, the call is the struct of all their
    /// fields in order, a star operand's fields read by key. Otherwise each star item is the
    /// struct of its operand (`CASE WHEN x IS STRUCT THEN x ELSE {'_n': x} END`, `n` its
    /// position), and the arguments' fields are concatenated: a row of them when every argument is a row (absent values ignored), a
    /// `STRUCT` when one is a `STRUCT`, `DYNAMIC` when one is dynamic, and a type mismatch when
    /// one is not a struct.
    fn tuple_union(
        &mut self,
        args: &[TupleUnionArg],
        scopes: &Scopes,
        strategy: Strategy,
    ) -> Typed {
        let mut typed = Vec::with_capacity(args.len());
        for arg in args {
            match arg {
                TupleUnionArg::Expr(e) => typed.push((None, self.rex(e, scopes, strategy))),
                TupleUnionArg::Star(e, index) => {
                    let before = self.problems.len();
                    let t = self.rex(e, scopes, strategy);
                    // A star item tests and reads its operand three times (`CASE WHEN x IS
                    // STRUCT THEN x ELSE {'_n': x} END`), so its problems are reported thrice.
                    // Nested star items multiply them, so past `MAX_PROBLEMS` they are not
                    // repeated.
                    let again: Vec<Problem> = self.problems[before..]
                        .iter()
                        .filter(|p| p.code() != ProblemCode::LimitExceeded)
                        .cloned()
                        .collect();
                    if self
                        .problems
                        .len()
                        .saturating_add(again.len().saturating_mul(2))
                        > crate::MAX_PROBLEMS
                    {
                        self.limit_exceeded("too many problems: star items repeat no more");
                    } else {
                        let units = again
                            .iter()
                            .map(|p| shapes::text_units(p.message().len()) + 1)
                            .fold(0, usize::saturating_add);
                        self.charge(units.saturating_mul(2));
                        self.problems.extend(again.iter().cloned());
                        self.problems.extend(again);
                    }
                    typed.push((Some(*index), t));
                }
            }
        }
        let replaceable = typed.iter().all(|(star, t)| {
            if star.is_some() {
                t.ty.kind() == Some(ShapeKind::Row)
            } else {
                matches!(t.rex.op(), RexOp::Struct { .. }) && t.ty.kind() == Some(ShapeKind::Row)
            }
        });
        if replaceable {
            // Each field reads its star operand, a copy per field: charged before copying.
            let copies: usize = typed
                .iter()
                .filter(|(star, _)| star.is_some())
                .map(|(_, t)| {
                    plan_size(&t.rex)
                        .saturating_mul(shapes::row_fields(&t.ty).map_or(0, |f| f.len()))
                })
                .fold(0, usize::saturating_add);
            if !self.charge(copies) {
                return Typed {
                    rex: IrRex::error(),
                    ty: PartiqlShape::Dynamic,
                    missing: Missing::No,
                };
            }
            let mut fields: Vec<(String, PartiqlShape)> = Vec::new();
            let mut marks: Vec<(String, Missing)> = Vec::new();
            let mut entries = Vec::new();
            for (star, t) in typed {
                marks.extend(field_marks(&t));
                let row: Vec<(String, PartiqlShape)> = shapes::row_fields(&t.ty)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(n, ty)| (n.to_string(), ty.clone()))
                    .collect();
                if star.is_some() {
                    for (name, ty) in &row {
                        let key = IrRex::lit(
                            PartiqlShape::of(Static::String),
                            Value::from(name.as_str()),
                        );
                        let value = IrRex::path_key(ty.clone(), t.rex.clone(), key.clone());
                        entries.push(StructEntry::new(key, value));
                    }
                } else if let (_, RexOp::Struct { fields, .. }) = t.rex.into_parts() {
                    entries.extend(fields);
                }
                fields.extend(row);
            }
            let ty = shapes::builder()
                .new_row(fields.iter().map(|(n, t)| StructField::new(n, t.clone())));
            return Typed {
                missing: Missing::row(marks),
                ..Typed::of(IrRex::struct_(ty, entries))
            };
        }
        // Otherwise a star item is the struct of its operand:
        // `CASE WHEN x IS STRUCT THEN x ELSE {'_n': x} END`.
        let typed: Vec<(Option<usize>, Typed)> = typed
            .into_iter()
            .map(|(star, t)| match star {
                Some(index) => (None, self.star_case(t, index)),
                None => (None, t),
            })
            .collect();
        let mut fields: Vec<(String, PartiqlShape)> = Vec::new();
        let mut marks: Vec<(String, Missing)> = Vec::new();
        let (mut open, mut dynamic, mut other) = (false, false, false);
        for (_, t) in &typed {
            match t.ty.kind() {
                Some(ShapeKind::Unknown) => {}
                Some(ShapeKind::Row) => {
                    marks.extend(field_marks(t));
                    fields.extend(
                        shapes::row_fields(&t.ty)
                            .unwrap_or_default()
                            .into_iter()
                            .map(|(n, ty)| (n.to_string(), ty.clone())),
                    );
                }
                Some(ShapeKind::Struct) => open = true,
                Some(ShapeKind::Dynamic | ShapeKind::Variant) => dynamic = true,
                _ => other = true,
            }
        }
        let (ty, missing) = if other {
            return self.error(
                ProblemCode::FunctionTypeMismatch,
                "TUPLEUNION of a value that is not a struct",
                PartiqlShape::Dynamic,
            );
        } else if dynamic {
            (PartiqlShape::Dynamic, Missing::No)
        } else if open {
            (shapes::builder().new_struct_of_dyn(), Missing::No)
        } else {
            let row = shapes::builder()
                .new_row(fields.iter().map(|(n, t)| StructField::new(n, t.clone())));
            (row, Missing::row(marks))
        };
        Typed {
            missing,
            ..Typed::of(IrRex::spread(
                ty,
                typed.into_iter().map(|(_, t)| t.rex).collect(),
            ))
        }
    }
}

/// Whether `plan` nests deeper than `max` levels, counting along each path its `Rex` and `Rel`
/// nodes and then the depth of the types they carry (every shape a level). Linear in the plan's
/// size, and stops descending past `max`. It counts at least as much as `partiql_ir::validate`'s
/// depth check does for the shapes it nests, so with `max` at half of `partiql_ir::MAX_DEPTH` a
/// plan it accepts passes that check.
pub(crate) fn deeper_than(plan: &partiql_ir::Plan, max: usize) -> bool {
    deeper_than_by(max, Deep::Plan(plan))
}

/// [`deeper_than`] for an expression.
pub(crate) fn rex_deeper_than(rex: &IrRex, max: usize) -> bool {
    deeper_than_by(max, Deep::Rex(rex))
}

/// What [`deeper_than_by`] measures.
enum Deep<'a> {
    Plan(&'a partiql_ir::Plan),
    Rex(&'a IrRex),
}

fn deeper_than_by(max: usize, what: Deep<'_>) -> bool {
    struct Depth {
        cur: usize,
        max: usize,
        over: bool,
    }
    fn shape_depth(shape: &PartiqlShape, budget: usize) -> usize {
        if budget == 0 {
            return 1;
        }
        let nested = match shape {
            PartiqlShape::Static(st) => match st.ty() {
                Static::Struct(s) => s
                    .fields()
                    .map(|f| shape_depth(f.ty(), budget - 1))
                    .max()
                    .unwrap_or(0),
                Static::Array(a) => shape_depth(a.element_type(), budget - 1),
                Static::Bag(b) => shape_depth(b.element_type(), budget - 1),
                Static::Map(m) => shape_depth(m.key_type(), budget - 1)
                    .max(shape_depth(m.value_type(), budget - 1)),
                _ => 0,
            },
            PartiqlShape::AnyOf(any) => any
                .types()
                .map(|t| shape_depth(t, budget - 1))
                .max()
                .unwrap_or(0),
            _ => 0,
        };
        1 + nested
    }
    impl partiql_ir::Visitor for Depth {
        fn visit_rex(&mut self, rex: &IrRex) {
            self.cur += 1;
            if self.cur > self.max {
                self.over = true;
            } else if !self.over {
                partiql_ir::visit::walk_rex(self, rex);
            }
            self.cur -= 1;
        }
        fn visit_rel(&mut self, rel: &IrRel) {
            self.cur += 1;
            if self.cur > self.max {
                self.over = true;
            } else if !self.over {
                partiql_ir::visit::walk_rel(self, rel);
            }
            self.cur -= 1;
        }
        fn visit_shape(&mut self, shape: &PartiqlShape) {
            let room = self.max.saturating_sub(self.cur);
            if self.cur + shape_depth(shape, room) > self.max {
                self.over = true;
            }
        }
    }
    let mut d = Depth {
        cur: 0,
        max,
        over: false,
    };
    match what {
        Deep::Plan(plan) => partiql_ir::Visitor::visit_plan(&mut d, plan),
        Deep::Rex(rex) => partiql_ir::Visitor::visit_rex(&mut d, rex),
    }
    d.over
}

/// Whether the typed plan of `rex` is always a node of its own above the plans of the parts it
/// is made of, when it keeps them: not a variable (the plan of what it names), a `CASE` (which
/// may be one of its branches; it counts for its conditions, and for its values once it is
/// known to be kept), a star item's union (whose fields may be rebuilt) or a leaf.
///
/// TODO(https://github.com/partiql/partiql-lang-rust/issues/801): levels the typer adds without
/// an expression of their own (an implicit cast around an argument, a correlated join's filter)
/// are not counted, so a WITH reference under them can still lose the whole statement.
fn own_level(rex: &Rex) -> bool {
    match rex {
        Rex::Select(_)
        | Rex::Subquery(_)
        | Rex::RowSubquery(_)
        | Rex::Pivot(_)
        | Rex::Call(..)
        | Rex::Cast(..)
        | Rex::PathKey(..)
        | Rex::PathSymbol(..)
        | Rex::PathIndex(..)
        | Rex::Collection(..)
        | Rex::Struct(_)
        | Rex::Coalesce(_)
        | Rex::NullIf(..) => true,
        Rex::Lit(..)
        | Rex::Var(..)
        | Rex::Local { .. }
        | Rex::Table(..)
        | Rex::With(_)
        | Rex::WindowValue(_)
        | Rex::GroupKey { .. }
        | Rex::TupleUnion(_)
        | Rex::Case(..)
        | Rex::Failed(_)
        | Rex::Error => false,
    }
}

/// `text`, cut to at most 200 characters for a problem message (names in the query can be long,
/// and a star item reports its operand's problems three times).
pub(crate) fn clip(text: &str) -> String {
    const MAX: usize = 200;
    match text.char_indices().nth(MAX) {
        None => text.to_string(),
        Some((at, _)) => format!("{}...", &text[..at]),
    }
}

/// The message of [`ProblemCode::VarRefNotFound`] for a variable that resolves to no binding, or
/// to several: `name` is the variable as printed (a delimited part in double quotes) and
/// `in_scope` the names in scope, already clipped. Every such variable is reported through this
/// one function, so they share how the name is printed and the message format. Each caller still
/// builds its own `in_scope` list, so for long or many names the lists can differ.
pub(crate) fn var_not_found_message(name: &str, in_scope: &str) -> String {
    format!(
        "variable {} not found, or ambiguous (in scope: {in_scope})",
        clip(name)
    )
}

/// The size of the text a node holds (a literal's text or bytes, a symbol step's symbol, a
/// table's name), in plan-size text units (0 for other nodes and short text).
fn literal_size(rex: &IrRex) -> usize {
    match rex.op() {
        RexOp::PathSymbol { symbol, .. } => shapes::text_units(symbol.len()),
        RexOp::Table { table, .. } => shapes::text_units(table.to_string().len()),
        RexOp::Lit {
            value: Value::String(s),
            ..
        } => shapes::text_units(s.len()),
        RexOp::Lit {
            value: Value::Blob(b),
            ..
        } => shapes::text_units(b.len()),
        _ => 0,
    }
}

/// The size of a relation's binding names, in plan-size text units.
fn names_size(rel: &IrRel) -> usize {
    rel.ty()
        .fields()
        .iter()
        .map(|f| shapes::text_units(f.name().len()))
        .fold(0, usize::saturating_add)
}

/// The size of `rex` in plan-size units: its `Rex` and `Rel` nodes and the size of every type
/// they carry.
fn plan_size(rex: &IrRex) -> usize {
    struct Count(usize);
    impl partiql_ir::Visitor for Count {
        fn visit_rex(&mut self, rex: &IrRex) {
            self.0 = self.0.saturating_add(literal_size(rex).saturating_add(1));
            partiql_ir::visit::walk_rex(self, rex);
        }
        fn visit_rel(&mut self, rel: &IrRel) {
            self.0 = self.0.saturating_add(names_size(rel).saturating_add(1));
            partiql_ir::visit::walk_rel(self, rel);
        }
        fn visit_shape(&mut self, shape: &PartiqlShape) {
            self.0 = self.0.saturating_add(shapes::size(shape));
        }
    }
    let mut c = Count(0);
    partiql_ir::Visitor::visit_rex(&mut c, rex);
    c.0
}

fn lit_type(ty: LitType) -> PartiqlShape {
    match ty {
        LitType::Bool => PartiqlShape::of(Static::Bool),
        LitType::Integer => PartiqlShape::of(Static::Int32),
        LitType::BigInt => PartiqlShape::of(Static::Int64),
        LitType::Decimal { precision, scale } => {
            PartiqlShape::of(Static::DecimalP(precision, scale))
        }
        LitType::Double => PartiqlShape::of(Static::Float64),
        LitType::String => PartiqlShape::of(Static::String),
        LitType::Absent => PartiqlShape::Undefined,
        LitType::NullInteger => PartiqlShape::of(Static::Int32),
        LitType::DynamicNull => PartiqlShape::Dynamic,
        LitType::Date => PartiqlShape::of(Static::Date),
        LitType::Time(p) => PartiqlShape::of(Static::Time(p)),
        LitType::TimeTz(p) => PartiqlShape::of(Static::TimeTz(p)),
        LitType::Timestamp(p) => PartiqlShape::of(Static::Timestamp(p)),
        LitType::TimestampTz(p) => PartiqlShape::of(Static::TimestampTz(p)),
    }
}

/// The text of a string literal node.
fn string_literal(rex: &IrRex) -> Option<&str> {
    match (rex.op(), rex.ty().kind()) {
        (
            RexOp::Lit {
                value: Value::String(s),
                ..
            },
            Some(ShapeKind::String),
        ) => Some(s.as_str()),
        _ => None,
    }
}

/// A struct constructor: a `ROW` of its fields when every key is a string literal, else a
/// `STRUCT`. A field whose value is `MISSING` stays in the row (typed `Undefined`), as in the
/// reference typing results, although such an attribute is absent at run time.
fn struct_of(fields: Vec<(Typed, Typed)>) -> IrRex {
    let names: Option<Vec<(String, PartiqlShape)>> = fields
        .iter()
        .map(|(k, v)| string_literal(&k.rex).map(|n| (n.to_string(), v.ty.clone())))
        .collect();
    let ty = match &names {
        Some(names) => {
            shapes::builder().new_row(names.iter().map(|(n, t)| StructField::new(n, t.clone())))
        }
        None => shapes::builder().new_struct_of_dyn(),
    };
    let entries = fields
        .into_iter()
        .map(|(k, v)| StructEntry::new(k.rex, v.rex))
        .collect();
    IrRex::struct_(ty, entries)
}

/// Which parts of one value the FROM source `t` ranges over always evaluate to `MISSING`: those
/// of a collection's element, nothing of a `DYNAMIC` value's, and the source's own when it is
/// ranged over as itself.
fn source_missing(t: &Typed) -> Missing {
    match t.ty.kind() {
        Some(ShapeKind::Array | ShapeKind::Bag) => t.missing.element(),
        Some(ShapeKind::Dynamic) => Missing::No,
        _ => t.missing.clone(),
    }
}

/// The marks of a collection constructor's element over `values` (see
/// [`shapes::collapse_literals`]): the parts of the first value of the element's type when the
/// values have one type, or one once absent values are ignored; nothing for an element collapsed
/// from several types. The element is not marked itself, as the reference keeps the parts of
/// such a value's type but not its flag.
///
/// TODO: for rows of several types with the same field names, the reference typer collapses
/// each field to the first of its equal types, which keeps that field's nested marks; such an
/// element is unmarked here.
fn collection_element_missing(values: &[Typed]) -> Missing {
    fn distinct<'a>(vs: impl Iterator<Item = &'a Typed>) -> Option<&'a Typed> {
        let mut first: Option<&Typed> = None;
        for v in vs {
            match first {
                None => first = Some(v),
                Some(f) if f.ty == v.ty => {}
                Some(_) => return None,
            }
        }
        first
    }
    let one = distinct(values.iter()).or_else(|| {
        distinct(
            values
                .iter()
                .filter(|v| v.ty.kind() != Some(ShapeKind::Unknown)),
        )
    });
    one.map_or(Missing::No, |v| v.missing.inside())
}

/// The marks of each field of `t`, a row, by name (see [`Missing::fields`]).
fn field_marks(t: &Typed) -> impl Iterator<Item = (String, Missing)> + '_ {
    let names = shapes::row_fields(&t.ty).unwrap_or_default();
    names
        .into_iter()
        .map(|(n, _)| n.to_string())
        .zip(t.missing.fields(&t.ty))
}

/// A relation type of `names` with `types`.
fn relation(
    names: &[String],
    types: impl IntoIterator<Item = PartiqlShape>,
    ordered: bool,
) -> RelType {
    let fields = names
        .iter()
        .zip(types)
        .map(|(n, t)| RelField::new(n.clone(), t))
        .collect();
    RelType::new(fields, ordered)
}

/// The type of the rows of a subquery's relation `rel` (its first binding; `DYNAMIC` without
/// one).
fn subquery_row(rel: &IrRel) -> PartiqlShape {
    rel.ty()
        .fields()
        .first()
        .map(|f| f.ty().clone())
        .unwrap_or(PartiqlShape::Dynamic)
}

/// A typed relation, with which parts of each of its bindings always evaluate to `MISSING`
/// ([`missing`]), each binding's qualifier, and whether each is hidden from names
/// ([`Binding::hidden`]; none when `hidden` is shorter).
struct TypedRel {
    rel: IrRel,
    missing: Vec<Missing>,
    qualifiers: Vec<Option<Rc<Vec<String>>>>,
    hidden: Vec<bool>,
    /// For an aggregation and the relations that pass its bindings on (HAVING, ORDER BY, LIMIT,
    /// OFFSET, EXCLUDE, ...; not a projection, which binds its own), the scope of the FROM
    /// sources it hides: no name finds them over it, but a GROUP BY key of an enclosing block
    /// read there is still their own ([`Typer::group_key`]).
    hides: Option<Schema>,
}

impl TypedRel {
    /// `outer` with the relation's output as the new innermost scope.
    fn scope(&self, outer: &Scopes) -> Scopes {
        outer.push_hiding(self.schema(), self.hides.clone())
    }

    /// The scope the relation's output forms.
    fn schema(&self) -> Schema {
        let mut schema = schema_of(self.rel.ty(), &self.missing, &self.qualifiers);
        if self.hidden.contains(&true) {
            let bindings = Rc::make_mut(&mut schema);
            for (b, hidden) in bindings.iter_mut().zip(&self.hidden) {
                b.hidden = *hidden;
            }
        }
        schema
    }
}

/// The scope a relation of type `ty` forms.
fn schema_of(ty: &RelType, missing: &[Missing], qualifiers: &[Option<Rc<Vec<String>>>]) -> Schema {
    Rc::new(
        ty.fields()
            .iter()
            .enumerate()
            .map(|(i, f)| Binding {
                name: f.name().to_string(),
                ty: f.ty().clone(),
                missing: missing.get(i).cloned().unwrap_or_default(),
                qualifier: qualifiers.get(i).cloned().flatten(),
                hidden: false,
                with_element: false,
            })
            .collect(),
    )
}

/// Whether `rel` (the right side of a join) refers to the scope just outside it: a variable
/// whose depth is one more than the number of scopes opened between it and `rel`. A `SELECT`,
/// subquery or `PIVOT` expression opens one, and so does the right side of an inner or left
/// join or correlate, which sees its left side ([`Typer::join`]).
fn has_outer_reference(rel: &IrRel) -> bool {
    struct Outer {
        nesting: u32,
        found: bool,
    }
    impl partiql_ir::Visitor for Outer {
        fn visit_rel(&mut self, rel: &IrRel) {
            if self.found {
                return;
            }
            let (left, right, join_type) = match rel.op() {
                partiql_ir::RelOp::Join {
                    left,
                    right,
                    join_type,
                    ..
                }
                | partiql_ir::RelOp::Correlate {
                    left,
                    right,
                    join_type,
                    ..
                } => (left, right, join_type),
                _ => return partiql_ir::visit::walk_rel(self, rel),
            };
            if !matches!(join_type, JoinType::Inner | JoinType::Left) {
                return partiql_ir::visit::walk_rel(self, rel);
            }
            self.visit_rel(left);
            self.nesting += 1;
            self.visit_rel(right);
            self.nesting -= 1;
            if let partiql_ir::RelOp::Join { condition, .. } = rel.op() {
                self.visit_rex(condition);
            }
        }
        fn visit_rex(&mut self, rex: &IrRex) {
            if self.found {
                return;
            }
            match rex.op() {
                RexOp::Var { scope, .. } => self.found = *scope == self.nesting + 1,
                RexOp::Select { .. } | RexOp::Subquery { .. } | RexOp::Pivot { .. } => {
                    self.nesting += 1;
                    partiql_ir::visit::walk_rex(self, rex);
                    self.nesting -= 1;
                }
                _ => partiql_ir::visit::walk_rex(self, rex),
            }
        }
    }
    let mut v = Outer {
        nesting: 0,
        found: false,
    };
    partiql_ir::Visitor::visit_rel(&mut v, rel);
    v.found
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// A session with no tables, for typers built in unit tests.
    pub(crate) fn session() -> Session {
        Session::builder()
            .catalog(partiql_catalog::typed::SYSTEM_CATALOG_NAME)
            .build()
            .unwrap()
    }

    /// The codes of `problems`, in order.
    pub(crate) fn codes(problems: &[Problem]) -> Vec<ProblemCode> {
        problems.iter().map(Problem::code).collect()
    }

    #[test]
    fn a_saturated_charge_stops_at_the_plan_size_limit() {
        let session = session();
        // From an empty plan: the charge saturates, fails, and the limit is reported once.
        let mut problems = Vec::new();
        let mut typer = Typer::new(&session, &mut problems, 0);
        assert!(!typer.charge(usize::MAX));
        assert!(typer.exhausted());
        assert_eq!(typer.size, usize::MAX);
        assert!(!typer.charge(usize::MAX));
        assert!(!typer.charge(1));
        assert_eq!(typer.size, usize::MAX);
        assert_eq!(codes(&problems), [ProblemCode::LimitExceeded]);
        // From just at the limit: still within it, then past it.
        let mut problems = Vec::new();
        let mut typer = Typer::new(&session, &mut problems, crate::MAX_PLAN_SIZE);
        assert!(typer.charge(0));
        assert!(!typer.exhausted());
        assert!(!typer.charge(usize::MAX));
        assert!(typer.exhausted());
        assert_eq!(codes(&problems), [ProblemCode::LimitExceeded]);
    }

    #[test]
    fn a_problem_counts_toward_the_plan_size() {
        let session = session();
        let message = "m".repeat(10 * crate::TEXT_UNIT_BYTES);
        let mut problems = Vec::new();
        let mut typer = Typer::new(&session, &mut problems, 0);
        typer.report(ProblemCode::InternalError, message.clone());
        assert_eq!(typer.size, 11);
        // A problem whose message would take the plan past the limit is not reported: the
        // limit's own problem is the last one.
        let mut problems = Vec::new();
        let mut typer = Typer::new(&session, &mut problems, crate::MAX_PLAN_SIZE - 11);
        typer.report(ProblemCode::InternalError, message.clone());
        typer.report(ProblemCode::InternalError, message);
        assert_eq!(
            codes(&problems),
            [ProblemCode::InternalError, ProblemCode::LimitExceeded]
        );
    }

    /// The internal form of the single statement `sql`.
    fn converted(sql: &str) -> Rex {
        let parsed = partiql_parser::Parser::default().parse(sql).expect(sql);
        let mut problems = Vec::new();
        let rex =
            crate::convert::Converter::new(&mut problems).statement(&parsed.statements[0].node);
        assert!(problems.is_empty(), "{sql}: {problems:?}");
        rex
    }

    /// The relation of the `SELECT` `rex`, down `levels` inputs.
    fn rel_of(rex: &Rex, levels: usize) -> &Rel {
        let Rex::Select(rel) = rex else {
            panic!("not a SELECT: {rex:?}");
        };
        let mut rel: &Rel = rel;
        for _ in 0..levels {
            rel = match &rel.op {
                RelOp::Project(input, _) | RelOp::Aggregate(input, _, _) => input,
                other => panic!("no input: {other:?}"),
            };
        }
        rel
    }

    /// Whether `rel` is a scan of an error node (see [`Typer::error_rel`]).
    fn is_error_rel(rel: &IrRel) -> bool {
        matches!(rel.op(), partiql_ir::RelOp::Scan { rex, .. } if matches!(rex.op(), RexOp::Error { .. }))
    }

    #[test]
    fn a_relation_whose_scope_copy_exceeds_the_limit_is_an_error() {
        let session = session();
        let root = converted("SELECT VALUE 1 FROM <<{'a': 1}>> AS x");
        let scan = rel_of(&root, 1);
        let outer = Scopes::default().push(Rc::new(vec![]));
        // The work of typing the scan itself, then its schema charged on top of it.
        let mut problems = Vec::new();
        let mut typer = Typer::new(&session, &mut problems, 0);
        typer.rel_at(scan, &outer);
        let work = typer.size;
        let mut problems = Vec::new();
        let mut typer = Typer::new(&session, &mut problems, 0);
        let kept = typer.rel(scan, &outer);
        assert!(!is_error_rel(&kept.rel));
        assert!(typer.size > work);
        // With room for the scan only, the schema's charge fails: the scan is not kept.
        let mut problems = Vec::new();
        let mut typer = Typer::new(&session, &mut problems, crate::MAX_PLAN_SIZE - work);
        let out = typer.rel(scan, &outer);
        assert!(typer.exhausted());
        assert!(is_error_rel(&out.rel), "{:?}", out.rel);
        assert_eq!(codes(&problems), [ProblemCode::LimitExceeded]);
    }

    #[test]
    fn an_aggregation_whose_argument_cast_exceeds_the_limit_is_an_error() {
        let session = session();
        // A NULL argument is cast to the type of ANY's parameter.
        let root = converted("SELECT ANY(x.a) AS m FROM <<{'a': NULL}>> AS x");
        let agg = rel_of(&root, 1);
        let RelOp::Aggregate(input, calls, groups) = &agg.op else {
            unreachable!()
        };
        let outer = Scopes::default().push(Rc::new(vec![]));
        let mut problems = Vec::new();
        let mut typer = Typer::new(&session, &mut problems, 0);
        let kept = typer.aggregate(agg, input, calls, groups, &outer);
        let partiql_ir::RelOp::Aggregate { measures, .. } = kept.rel.op() else {
            panic!("{:?}", kept.rel);
        };
        let RexOp::Cast { target, .. } = measures[0].args()[0].op() else {
            panic!("{:?}", measures[0]);
        };
        // The cast is the aggregation's last charge.
        let before_cast = typer.size - shapes::cast_units(shapes::size(target));
        assert!(problems.is_empty());
        // With room for everything before it, the cast's charge fails: no aggregation is kept.
        let mut problems = Vec::new();
        let mut typer = Typer::new(&session, &mut problems, crate::MAX_PLAN_SIZE - before_cast);
        let out = typer.aggregate(agg, input, calls, groups, &outer);
        assert!(typer.exhausted());
        assert!(is_error_rel(&out.rel), "{:?}", out.rel);
        assert_eq!(codes(&problems), [ProblemCode::LimitExceeded]);
    }

    #[test]
    fn a_call_whose_argument_cast_exceeds_the_limit_is_an_error() {
        let session = session();
        // `1 + 1.5e0`: the INT is cast to DOUBLE.
        let args = || {
            vec![
                Typed::of(IrRex::lit(PartiqlShape::of(Static::Int32), Value::from(1))),
                Typed::of(IrRex::lit(
                    PartiqlShape::of(Static::Float64),
                    Value::from(1.5),
                )),
            ]
        };
        let plus = internal::Callee::Builtin("plus");
        let mut problems = Vec::new();
        let mut typer = Typer::new(&session, &mut problems, 0);
        let kept = typer.call(&plus, args());
        let RexOp::Call { args: out, .. } = kept.rex.op() else {
            panic!("{:?}", kept.rex);
        };
        let RexOp::Cast { target, .. } = out[0].op() else {
            panic!("{:?}", out[0]);
        };
        // The cast is the call's last charge.
        let before_cast = typer.size - shapes::cast_units(shapes::size(target));
        assert!(problems.is_empty());
        // With room for everything before it, the cast's charge fails: no call is kept.
        let mut problems = Vec::new();
        let mut typer = Typer::new(&session, &mut problems, crate::MAX_PLAN_SIZE - before_cast);
        let out = typer.call(&plus, args());
        assert!(typer.exhausted());
        assert!(matches!(out.rex.op(), RexOp::Error { .. }), "{:?}", out.rex);
        assert_eq!(codes(&problems), [ProblemCode::LimitExceeded]);
    }
}

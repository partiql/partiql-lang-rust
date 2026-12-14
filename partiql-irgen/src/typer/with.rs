//! `WITH`, as the reference typing results plan it (`tpc_ds/tpc-ds-01`):
//! - the elements are typed once each, in order, each seeing the earlier ones only (a name of
//!   itself or of a later element does not resolve to it), and report their problems once;
//! - a reference to an element is the element's typed query itself, inlined, wherever it is
//!   (a FROM source, an expression, a nested query block); a name resolves to an element after
//!   every scope's bindings and before a qualified name, so a FROM source, which looks tables
//!   up first, takes a table of the same name over an element;
//! - elements may share a name. SQL does not allow that, and neither the reference typer
//!   (release 1.6.1) nor its parser checks it, `WITH RECURSIVE` included, so this is a deliberate
//!   extension: a name resolves to the first element it matches (a regular name ignoring case,
//!   a delimited one not). A later element of that name is typed and kept, reporting its own
//!   problems, but is found only by a name that matches no earlier element (a delimited one);
//!   nothing is reported for an element a name never reaches;
//! - a reference retypes the element where it is, which reports again each `ALWAYS_MISSING` of
//!   a call (`tpc_ds/query75`). It also checks each of the element's exclusions (the paths of
//!   one binding) again. That check expects a root not yet resolved, and a retyped root is
//!   resolved, so a valid path is reported too: `INVALID_EXCLUDE_PATH` once per exclusion per
//!   reference. This is a quirk of the reference typer (release 1.6.1), kept for parity, which
//!   no typing result records. Retyping does not reach what is in a [`Typer::opaque`] context
//!   ([`Typer::with_reference`]). An EXCLUDE root that does not resolve is dropped from the plan
//!   where the element is typed, so it is not checked again: here this typer deliberately
//!   differs from the reference typer, which fails there with an internal error. The repeats
//!   of both kinds double with each level an element is inlined twice; once the problems reach
//!   half of `MAX_PROBLEMS` they stop quietly ([`Typer::can_repeat`]), so the copies never fail
//!   a statement and leave room for the problems after them;
//! - the plan keeps the elements in a `RelWith` over the statement's query, typed as that
//!   query's relation; each element's own type there is the type of the statement's
//!   `SELECT VALUE`, as the reference records it (its query's relation keeps its own type). So
//!   an element's type there is not the type of its value: the elements are for information
//!   only, as every reference is inlined, and no lowering reads them. An element that is not
//!   planned stays an error node typed `DYNAMIC`.
//!
//! With [`crate::PlannerOptions::inline_with`] `false`, the elements are typed and resolved the
//! same way, but nothing is inlined: the `RelWith` opens a scope whose bindings are its elements
//! (each typed as its query), which its input and each later element see, outside the scopes
//! they open; a reference to an element is a variable of that scope, typed as the element's
//! query, and does not report the element's `ALWAYS_MISSING` problems again. An element is
//! found by its name only, after the bindings of every other scope, with a name lookup charged
//! as among inlined elements, never as the binding that has a field of an unqualified name nor
//! by a qualified name. A name that matches several elements binds twice in their scope, so it
//! is ambiguous and not found, as in the reference typer without inlining. Each element in the
//! `RelWith` keeps its own query's type, as a lowering reads it. With no copies, planning
//! charges no more of [`crate::MAX_PLAN_SIZE`] than when inlined and the plan nests no deeper,
//! so past [`crate::MAX_PLAN_SIZE`] or [`crate::MAX_NESTING`] a statement may plan as variables
//! where it does not when inlined.
//! But each element carries the earlier element's type one level deeper, so a chain of
//! elements can nest past `ELEMENT_NESTING` through its types alone, with its query text
//! flat: that element becomes an error node typed `DYNAMIC`, with `NESTING_TOO_DEEP`, and later
//! references to it see `DYNAMIC`.

use partiql_catalog::typed::{IdentPart, Identifier};
use partiql_ir::{Rel as IrRel, RelOp as IrRelOp, Rex as IrRex, RexOp as IrRexOp, WithElement};
use partiql_types::PartiqlShape;

use std::rc::Rc;

use super::scope::{Binding, Scopes, Strategy};
use super::{plan_size, rex_deeper_than, shapes, Missing, Typed, TypedRel, Typer};
use crate::internal::{Rel, Rex};
use crate::problems::ProblemCode;

/// The levels an element may nest: it sits under the statement's `SELECT` and its `RelWith`, so
/// at [`crate::MAX_NESTING`] less those two.
const ELEMENT_NESTING: usize = crate::MAX_NESTING.saturating_sub(2);

/// A typed WITH element visible to the rest of the statement.
pub(super) struct Element {
    name: String,
    typed: Typed,
    /// Its size in units of [`crate::MAX_PLAN_SIZE`]: what each inlined copy costs.
    size: usize,
    /// The `ALWAYS_MISSING` problems each inlined copy reports again.
    recurring: usize,
    /// The exclusions whose paths each inlined copy reports again as matching nothing
    /// (`INVALID_EXCLUDE_PATH`).
    exclusions: usize,
}

impl Typer<'_> {
    /// `WITH elements input`: the elements typed in order, then `input` with all of them visible.
    pub(super) fn with(
        &mut self,
        input: &Rel,
        elements: &[(String, Rex)],
        outer: &Scopes,
    ) -> TypedRel {
        if !self.inline_with {
            return self.with_scope(input, elements, outer);
        }
        let visible = self.withs.len();
        for (name, rex) in elements {
            let before = (self.recurring_missing, self.recurring_exclusions);
            let (typed, too_deep) = self.with_element(name, rex, outer);
            // An element too deep is an error node, which has no calls or exclusions to report
            // again.
            let (recurring, exclusions) = if too_deep {
                (0, 0)
            } else {
                (
                    self.recurring_missing.saturating_sub(before.0),
                    self.recurring_exclusions.saturating_sub(before.1),
                )
            };
            let size = plan_size(&typed.rex);
            self.withs.push(Element {
                name: name.clone(),
                typed,
                size,
                recurring,
                exclusions,
            });
        }
        let input = self.rel(input, outer);
        let typed_elements = self
            .withs
            .drain(visible..)
            .map(|w| WithElement::new(w.name, w.typed.rex))
            .collect();
        TypedRel {
            rel: IrRel::with(input.rel.ty().clone(), input.rel, typed_elements),
            missing: input.missing,
            qualifiers: input.qualifiers,
            hidden: input.hidden,
            hides: input.hides,
        }
    }

    /// `WITH elements input` with references as variables ([`crate::PlannerOptions::inline_with`]
    /// `false`): the elements are the bindings of a scope over `outer`, each typed seeing the
    /// earlier ones, then `input` seeing all of them.
    fn with_scope(&mut self, input: &Rel, elements: &[(String, Rex)], outer: &Scopes) -> TypedRel {
        let mut schema: Rc<Vec<Binding>> = Rc::new(Vec::with_capacity(elements.len()));
        let mut typed_elements = Vec::with_capacity(elements.len());
        for (name, rex) in elements {
            let (typed, _) = self.with_element(name, rex, &outer.push(Rc::clone(&schema)));
            // The binding takes the element's type, not a copy (as an inlined element is kept
            // uncharged), and the scope above was dropped, so this does not copy the bindings.
            Rc::make_mut(&mut schema).push(Binding {
                name: name.clone(),
                ty: typed.ty,
                missing: typed.missing,
                qualifier: None,
                with_element: true,
                hidden: false,
            });
            typed_elements.push(WithElement::new(name.clone(), typed.rex));
        }
        let input = self.rel(input, &outer.push(schema));
        TypedRel {
            rel: IrRel::with(input.rel.ty().clone(), input.rel, typed_elements),
            missing: input.missing,
            qualifiers: input.qualifiers,
            hidden: input.hidden,
            hides: input.hides,
        }
    }

    /// The element `name AS (rex)`, typed in `scopes`, and whether it nests too deeply (it is
    /// then an error node).
    fn with_element(&mut self, name: &str, rex: &Rex, scopes: &Scopes) -> (Typed, bool) {
        // The references in the element's own query are left to this check
        // ([`Typer::with_reference`]).
        let in_element = std::mem::replace(&mut self.in_element, true);
        let typed = self.rex(rex, scopes, Strategy::Local);
        self.in_element = in_element;
        // An inlined element holds the earlier ones, so a chain of them could nest without
        // bound; past the limit where it sits in the plan (under the statement's `SELECT` and its
        // `RelWith`), the element is an error node, and the rest of the plan is kept. As
        // variables, an element holds no other element's plan but does carry its type, so a
        // chain of elements can still nest past the limit in its types: the check catches that
        // too. (`with_scope` ignores the flag only because it reports no problems again.)
        if rex_deeper_than(&typed.rex, ELEMENT_NESTING) {
            let error = self.error(
                ProblemCode::NestingTooDeep,
                format!(
                    "the WITH element {} is nested too deeply (limit: {} plan levels)",
                    crate::convert::quoted(name),
                    crate::MAX_NESTING
                ),
                PartiqlShape::Dynamic,
            );
            return (error, true);
        }
        (typed, false)
    }

    /// Whether `rex`, seen by its parents as `ty`, is a WITH reference replaced for its depth
    /// ([`Typer::with_reference`]): an error node typed as its copy, a query. Every other error
    /// node is seen as DYNAMIC or MISSING (checked in [`Typer::error`]).
    pub(super) fn is_replaced_reference(&self, rex: &IrRex, ty: &PartiqlShape) -> bool {
        self.bound_references
            && matches!(rex.op(), IrRexOp::Error { .. })
            && !matches!(ty, PartiqlShape::Undefined | PartiqlShape::Dynamic)
    }

    /// The index of the first visible WITH element named by `head` (the first part of `id`),
    /// charging the lookup to the plan size.
    pub(super) fn with_named(&mut self, head: &IdentPart, id: &Identifier) -> Option<u32> {
        if self.withs.is_empty() {
            return None;
        }
        let text = id
            .parts()
            .map(|p| p.text().len())
            .fold(0, usize::saturating_add);
        let lookup = self
            .withs
            .len()
            .saturating_mul(shapes::text_units(text).saturating_add(1));
        if !self.charge(lookup) {
            return None;
        }
        let index = self.withs.iter().position(|w| head.matches(&w.name))?;
        u32::try_from(index).ok()
    }

    /// A reference to the `index`-th visible WITH element: a copy of its typed query, charged to
    /// the plan size. The copy adds the depth of the place it is inlined: when bounding references
    /// ([`Typer::bounding_references`]), a copy deeper than the levels left there (past
    /// [`Typer::depth`]) is an error node, and the rest of the plan is kept.
    ///
    /// Such an error node is seen by its parents as the copy (its type and MISSING flag), so they
    /// keep and drop what they did with the copy. The plan is then knowingly inconsistent under
    /// it: the node is DYNAMIC, and its parents' casts and overloads were chosen for the copy's
    /// type. The statement reports NESTING_TOO_DEEP, so such a plan is not to be evaluated.
    ///
    /// TODO(https://github.com/partiql/partiql-lang-rust/issues/801): the depth left is a lower
    /// bound ([`Typer::depth`]), so a reference under an implicit cast, a star item's union or a
    /// correlated join's filter can still lose the whole statement, and a copy deep because of its
    /// type cannot be saved. A replaced reference reports its problem when it is typed, before its
    /// parents decide whether to keep it, so one in a part the plan then drops (a branch that
    /// cannot be taken, the arguments of a call that does not resolve) still reports
    /// NESTING_TOO_DEEP, although the plan does not hold it.
    pub(super) fn with_reference(&mut self, index: u32) -> Typed {
        let Some((size, recurring, exclusions)) = self
            .withs
            .get(index as usize)
            .map(|w| (w.size, w.recurring, w.exclusions))
        else {
            return self.error(
                ProblemCode::InternalError,
                "a reference to a WITH element that is not in scope",
                PartiqlShape::Dynamic,
            );
        };
        if !self.charge(size) {
            return Typed {
                rex: IrRex::error(),
                ty: PartiqlShape::Dynamic,
                missing: Missing::No,
            };
        }
        self.inlined = true;
        // Walking the copy costs no more than the copy, charged above.
        let left = crate::MAX_NESTING.saturating_sub(self.depth);
        if self.bound_references
            && !self.in_element
            && rex_deeper_than(&self.withs[index as usize].typed.rex, left)
        {
            let element = &self.withs[index as usize];
            let name = crate::convert::quoted(&element.name);
            // Its parents see the copy's type, so they keep and drop the same parts as when the
            // statement was typed without bounding references. An error node has no calls to
            // report again.
            let (ty, missing) = (element.typed.ty.clone(), element.typed.missing.clone());
            self.report(
                ProblemCode::NestingTooDeep,
                format!(
                    "the WITH element {name} is nested too deeply where it is referenced (limit: \
                     {} plan levels)",
                    crate::MAX_NESTING
                ),
            );
            return Typed {
                rex: IrRex::error(),
                ty,
                missing,
            };
        }
        // The reference retypes the element's typed query where it is referenced, which reports
        // again each ALWAYS_MISSING of a call that is no argument or operand of another call, a
        // cast or an aggregation call (retyping keeps those as they are): `tpc_ds/query75`
        // references a WITH element twice and reports its 6 such problems three times.
        if recurring > 0 {
            let routine = format!(
                "a call in the WITH element {}",
                super::clip(&self.withs[index as usize].name)
            );
            for _ in 0..recurring {
                if !self.can_repeat() {
                    break;
                }
                self.report_always_missing(&routine);
            }
        }
        // Retyping also checks each of the element's exclusions again, as one path per binding,
        // and the check, made for paths not yet resolved, matches nothing with a resolved one:
        // each exclusion that retyping reaches reports `INVALID_EXCLUDE_PATH` once more, a valid
        // one too, as the reference typer (release 1.6.1) does; no typing result records it.
        if exclusions > 0 {
            let name = self.withs[index as usize].name.clone();
            for _ in 0..exclusions {
                if !self.can_repeat() {
                    break;
                }
                self.report_exclusion_again(&name);
            }
        }
        self.withs[index as usize].typed.clone()
    }

    /// Whether a reference may report one more repeat of its element's problems. Each level of
    /// inlining multiplies the repeats, and they are copies of warnings already reported: once
    /// the problems reach half of [`crate::MAX_PROBLEMS`] they stop, without the limit's error,
    /// so a statement is not failed by its copies, and the other half is left for the problems
    /// that follow.
    fn can_repeat(&self) -> bool {
        !self.aborted && !self.limited && self.problems.len() < crate::MAX_PROBLEMS / 2
    }

    /// Reports `INVALID_EXCLUDE_PATH` for an exclusion of the WITH element `name` that a reference
    /// retypes, counting it among those retyping reports again when it is in no
    /// [`Typer::opaque`] context.
    fn report_exclusion_again(&mut self, name: &str) {
        self.report(
            ProblemCode::InvalidExcludePath,
            format!(
                "an EXCLUDE in the WITH element {} is checked again where the element is \
                 referenced",
                crate::convert::quoted(name)
            ),
        );
        if self.opaque == 0 {
            self.recurring_exclusions = self.recurring_exclusions.saturating_add(1);
        }
    }

    /// Reports `ALWAYS_MISSING` for a call of `routine`, counting it among the problems retyping
    /// reports again when it is in no [`Typer::opaque`] context.
    pub(super) fn report_always_missing(&mut self, routine: &str) {
        self.report(
            ProblemCode::AlwaysMissing,
            format!("an argument of {routine} is always MISSING"),
        );
        if self.opaque == 0 {
            self.recurring_missing = self.recurring_missing.saturating_add(1);
        }
    }

    /// The relation of a `SELECT VALUE` of type `ty`, with its exclusion variables typed `ty`
    /// (see [`Typer::retype_exclusions`]) and, over a `RelWith` whose references are inlined,
    /// each element's query typed `ty` too, as the reference records both.
    pub(super) fn retype_for_select(&mut self, rel: IrRel, ty: &PartiqlShape) -> IrRel {
        let (rel_ty, op) = rel.into_parts();
        match op {
            IrRelOp::With {
                input, elements, ..
            } if !self.inline_with => {
                // An element keeps its own query's type, as a lowering reads it.
                let input = self.retype_exclusions(*input, ty);
                IrRel::with(rel_ty, input, elements)
            }
            IrRelOp::With {
                input, elements, ..
            } => {
                let input = self.retype_exclusions(*input, ty);
                // Each element holds a copy of `ty`: charged before it is made.
                let cost = elements
                    .len()
                    .saturating_mul(shapes::size(ty).saturating_add(1));
                let elements = if self.charge(cost) {
                    elements
                        .into_iter()
                        .map(|e| {
                            let (name, rex) = e.into_parts();
                            // An element that is not planned stays an error node, typed dynamic.
                            if matches!(rex.op(), IrRexOp::Error { .. }) {
                                return WithElement::new(name, rex);
                            }
                            let (_, op) = rex.into_parts();
                            WithElement::new(name, IrRex::from_parts(ty.clone(), op))
                        })
                        .collect()
                } else {
                    elements
                };
                IrRel::with(rel_ty, input, elements)
            }
            other => self.retype_exclusions(IrRel::from_parts(rel_ty, other), ty),
        }
    }
}

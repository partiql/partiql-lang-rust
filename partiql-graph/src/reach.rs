//! Reachability: a path pattern that a query reads only through its endpoints, under an operator that
//! removes duplicate rows, may run as a reachability search instead of matching every path.
//!
//! The rewrite is exact when two things hold, and the planner proves both from the plan alone:
//!
//! - Each row of the match depends only on the vertices its endpoints bind. Nothing reads the
//!   path variable, a group variable, an element between the endpoints, or a path function,
//!   and no WHERE tests an element between them. Then two paths with the same endpoints give
//!   the same row.
//! - Every reader of the rows removes duplicates before anything counts or orders them:
//!   `SELECT DISTINCT`, a `GROUP BY` whose aggregates ignore duplicates (`DISTINCT`, `MIN`,
//!   `MAX`), or an `EXISTS` subquery. Then one row per pair of endpoints gives the same result
//!   as one row per path.
//!
//! With both, the graph evaluator keeps one path per pair of endpoints
//! ([`physical::PathPatternMatch::Reach`]). It runs the multi-source search for `ANY` only
//! where that search gives the same pairs as matching every path, so under the mode and
//! quantifier rules of the search for `ANY`, and matches every path elsewhere.
//!
//! [`physical::PathPatternMatch::Reach`]: crate::plan::PathPatternMatch::Reach

use partiql_logical as logical;
use partiql_logical::graph::{PathElement, PathGroup, PathPatternMatch, ValueFilter};
use partiql_logical::{
    AggFunc, BindingsOp, GraphMatchExpr, GraphMatchOutput, LogicalPlan, OpId, PathComponent,
    Pattern, SetQuantifier, ValueExpr,
};
use partiql_value::BindingsName;
use rustc_hash::FxHashSet;
use unicase::UniCase;

/// The scans of `plan` whose graph match may run as reachability: a `GRAPH_TABLE` or a
/// `(g MATCH ...)` read only through its endpoints ([`endpoints_only`]), whose rows reach an
/// operator that removes duplicates ([`removes_duplicates`]). `exists` says that `plan` is the
/// subquery of an `EXISTS`, which reads only whether it has a row.
pub fn reach_scans(plan: &LogicalPlan<BindingsOp>, exists: bool) -> FxHashSet<OpId> {
    plan.operators_by_id()
        .filter(|(id, op)| {
            matches!(op, BindingsOp::Scan(logical::Scan {
                expr: ValueExpr::GraphMatch(graph_match),
                at_key: None,
                ..
            }) if endpoints_only(graph_match))
                && removes_duplicates(plan, *id, exists)
        })
        .map(|(id, _)| id)
        .collect()
}

/// Whether the rows that leave `scan` pass only through operators that map or drop each row on
/// its own, then reach one that removes duplicate rows, and after it only operators whose
/// result does not depend on the order of their input. Under `EXISTS`, which reads only
/// whether there is a row, the end of the plan removes duplicates too, and order does not
/// matter.
///
/// `ORDER BY`, `LIMIT` and `OFFSET` see the order or the number of rows, which differ, so
/// outside `EXISTS` they stop the rewrite, as does any operator with a second input.
fn removes_duplicates(plan: &LogicalPlan<BindingsOp>, scan: OpId, exists: bool) -> bool {
    let flows = plan.flows();
    let mut deduplicated = false;
    let mut at = scan;
    loop {
        let readers: Vec<&OpId> = flows
            .iter()
            .filter(|(s, _, _)| *s == at)
            .map(|(_, d, _)| d)
            .collect();
        let next = match readers.as_slice() {
            [next] => *next,
            // No reader: the rows are the result.
            [] => return deduplicated || exists,
            _ => return false,
        };
        if flows.iter().filter(|(_, d, _)| d == next).count() != 1 {
            return false;
        }
        match plan.operator(*next) {
            Some(
                BindingsOp::Filter(_)
                | BindingsOp::Project(_)
                | BindingsOp::ProjectValue(_)
                | BindingsOp::ProjectAll(_),
            ) => {}
            Some(BindingsOp::Distinct) => deduplicated = true,
            Some(BindingsOp::GroupBy(group)) => {
                // After duplicates are gone, any grouping sees the same rows.
                if !deduplicated
                    && !(group.group_as_alias.is_none()
                        && group.aggregate_exprs.iter().all(ignores_duplicates))
                {
                    return false;
                }
                deduplicated = true;
            }
            Some(BindingsOp::Having(_)) if deduplicated => {}
            Some(BindingsOp::OrderBy(_)) if exists => {}
            Some(BindingsOp::Sink) => return deduplicated || exists,
            _ => return false,
        }
        at = *next;
    }
}

/// Whether an aggregate gives the same value when its input loses its duplicate rows.
fn ignores_duplicates(aggregate: &logical::AggregateExpression) -> bool {
    aggregate.setq == SetQuantifier::Distinct
        || matches!(aggregate.func, AggFunc::AggMin | AggFunc::AggMax)
}

/// Whether each row of `graph_match` depends only on the vertices the endpoints of its one path
/// pattern bind. The pattern is a group with no WHERE of its own (the graph pattern's), no
/// WHERE on any element but the first node, whose WHERE reads only the first node, and each
/// endpoint variable bound once. The columns read only the endpoint variables, through no
/// path function, group or subquery. A `(g MATCH ...)` row holds every named variable, so
/// there every named variable is an endpoint.
pub fn endpoints_only(graph_match: &GraphMatchExpr) -> bool {
    let PathPatternMatch::Group(root) = &graph_match.pattern else {
        return false;
    };
    if root.quantifier.is_some() || !no_where(&root.filter) {
        return false;
    }
    let [PathElement::Node(head), inner @ .., PathElement::Node(tail)] = root.elements.as_slice()
    else {
        return false;
    };
    if !no_where(&tail.spec.filter) || !inner.iter().all(element_has_no_where) {
        return false;
    }
    let mut named: Vec<&str> = vec![];
    named_binders(root, &mut named);
    let ends: Vec<&str> = [&head.binder, &tail.binder]
        .into_iter()
        .filter(|b| !b.is_anon())
        .map(|b| b.0.as_str())
        .collect();
    // An endpoint variable bound twice ties the endpoints to other elements.
    if ends
        .iter()
        .any(|end| named.iter().filter(|n| *n == end).count() != 1)
    {
        return false;
    }
    let variables = &graph_match.variables;
    let head_reads: &[&str] = if head.binder.is_anon() {
        &[]
    } else {
        &[head.binder.0.as_str()]
    };
    if let ValueFilter::Filter(tests) = &head.spec.filter {
        if !tests.iter().all(|t| reads_only(t, variables, head_reads)) {
            return false;
        }
    }
    match &graph_match.output {
        GraphMatchOutput::Payloads => {
            graph_match.paths.is_empty() && named.iter().all(|n| ends.contains(n))
        }
        GraphMatchOutput::Columns(columns) => columns
            .iter()
            .all(|c| reads_only(&c.expr, variables, &ends)),
        _ => false,
    }
}

fn no_where(filter: &ValueFilter) -> bool {
    matches!(filter, ValueFilter::Always)
}

/// Whether a part of a path between its endpoints tests nothing but labels.
fn element_has_no_where(element: &PathElement) -> bool {
    match element {
        PathElement::Node(n) => no_where(&n.spec.filter),
        PathElement::Edge(_, e) => no_where(&e.spec.filter),
        PathElement::Group(g) => no_where(&g.filter) && g.elements.iter().all(element_has_no_where),
        _ => false,
    }
}

/// Appends each named binder of `group` to `named`, once per place it is written.
fn named_binders<'a>(group: &'a PathGroup, named: &mut Vec<&'a str>) {
    for element in &group.elements {
        let binder = match element {
            PathElement::Node(n) => &n.binder,
            PathElement::Edge(_, e) => &e.binder,
            PathElement::Group(g) => {
                named_binders(g, named);
                continue;
            }
            // An element this pass does not know is read as a named variable no endpoint has.
            _ => {
                named.push("");
                continue;
            }
        };
        if !binder.is_anon() {
            named.push(binder.0.as_str());
        }
    }
}

/// Whether `expr` reads no variable of the match but those of `allowed`, and nothing that
/// needs the whole path or a group: no path function, no group aggregate, no subquery. A name
/// that is not a variable of the match is read from outside it, which is the same for every
/// row. Any expression this pass does not know reads too much.
fn reads_only(expr: &ValueExpr, variables: &[String], allowed: &[&str]) -> bool {
    let each = |exprs: &mut dyn Iterator<Item = &ValueExpr>| {
        for e in exprs {
            if !reads_only(e, variables, allowed) {
                return false;
            }
        }
        true
    };
    match expr {
        ValueExpr::Lit(_) => true,
        ValueExpr::VarRef(name, _) => variables
            .iter()
            .filter(|v| names(name, v))
            .all(|v| allowed.contains(&v.as_str())),
        ValueExpr::Path(base, steps) => {
            reads_only(base, variables, allowed)
                && steps.iter().all(|step| match step {
                    PathComponent::Key(_) | PathComponent::Index(_) => true,
                    PathComponent::KeyExpr(e) | PathComponent::IndexExpr(e) => {
                        reads_only(e, variables, allowed)
                    }
                    _ => false,
                })
        }
        ValueExpr::UnExpr(_, e) => reads_only(e, variables, allowed),
        ValueExpr::BinaryExpr(..) => {
            let (first, chain) = expr.operator_chain();
            each(&mut std::iter::once(first).chain(chain.into_iter().rev().map(|(_, r)| r)))
        }
        ValueExpr::DynamicLookup(lookups) => each(&mut lookups.iter()),
        ValueExpr::TupleExpr(t) => each(&mut t.attrs.iter().chain(&t.values)),
        ValueExpr::ListExpr(l) => each(&mut l.elements.iter()),
        ValueExpr::BagExpr(b) => each(&mut b.elements.iter()),
        ValueExpr::BetweenExpr(b) => {
            each(&mut [b.value.as_ref(), b.from.as_ref(), b.to.as_ref()].into_iter())
        }
        ValueExpr::OverlapsExpr(o) => each(&mut [o.lhs.as_ref(), o.rhs.as_ref()].into_iter()),
        ValueExpr::PatternMatchExpr(m) => {
            reads_only(&m.value, variables, allowed)
                && match &m.pattern {
                    Pattern::Like(_) => true,
                    Pattern::LikeNonStringNonLiteral(p) => {
                        each(&mut [p.pattern.as_ref(), p.escape.as_ref()].into_iter())
                    }
                    _ => false,
                }
        }
        ValueExpr::SimpleCase(c) => each(
            &mut std::iter::once(c.expr.as_ref())
                .chain(c.cases.iter().flat_map(|(w, t)| [w.as_ref(), t.as_ref()]))
                .chain(c.default.as_deref()),
        ),
        ValueExpr::SearchedCase(c) => each(
            &mut c
                .cases
                .iter()
                .flat_map(|(w, t)| [w.as_ref(), t.as_ref()])
                .chain(c.default.as_deref()),
        ),
        ValueExpr::IsTypeExpr(e) => reads_only(&e.expr, variables, allowed),
        ValueExpr::CastExpr(e) => reads_only(&e.expr, variables, allowed),
        ValueExpr::NullIfExpr(e) => each(&mut [e.lhs.as_ref(), e.rhs.as_ref()].into_iter()),
        ValueExpr::CoalesceExpr(e) => each(&mut e.elements.iter()),
        ValueExpr::Call(call) => each(&mut call.arguments.iter()),
        ValueExpr::GraphElementCall(call) => {
            call.func != logical::GraphElementFn::PathLength
                && call
                    .args
                    .iter()
                    .all(|arg| allowed.contains(&arg.name.as_str()))
        }
        _ => false,
    }
}

/// Whether a reference by `name` can find the variable `variable`, as a tuple lookup does.
fn names(name: &BindingsName<'_>, variable: &str) -> bool {
    match name {
        BindingsName::CaseSensitive(n) => n.as_ref() == variable,
        BindingsName::CaseInsensitive(n) => UniCase::new(n.as_ref()) == UniCase::new(variable),
        // A kind of name this pass does not know may find any variable.
        _ => true,
    }
}

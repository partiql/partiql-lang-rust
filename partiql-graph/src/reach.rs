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
//! A selective path pattern gives one row per path it selects, whatever reads them, so it needs only the
//! first ([`ends_only`]).

use crate::plan as physical;
use crate::string_graph::StringGraphTypes;
use partiql_logical as logical;
use partiql_logical::graph::{
    BindSpec, MatchMode, PathElement, PathGroup, PathPatternMatch, ValueFilter,
};
use partiql_logical::{
    AggFunc, BindingsOp, GraphMatchExpr, GraphMatchOutput, LogicalPlan, OpId, PathComponent,
    Pattern, SetQuantifier, ValueExpr,
};
use partiql_value::BindingsName;
use rustc_hash::FxHashSet;
use smallvec::{smallvec, SmallVec};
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
///
/// A search may then give a path of one edge for any longer one, so nothing that reads the path,
/// such as `PATH_LENGTH`, may pass here.
pub fn endpoints_only(graph_match: &GraphMatchExpr) -> bool {
    let PathPatternMatch::Group(root) = &graph_match.pattern else {
        return false;
    };
    let Some(Endpoints { ends, between }) = endpoints(root) else {
        return false;
    };
    let [PathElement::Node(head), inner @ .., PathElement::Node(tail)] = root.elements.as_slice()
    else {
        return false;
    };
    if !no_where(&root.filter)
        || !no_where(&tail.spec.filter)
        || !inner.iter().all(element_has_no_where)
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
        if !tests
            .iter()
            .all(|t| reads_only(t, variables, &|v| head_reads.contains(&v)))
        {
            return false;
        }
    }
    match &graph_match.output {
        GraphMatchOutput::Payloads => graph_match.paths.is_empty() && between.is_empty(),
        GraphMatchOutput::Columns(columns) => columns
            .iter()
            .all(|c| reads_only(&c.expr, variables, &|v| ends.contains(&v))),
        _ => false,
    }
}

/// The named variables of a path pattern.
struct Endpoints<'a> {
    /// Those of its first and last nodes.
    ends: SmallVec<[&'a str; 2]>,
    /// Those of the elements between them.
    between: Vec<&'a str>,
}

/// The variables of the path pattern `root`, when it starts and ends with a node and binds the
/// variable of each only there: one bound twice ties the endpoints to other elements.
fn endpoints(root: &PathGroup) -> Option<Endpoints<'_>> {
    let [PathElement::Node(head), .., PathElement::Node(tail)] = root.elements.as_slice() else {
        return None;
    };
    if root.quantifier.is_some() {
        return None;
    }
    let mut named: Vec<&str> = vec![];
    named_binders(root, &mut named);
    let ends: SmallVec<[&str; 2]> = [&head.binder, &tail.binder]
        .into_iter()
        .filter(|b| !b.is_anon())
        .map(|b| b.0.as_str())
        .collect();
    let once = |end: &&str| named.iter().filter(|n| *n == end).count() == 1;
    if !ends.iter().all(once) {
        return None;
    }
    named.retain(|n| !ends.contains(n));
    Some(Endpoints {
        ends,
        between: named,
    })
}

/// `plan`, the lowered pattern of `graph_match`, with each path pattern marked that the query reads
/// only through its endpoints: the one of a scan that [`reach_scans`] chose, when `reach` says that
/// this is one, and each selective one ([`selective_ends_only`]). Every engine plans a match with this.
pub fn ends_only(
    plan: physical::PathPatternMatch<StringGraphTypes>,
    graph_match: &GraphMatchExpr,
    reach: bool,
) -> physical::PathPatternMatch<StringGraphTypes> {
    match plan {
        physical::PathPatternMatch::Group(group) if reach => {
            physical::PathPatternMatch::Reach(group)
        }
        physical::PathPatternMatch::Graph(mut graph) => {
            let patterns = graph.patterns.into_iter().enumerate();
            graph.patterns = patterns
                .map(|(i, pattern)| match pattern {
                    physical::PathPatternMatch::Selective(prefix, group)
                        if selective_ends_only(graph_match, i) =>
                    {
                        physical::PathPatternMatch::SelectiveEnds(prefix, group)
                    }
                    other => other,
                })
                .collect();
            physical::PathPatternMatch::Graph(graph)
        }
        other => other,
    }
}

/// Whether nothing outside the `i`th path pattern of `graph_match`, a selective one, reads more of its
/// paths than their endpoints: no path variable, no variable between them, by name or by a join. A
/// WHERE inside the pattern is no reader, since the search tests it as it finds each path.
fn selective_ends_only(graph_match: &GraphMatchExpr, i: usize) -> bool {
    let PathPatternMatch::Graph(graph) = &graph_match.pattern else {
        return false;
    };
    let Some(PathPatternMatch::Selective(_, root)) = graph.patterns.get(i) else {
        return false;
    };
    let Some(Endpoints { between, .. }) = endpoints(root) else {
        return false;
    };
    let others = graph.patterns.iter().enumerate().filter(|(j, _)| *j != i);
    let joined = others.map(|(_, p)| p).any(|p| {
        let names = |b: &&BindSpec| between.contains(&b.0.as_str());
        p.binders().iter().any(names) || outside_reads(p).iter().any(names)
    });
    // DIFFERENT EDGES compares the edges of the paths.
    if joined || graph.match_mode != MatchMode::RepeatableElements {
        return false;
    }
    let variables = &graph_match.variables;
    let reads_ends = |e: &ValueExpr| reads_only(e, variables, &|v| !between.contains(&v));
    let filtered = match &graph.filter {
        ValueFilter::Always => true,
        ValueFilter::Filter(tests) => tests.iter().all(reads_ends),
        _ => false,
    };
    filtered
        && match &graph_match.output {
            GraphMatchOutput::Payloads => graph_match.paths.is_empty() && between.is_empty(),
            GraphMatchOutput::Columns(columns) => columns.iter().all(|c| reads_ends(&c.expr)),
            _ => false,
        }
}

/// The variables declared outside the groups of `pattern` that their WHERE clauses read.
fn outside_reads(pattern: &PathPatternMatch) -> Vec<&BindSpec> {
    fn of<'a>(group: &'a PathGroup, found: &mut Vec<&'a BindSpec>) {
        found.extend(&group.outside);
        for element in &group.elements {
            if let PathElement::Group(inner) = element {
                of(inner, found);
            }
        }
    }
    let mut found = vec![];
    if let PathPatternMatch::Group(group) | PathPatternMatch::Selective(_, group) = pattern {
        of(group, &mut found);
    }
    found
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

/// Whether `expr` reads no variable of the match but those that are `allowed`, and nothing that
/// needs the whole path or a group: no path function, no group aggregate, no subquery. A name
/// that is not a variable of the match is read from outside it, which is the same for every
/// row. Any expression this pass does not know reads too much.
fn reads_only(expr: &ValueExpr, variables: &[String], allowed: &dyn Fn(&str) -> bool) -> bool {
    match expr {
        ValueExpr::VarRef(name, _) => variables
            .iter()
            .filter(|v| names(name, v))
            .all(|v| allowed(v)),
        ValueExpr::GraphElementCall(call) => {
            call.func != logical::GraphElementFn::PathLength
                && call.args.iter().all(|arg| allowed(&arg.name))
        }
        _ => children(expr)
            .is_some_and(|all| all.into_iter().all(|e| reads_only(e, variables, allowed))),
    }
}

/// How many variables of a match the expressions of one WHERE clause may read, of `variables`, its
/// element variables, and its path variables. A subquery's own name counts when it is also a
/// variable's.
pub(crate) fn variables_read(exprs: &[ValueExpr], variables: &[&BindSpec]) -> usize {
    let mut read = VariablesRead {
        variables,
        found: vec![],
    };
    match exprs.iter().all(|e| read.expr(e)) {
        true => read.found.len(),
        false => variables.len(),
    }
}

struct VariablesRead<'a> {
    variables: &'a [&'a BindSpec],
    found: Vec<&'a str>,
}

/// Each method is false when it finds a kind of expression it does not look into, which may read
/// any variable.
impl<'a> VariablesRead<'a> {
    fn add(&mut self, name: &'a str) {
        if !self.found.contains(&name) {
            self.found.push(name);
        }
    }

    fn expr(&mut self, expr: &'a ValueExpr) -> bool {
        match expr {
            ValueExpr::VarRef(name, _) => {
                let variables = self.variables;
                for variable in variables.iter().filter(|v| names(name, &v.0)) {
                    self.add(&variable.0);
                }
                true
            }
            ValueExpr::DBRef(_) => true,
            ValueExpr::GraphElementCall(call) => {
                call.args.iter().for_each(|arg| self.add(&arg.name));
                true
            }
            ValueExpr::GraphGroup(group) => {
                self.add(&group.variable.name);
                self.expr(&group.element)
            }
            ValueExpr::SubQueryExpr(subquery) => {
                subquery.plan.operators().iter().all(|op| self.op(op))
            }
            _ => children(expr).is_some_and(|all| all.into_iter().all(|e| self.expr(e))),
        }
    }

    fn op(&mut self, op: &'a BindingsOp) -> bool {
        match op {
            BindingsOp::Scan(scan) => self.expr(&scan.expr),
            BindingsOp::Pivot(pivot) => self.expr(&pivot.key) && self.expr(&pivot.value),
            BindingsOp::Unpivot(unpivot) => self.expr(&unpivot.expr),
            BindingsOp::Filter(filter) => self.expr(&filter.expr),
            BindingsOp::Having(having) => self.expr(&having.expr),
            BindingsOp::OrderBy(order) => order.specs.iter().all(|s| self.expr(&s.expr)),
            BindingsOp::LimitOffset(l) => l.limit.iter().chain(&l.offset).all(|e| self.expr(e)),
            BindingsOp::Join(join) => {
                self.op(&join.left) && self.op(&join.right) && join.on.iter().all(|e| self.expr(e))
            }
            BindingsOp::Project(project) => project.exprs.iter().all(|(_, e)| self.expr(e)),
            BindingsOp::ProjectValue(project) => self.expr(&project.expr),
            BindingsOp::ExprQuery(query) => self.expr(&query.expr),
            BindingsOp::GroupBy(group) => {
                let aggregates = group.aggregate_exprs.iter().map(|a| &a.expr);
                group.exprs.values().chain(aggregates).all(|e| self.expr(e))
            }
            BindingsOp::BagOp(_)
            | BindingsOp::ProjectAll(_)
            | BindingsOp::Distinct
            | BindingsOp::Sink => true,
            _ => false,
        }
    }
}

/// The expressions directly inside `expr`, or all the operands of a chain such as `a + b + c`, so
/// that a long chain takes no more stack than a short one. `None` for a kind of expression this
/// crate does not look into, such as a subquery.
pub(crate) fn children(expr: &ValueExpr) -> Option<SmallVec<[&ValueExpr; 3]>> {
    Some(match expr {
        ValueExpr::Lit(_) => smallvec![],
        ValueExpr::Path(base, steps) => {
            let mut all: SmallVec<[&ValueExpr; 3]> = smallvec![base.as_ref()];
            for step in steps {
                match step {
                    PathComponent::Key(_) | PathComponent::Index(_) => {}
                    PathComponent::KeyExpr(e) | PathComponent::IndexExpr(e) => all.push(e),
                    _ => return None,
                }
            }
            all
        }
        ValueExpr::UnExpr(_, e) => smallvec![e.as_ref()],
        ValueExpr::BinaryExpr(..) => {
            let (first, chain) = expr.operator_chain();
            std::iter::once(first)
                .chain(chain.into_iter().rev().map(|(_, right)| right))
                .collect()
        }
        ValueExpr::DynamicLookup(lookups) => lookups.iter().collect(),
        ValueExpr::TupleExpr(t) => t.attrs.iter().chain(&t.values).collect(),
        ValueExpr::ListExpr(l) => l.elements.iter().collect(),
        ValueExpr::BagExpr(b) => b.elements.iter().collect(),
        ValueExpr::BetweenExpr(b) => smallvec![&*b.value, &*b.from, &*b.to],
        ValueExpr::OverlapsExpr(o) => smallvec![&*o.lhs, &*o.rhs],
        ValueExpr::PatternMatchExpr(m) => match &m.pattern {
            Pattern::Like(_) => smallvec![&*m.value],
            Pattern::LikeNonStringNonLiteral(p) => smallvec![&*m.value, &*p.pattern, &*p.escape],
            _ => return None,
        },
        ValueExpr::SimpleCase(c) => std::iter::once(c.expr.as_ref())
            .chain(c.cases.iter().flat_map(|(w, t)| [w.as_ref(), t.as_ref()]))
            .chain(c.default.as_deref())
            .collect(),
        ValueExpr::SearchedCase(c) => c
            .cases
            .iter()
            .flat_map(|(w, t)| [w.as_ref(), t.as_ref()])
            .chain(c.default.as_deref())
            .collect(),
        ValueExpr::IsTypeExpr(e) => smallvec![&*e.expr],
        ValueExpr::CastExpr(e) => smallvec![&*e.expr],
        ValueExpr::NullIfExpr(e) => smallvec![&*e.lhs, &*e.rhs],
        ValueExpr::CoalesceExpr(e) => e.elements.iter().collect(),
        ValueExpr::Call(call) => call.arguments.iter().collect(),
        _ => return None,
    })
}

/// Whether a reference by `name` can find the variable `variable`, as a tuple lookup does.
pub(crate) fn names(name: &BindingsName<'_>, variable: &str) -> bool {
    match name {
        BindingsName::CaseSensitive(n) => n.as_ref() == variable,
        BindingsName::CaseInsensitive(n) => UniCase::new(n.as_ref()) == UniCase::new(variable),
        // A kind of name this pass does not know may find any variable.
        _ => true,
    }
}

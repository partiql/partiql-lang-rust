//! The size of an expression, for the limit on copying it.

use crate::graph::{
    EdgeMatch, LabelFilter, NodeMatch, PathElement, PathGroup, PathPatternMatch, TripleMatch,
    ValueFilter,
};
use crate::{
    BindingsOp, GraphElementFn, GraphMatchOutput, JsonApiExpr, JsonExpr, JsonPassingExpr,
    JsonValueOn, Lit, LogicalPlan, PathComponent, Pattern, ValueExpr,
};
use partiql_value::BindingsName;

/// How many bytes of text count as one node. `partiql_irgen` has the same constant: change both
/// together.
const TEXT_UNIT_BYTES: usize = 32;

impl ValueExpr {
    /// The number of nodes of the expression, with those of the subqueries, literals and graph
    /// patterns in it. Long text counts as several nodes.
    #[doc(hidden)]
    #[must_use]
    pub fn node_count(&self) -> usize {
        // A chain such as `a + b + c` is counted in a loop, so it takes no more stack than a short one
        let (first, chain) = self.operator_chain();
        let operands = chain.iter().map(|(_, right)| 1 + right.node_count());
        operands.sum::<usize>() + first.operand_nodes()
    }

    /// [`Self::node_count`] of an expression that is not a binary operator.
    fn operand_nodes(&self) -> usize {
        1 + match self {
            ValueExpr::BinaryExpr(_, l, r) => l.node_count() + r.node_count(),
            ValueExpr::UnExpr(_, e) => e.node_count(),
            ValueExpr::Lit(lit) => return lit_nodes(lit),
            ValueExpr::DynamicLookup(lookups) => all(lookups.iter()),
            ValueExpr::Path(root, steps) => {
                root.node_count() + steps.iter().map(step_nodes).sum::<usize>()
            }
            ValueExpr::VarRef(name, _) => name_nodes(name),
            ValueExpr::DBRef(table) => table.path.iter().map(|n| 1 + name_nodes(n)).sum(),
            ValueExpr::TupleExpr(t) => all(t.attrs.iter().chain(&t.values)),
            ValueExpr::ListExpr(l) => all(l.elements.iter()),
            ValueExpr::BagExpr(b) => all(b.elements.iter()),
            ValueExpr::BetweenExpr(b) => all([&*b.value, &*b.from, &*b.to]),
            ValueExpr::OverlapsExpr(o) => all([&*o.lhs, &*o.rhs]),
            ValueExpr::PatternMatchExpr(m) => {
                m.value.node_count()
                    + match &m.pattern {
                        Pattern::Like(like) => text_nodes(&like.pattern) + text_nodes(&like.escape),
                        Pattern::LikeNonStringNonLiteral(like) => {
                            all([&*like.pattern, &*like.escape])
                        }
                    }
            }
            ValueExpr::SubQueryExpr(q) => plan_nodes(&q.plan),
            ValueExpr::SimpleCase(c) => c.expr.node_count() + case_nodes(&c.cases, &c.default),
            ValueExpr::SearchedCase(c) => case_nodes(&c.cases, &c.default),
            ValueExpr::IsTypeExpr(e) => e.expr.node_count(),
            ValueExpr::CastExpr(e) => e.expr.node_count(),
            ValueExpr::NullIfExpr(e) => all([&*e.lhs, &*e.rhs]),
            ValueExpr::CoalesceExpr(e) => all(e.elements.iter()),
            ValueExpr::Call(c) => all(c.arguments.iter()),
            ValueExpr::GraphMatch(m) => {
                let columns = match &m.output {
                    GraphMatchOutput::Payloads => 0,
                    GraphMatchOutput::Columns(columns) => columns
                        .iter()
                        .map(|c| text_nodes(&c.name) + c.expr.node_count())
                        .sum(),
                };
                let variables = m.variables.iter().map(|v| 1 + text_nodes(v)).sum::<usize>();
                m.value.node_count() + pattern_nodes(&m.pattern) + columns + variables
            }
            ValueExpr::GraphElementCall(c) => {
                let args = c
                    .args
                    .iter()
                    .map(|a| 1 + text_nodes(&a.name))
                    .sum::<usize>();
                args + match &c.func {
                    GraphElementFn::PropertyExists(name) => name_nodes(name),
                    GraphElementFn::IsLabeled(label) => label_nodes(label),
                    GraphElementFn::ElementId
                    | GraphElementFn::Same
                    | GraphElementFn::AllDifferent
                    | GraphElementFn::IsDirected
                    | GraphElementFn::IsSourceOf
                    | GraphElementFn::IsDestinationOf
                    | GraphElementFn::PathLength => 0,
                }
            }
            ValueExpr::GraphGroup(g) => g.element.node_count(),
            ValueExpr::Json(json) => json_nodes(json),
        }
    }
}

fn all<'a>(exprs: impl IntoIterator<Item = &'a ValueExpr>) -> usize {
    exprs.into_iter().map(ValueExpr::node_count).sum()
}

fn text_nodes(text: &str) -> usize {
    text.len() / TEXT_UNIT_BYTES
}

fn name_nodes(name: &BindingsName<'_>) -> usize {
    match name {
        BindingsName::CaseSensitive(n) | BindingsName::CaseInsensitive(n) => text_nodes(n),
        _ => 0,
    }
}

fn lit_nodes(lit: &Lit) -> usize {
    1 + match lit {
        Lit::String(s) => text_nodes(s),
        // Ion text, which has at most one value per two bytes
        Lit::Variant(bytes, _) => bytes.len() / 2,
        Lit::Struct(fields) => fields
            .iter()
            .map(|(k, v)| text_nodes(k) + lit_nodes(v))
            .sum(),
        Lit::Bag(items) | Lit::List(items) => items.iter().map(lit_nodes).sum(),
        Lit::Null
        | Lit::Missing
        | Lit::Int8(_)
        | Lit::Int16(_)
        | Lit::Int32(_)
        | Lit::Int64(_)
        | Lit::Decimal(_)
        | Lit::Double(_)
        | Lit::Bool(_)
        | Lit::DateTime(_)
        | Lit::Interval(_) => 0,
    }
}

fn step_nodes(step: &PathComponent) -> usize {
    1 + match step {
        PathComponent::Key(name) => name_nodes(name),
        PathComponent::Index(_) => 0,
        PathComponent::KeyExpr(e) | PathComponent::IndexExpr(e) => e.node_count(),
    }
}

fn case_nodes(
    cases: &[(Box<ValueExpr>, Box<ValueExpr>)],
    default: &Option<Box<ValueExpr>>,
) -> usize {
    let cases = cases.iter().flat_map(|(when, then)| [&**when, &**then]);
    all(cases.chain(default.as_deref()))
}

fn json_nodes(json: &JsonExpr) -> usize {
    let on = |on: &JsonValueOn| match on {
        JsonValueOn::Null => 0,
        JsonValueOn::Default(lit) => lit_nodes(lit),
    };
    match json {
        JsonExpr::Parse(p) => p.input.node_count(),
        JsonExpr::Value(v) => json_api_nodes(&v.api) + on(&v.on_empty) + on(&v.on_error),
        JsonExpr::Query(q) => json_api_nodes(&q.api),
        JsonExpr::Exists(e) => json_api_nodes(&e.api),
    }
}

fn json_api_nodes(api: &JsonApiExpr) -> usize {
    let passing = |p: &JsonPassingExpr| text_nodes(&p.name) + p.value.node_count();
    // A path has at most one node per byte of its text
    api.input.node_count()
        + api.path.path.source().len()
        + api.passing.iter().map(passing).sum::<usize>()
}

fn label_nodes(label: &LabelFilter) -> usize {
    1 + match label {
        LabelFilter::Always | LabelFilter::AnyLabel | LabelFilter::Never => 0,
        LabelFilter::Named(name) => text_nodes(name),
        LabelFilter::Negated(l) => label_nodes(l),
        LabelFilter::Conjunction(ls) | LabelFilter::Disjunction(ls) => {
            ls.iter().map(label_nodes).sum()
        }
    }
}

fn filter_nodes(filter: &ValueFilter) -> usize {
    match filter {
        ValueFilter::Always => 0,
        ValueFilter::Filter(exprs) => all(exprs),
    }
}

fn node_match_nodes(n: &NodeMatch) -> usize {
    1 + text_nodes(&n.binder.0) + label_nodes(&n.spec.label) + filter_nodes(&n.spec.filter)
}

fn edge_match_nodes(e: &EdgeMatch) -> usize {
    1 + text_nodes(&e.binder.0) + label_nodes(&e.spec.label) + filter_nodes(&e.spec.filter)
}

fn group_nodes(group: &PathGroup) -> usize {
    let elements = group.elements.iter().map(|element| match element {
        PathElement::Node(n) => node_match_nodes(n),
        PathElement::Edge(_, e) => edge_match_nodes(e),
        PathElement::Group(g) => group_nodes(g),
    });
    1 + elements.sum::<usize>() + filter_nodes(&group.filter)
}

fn triple_nodes(t: &TripleMatch) -> usize {
    let (lhs, e, rhs) = &t.binders;
    let spec = &t.spec.triple;
    let binders = [lhs, e, rhs]
        .iter()
        .map(|b| 1 + text_nodes(&b.0))
        .sum::<usize>();
    let labels = [&spec.lhs.label, &spec.e.label, &spec.rhs.label];
    let filters = [
        &spec.lhs.filter,
        &spec.e.filter,
        &spec.rhs.filter,
        &t.filter,
    ];
    binders
        + labels.into_iter().map(label_nodes).sum::<usize>()
        + filters.into_iter().map(filter_nodes).sum::<usize>()
}

fn pattern_nodes(pattern: &PathPatternMatch) -> usize {
    match pattern {
        PathPatternMatch::Node(n) => node_match_nodes(n),
        PathPatternMatch::Match(t) => triple_nodes(t),
        PathPatternMatch::Concat(series, _) => {
            let series = series.iter().map(|s| {
                1 + s.triples.iter().map(triple_nodes).sum::<usize>() + filter_nodes(&s.filter)
            });
            series.sum()
        }
        PathPatternMatch::Graph(g) => {
            g.patterns.iter().map(pattern_nodes).sum::<usize>() + filter_nodes(&g.filter)
        }
        PathPatternMatch::Group(g) | PathPatternMatch::Selective(_, g) => group_nodes(g),
    }
}

fn plan_nodes(plan: &LogicalPlan<BindingsOp>) -> usize {
    plan.operators().iter().map(op_nodes).sum()
}

fn op_nodes(op: &BindingsOp) -> usize {
    1 + match op {
        BindingsOp::Scan(s) => s.expr.node_count(),
        BindingsOp::Pivot(p) => all([&p.key, &p.value]),
        BindingsOp::Unpivot(u) => u.expr.node_count(),
        BindingsOp::Filter(f) => f.expr.node_count(),
        BindingsOp::OrderBy(o) => all(o.specs.iter().map(|s| &s.expr)),
        BindingsOp::LimitOffset(l) => all(l.limit.iter().chain(&l.offset)),
        BindingsOp::Join(j) => op_nodes(&j.left) + op_nodes(&j.right) + all(&j.on),
        BindingsOp::Project(p) => {
            let items = p.exprs.iter();
            items
                .map(|(name, e)| text_nodes(name) + e.node_count())
                .sum()
        }
        BindingsOp::ProjectValue(p) => p.expr.node_count(),
        BindingsOp::ExprQuery(q) => q.expr.node_count(),
        BindingsOp::GroupBy(g) => {
            all(g.exprs.values()) + all(g.aggregate_exprs.iter().map(|a| &a.expr))
        }
        BindingsOp::Having(h) => h.expr.node_count(),
        BindingsOp::BagOp(_)
        | BindingsOp::ProjectAll(_)
        | BindingsOp::Distinct
        | BindingsOp::Sink => 0,
    }
}

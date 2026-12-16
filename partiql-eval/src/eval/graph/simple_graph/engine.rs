use crate::error::EvaluationError;
use crate::eval::expr::EvalExpr;
use crate::eval::graph::binding::{ElementRef, MatchBindings};
use crate::eval::graph::engine::{GraphAccess, GraphEngine, GraphExpand, GraphFilter, Stop};
use crate::eval::graph::result::{GraphElement, PathPatternNodes, Triple};
use crate::eval::graph::stats::{product_exceeds, MatchStats, StopReason};

use crate::eval::graph::plan::{
    label_filter_matches, BindSpec, DirectionFilter, EdgeFilter, GraphPlanConvert, LabelFilter,
    NodeFilter, NodeMatch, TripleStepFilter, TripleStepMatch, ValueFilter,
};
use crate::eval::graph::simple_graph::types::SimpleGraphTypes;
use crate::eval::graph::string_graph::StringGraphTypes;
use crate::eval::{EvalContext, GraphWork};
use delegate::delegate;
use indexmap::IndexSet;
use lasso::Rodeo;
use partiql_value::datum::RefTupleView;
use partiql_value::{Adjacent, GEdgeId, GLabelId, GNodeId, GraphIndex, SimpleGraph, Value};
use rustc_hash::FxBuildHasher;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// [`GraphEngine`] for [`SimpleGraph`]
#[derive(Debug, Clone)]
pub struct SimpleGraphEngine<'o> {
    /// The graph.
    pub graph: Rc<SimpleGraph>,
    /// The graph's adjacency index.
    pub(crate) index: Rc<GraphIndex>,
    /// The work done so far.
    pub(crate) stats: MatchStats,
    /// The most work allowed; `0` means no limit.
    limit: usize,
    /// The work counter of the whole query, when the engine runs inside one: its limit then
    /// applies to the work of every graph match of the query together.
    shared: Option<&'o GraphWork>,
    /// The path pattern being matched or joined, from 0, and the number of path patterns.
    pattern: Cell<(usize, usize)>,
    /// Why matching stopped, if it did.
    stopped: Cell<Option<StopReason>>,
    /// A string interner for turning string labels into interned labels.
    pub binder: RefCell<Rodeo>,
    /// The variables the pattern declares.
    declared: &'o [String],
    /// The row of the enclosing query, which the pattern's WHERE clauses can read.
    outer: &'o dyn RefTupleView<'o, Value>,
}

impl<'o> SimpleGraphEngine<'o> {
    pub fn new(
        g: Rc<SimpleGraph>,
        index: Rc<GraphIndex>,
        declared: &'o [String],
        outer: &'o dyn RefTupleView<'o, Value>,
    ) -> Self {
        Self {
            graph: g,
            index,
            stats: MatchStats::default(),
            limit: 0,
            shared: None,
            pattern: Cell::new((0, 1)),
            stopped: Cell::new(None),
            binder: Rodeo::default().into(),
            declared,
            outer,
        }
    }

    /// This engine with `limit` as its most work; `0` means no limit.
    pub fn with_limit(mut self, limit: usize) -> Self {
        self.limit = limit;
        self
    }

    /// This engine spending `work`, the counter of the query it runs in, when there is one.
    /// Its limit replaces the engine's own.
    pub(crate) fn with_work(mut self, work: Option<&'o GraphWork>) -> Self {
        if let Some(work) = work {
            self.limit = work.limit();
        }
        self.shared = work;
        self
    }

    /// The work the limit applies to: the query's, or this engine's own.
    fn used(&self) -> usize {
        self.shared
            .map_or_else(|| self.stats.work.get(), GraphWork::used)
    }

    /// The error that stopped matching, if any.
    pub(crate) fn stop_error(&self) -> Option<EvaluationError> {
        Some(match self.stopped.get()? {
            StopReason::Limit { pattern, patterns } => EvaluationError::GraphBindingLimitExceeded {
                limit: self.limit,
                pattern: pattern + 1,
                patterns,
            },
            StopReason::TooLarge { pattern, patterns } => EvaluationError::GraphTooLarge {
                pattern: pattern + 1,
                patterns,
            },
            StopReason::InvalidPlan(what) => {
                EvaluationError::IllegalState(format!("invalid graph pattern plan: {what}"))
            }
        })
    }

    fn stop(&self, reason: StopReason) -> Stop {
        if self.stopped.get().is_none() {
            self.stopped.set(Some(reason));
        }
        Stop
    }

    fn over_limit(&self) -> Stop {
        let (pattern, patterns) = self.pattern.get();
        self.stop(StopReason::Limit { pattern, patterns })
    }

    /// Whether every expression of a WHERE clause is true for the elements in `bound`.
    fn filter_matches<'n>(
        &'n self,
        exprs: &[Rc<dyn EvalExpr>],
        bound: impl IntoIterator<Item = (&'n str, ElementRef)>,
        ctx: &dyn EvalContext,
    ) -> bool {
        // Evaluating a WHERE binds every declared variable, so it costs one unit for each.
        if self.charge(self.declared.len().max(1)).is_err() {
            return false;
        }
        let mut bindings =
            MatchBindings::new(&self.graph, self.declared, self.outer).with_index(&self.index);
        for (name, element) in bound {
            bindings.bind(name, element);
        }
        exprs
            .iter()
            .all(|expr| matches!(expr.evaluate(&bindings, ctx).as_ref(), Value::Boolean(true)))
    }
}

impl GraphEngine<SimpleGraphTypes> for SimpleGraphEngine<'_> {}

impl GraphAccess<SimpleGraphTypes> for SimpleGraphEngine<'_> {
    delegate! {
        to self.graph {
            fn node(&self, id: &GNodeId) -> &Option<Value>;
            fn edge(&self, id: &GEdgeId) -> &Option<Value>;
        }
    }
}

impl GraphPlanConvert<StringGraphTypes, SimpleGraphTypes> for SimpleGraphEngine<'_> {
    fn convert_label_filter(
        &self,
        label: &LabelFilter<StringGraphTypes>,
    ) -> LabelFilter<SimpleGraphTypes> {
        match label {
            LabelFilter::Always => LabelFilter::Always,
            LabelFilter::Never => LabelFilter::Never,
            LabelFilter::AnyLabel => LabelFilter::AnyLabel,
            LabelFilter::Named(l) => {
                if let Some(l) = self.graph.labels.get(l) {
                    // If the label exists in the graph, filter by it
                    LabelFilter::Named(GLabelId(l))
                } else {
                    // If the label doesn't exist in the graph, it can never match
                    LabelFilter::Never
                }
            }
            LabelFilter::Negated(inner) => {
                LabelFilter::Negated(Box::new(self.convert_label_filter(inner)))
            }
            LabelFilter::Conjunction(inner) => {
                let inner = inner.iter().map(|l| self.convert_label_filter(l));
                LabelFilter::Conjunction(inner.collect())
            }
            LabelFilter::Disjunction(inner) => {
                let inner = inner.iter().map(|l| self.convert_label_filter(l));
                LabelFilter::Disjunction(inner.collect())
            }
        }
    }

    fn convert_binder(&self, binder: &BindSpec<StringGraphTypes>) -> BindSpec<SimpleGraphTypes> {
        BindSpec(self.binder.borrow_mut().get_or_intern(&binder.0))
    }
}

impl GraphPlanConvert<SimpleGraphTypes, StringGraphTypes> for SimpleGraphEngine<'_> {
    fn convert_label_filter(
        &self,
        label: &LabelFilter<SimpleGraphTypes>,
    ) -> LabelFilter<StringGraphTypes> {
        match label {
            LabelFilter::Always => LabelFilter::Always,
            LabelFilter::Never => LabelFilter::Never,
            LabelFilter::AnyLabel => LabelFilter::AnyLabel,
            LabelFilter::Named(l) => {
                LabelFilter::Named(self.graph.labels.resolve(&l.0).to_string())
            }
            LabelFilter::Negated(inner) => {
                LabelFilter::Negated(Box::new(self.convert_label_filter(inner)))
            }
            LabelFilter::Conjunction(inner) => {
                let inner = inner.iter().map(|l| self.convert_label_filter(l));
                LabelFilter::Conjunction(inner.collect())
            }
            LabelFilter::Disjunction(inner) => {
                let inner = inner.iter().map(|l| self.convert_label_filter(l));
                LabelFilter::Disjunction(inner.collect())
            }
        }
    }

    fn convert_binder(&self, binder: &BindSpec<SimpleGraphTypes>) -> BindSpec<StringGraphTypes> {
        BindSpec(self.binder.borrow_mut().resolve(&binder.0).to_string())
    }
}

impl GraphAccess<SimpleGraphTypes> for SimpleGraph {
    fn node(&self, id: &GNodeId) -> &Option<Value> {
        &self.nodes[id.0].value
    }

    fn edge(&self, id: &GEdgeId) -> &Option<Value> {
        &self.edges[id.0].value
    }
}

impl GraphExpand<SimpleGraphTypes> for SimpleGraphEngine<'_> {
    fn heads(
        &self,
        spec: &NodeMatch<SimpleGraphTypes>,
        ctx: &dyn EvalContext,
    ) -> Result<Vec<GNodeId>, Stop> {
        let NodeMatch { binder, spec } = spec;
        let mut heads = vec![];
        for node in (0..self.graph.nodes.len()).map(GNodeId) {
            MatchStats::add(&self.stats.nodes_tested, 1);
            self.charge(1)?;
            if self.node_matches(binder, spec, &node, ctx) {
                MatchStats::add(&self.stats.paths, 1);
                self.charge(1)?;
                heads.push(node);
            }
        }
        Ok(heads)
    }

    fn expand(
        &self,
        from: &GNodeId,
        step: &TripleStepMatch<SimpleGraphTypes>,
        ctx: &dyn EvalContext,
    ) -> Result<Vec<(GEdgeId, GNodeId)>, Stop> {
        let TripleStepMatch {
            binders,
            spec: TripleStepFilter { dir, triple },
            filter,
            ..
        } = step;
        let (in_, undirected, out) = match dir {
            DirectionFilter::L => (true, false, false),
            DirectionFilter::U => (false, true, false),
            DirectionFilter::R => (false, false, true),
            DirectionFilter::LU => (true, true, false),
            DirectionFilter::UR => (false, true, true),
            DirectionFilter::LR => (true, false, true),
            DirectionFilter::LUR => (true, true, true),
        };
        let mut result = vec![];
        let directions = [
            (undirected, Adjacent::Undirected),
            (out, Adjacent::Out),
            (in_, Adjacent::In),
        ];
        for (wanted, adjacent) in directions {
            if !wanted || matches!(triple.e.label, LabelFilter::Never) {
                continue;
            }
            let steps = match &triple.e.label {
                LabelFilter::Named(label) => self.index.labeled_steps(*from, adjacent, *label),
                _ => self.index.steps(*from, adjacent),
            };
            for step in steps {
                MatchStats::add(&self.stats.steps_read, 1);
                self.charge(1)?;
                // A directed self-loop is in both `Out` and `In`; yield it once.
                if adjacent == Adjacent::In && out && step.other == *from {
                    continue;
                }
                let candidate = Triple {
                    lhs: *from,
                    e: step.edge,
                    rhs: step.other,
                };
                if self.edge_matches(&binders.1, &triple.e, &step.edge, ctx)
                    && self.node_matches(&binders.2, &triple.rhs, &step.other, ctx)
                    && self.triple_value_matches(binders, filter, &candidate, ctx)
                {
                    result.push((step.edge, step.other));
                }
            }
        }
        Ok(result)
    }

    fn charge(&self, units: usize) -> Result<(), Stop> {
        if self.stopped.get().is_some() {
            return Err(Stop);
        }
        MatchStats::add(&self.stats.work, units);
        let over = match self.shared {
            Some(work) => !work.charge(units),
            None => self.limit != 0 && self.stats.work.get() > self.limit,
        };
        if over {
            return Err(self.over_limit());
        }
        Ok(())
    }

    fn set_pattern(&self, pattern: usize, patterns: usize) {
        self.pattern.set((pattern, patterns));
    }

    fn reserve_product(&self, a: usize, b: usize) -> Result<(), Stop> {
        if self.limit != 0 && product_exceeds(self.used(), a, b, self.limit) {
            return Err(self.over_limit());
        }
        Ok(())
    }

    fn too_large(&self) -> Stop {
        let (pattern, patterns) = self.pattern.get();
        self.stop(StopReason::TooLarge { pattern, patterns })
    }

    fn invalid_plan(&self, what: &'static str) -> Stop {
        self.stop(StopReason::InvalidPlan(what))
    }

    fn check_node(
        &self,
        spec: &NodeMatch<SimpleGraphTypes>,
        node: &GNodeId,
        ctx: &dyn EvalContext,
    ) -> Result<bool, Stop> {
        MatchStats::add(&self.stats.node_checks, 1);
        self.charge(1)?;
        Ok(self.node_matches(&spec.binder, &spec.spec, node, ctx))
    }

    fn count_stored(&self, entries: usize) {
        MatchStats::add(&self.stats.entries_stored, entries);
    }

    fn note_depth(&self, depth: usize) {
        if depth > self.stats.max_depth.get() {
            self.stats.max_depth.set(depth);
        }
    }

    fn count_join_row_built(&self) {
        MatchStats::add(&self.stats.join_rows_built, 1);
    }

    fn count_join_row_probed(&self) {
        MatchStats::add(&self.stats.join_rows_probed, 1);
    }
}

type FxIndexSet<T> = IndexSet<T, FxBuildHasher>;

impl GraphFilter<SimpleGraphTypes> for SimpleGraphEngine<'_> {
    fn filter_path_nodes(
        &self,
        binders: &[BindSpec<SimpleGraphTypes>],
        spec: &ValueFilter,
        mut bindings: FxIndexSet<PathPatternNodes<SimpleGraphTypes>>,
        ctx: &dyn EvalContext,
    ) -> FxIndexSet<PathPatternNodes<SimpleGraphTypes>> {
        match spec {
            ValueFilter::Always => (),
            ValueFilter::Filter(exprs) => {
                let resolver = self.binder.borrow();
                let names: Vec<&str> = binders.iter().map(|b| resolver.resolve(&b.0)).collect();
                bindings.retain(|path_nodes| {
                    let elements = path_nodes.iter().map(|elt| match elt {
                        GraphElement::Node(node_id) => ElementRef::Node(*node_id),
                        GraphElement::Edge(edge_id) => ElementRef::Edge(*edge_id),
                    });
                    self.filter_matches(exprs, names.iter().copied().zip(elements), ctx)
                });
            }
        }
        bindings
    }

    fn filter_bound<'e>(
        &self,
        singles: &[(
            &BindSpec<SimpleGraphTypes>,
            GraphElement<'e, SimpleGraphTypes>,
        )],
        groups: &[(
            &BindSpec<SimpleGraphTypes>,
            Vec<GraphElement<'e, SimpleGraphTypes>>,
        )],
        spec: &ValueFilter,
        ctx: &dyn EvalContext,
    ) -> bool
    where
        SimpleGraphTypes: 'e,
    {
        let ValueFilter::Filter(exprs) = spec else {
            return true;
        };
        // Evaluating a WHERE binds every declared variable, so it costs one unit for each, and
        // each element of a group's list one more.
        let entries = groups.iter().fold(self.declared.len().max(1), |n, (_, e)| {
            n.saturating_add(e.len())
        });
        if self.charge(entries).is_err() {
            return false;
        }
        let resolver = self.binder.borrow();
        let lists: Vec<Vec<ElementRef>> = groups
            .iter()
            .map(|(_, elements)| elements.iter().map(element_ref).collect())
            .collect();
        let mut bindings =
            MatchBindings::new(&self.graph, self.declared, self.outer).with_index(&self.index);
        for (binder, element) in singles {
            bindings.bind(resolver.resolve(&binder.0), element_ref(element));
        }
        for ((binder, _), list) in groups.iter().zip(&lists) {
            bindings.bind_group(resolver.resolve(&binder.0), list);
        }
        exprs
            .iter()
            .all(|expr| matches!(expr.evaluate(&bindings, ctx).as_ref(), Value::Boolean(true)))
    }
}

fn element_ref(element: &GraphElement<'_, SimpleGraphTypes>) -> ElementRef {
    match element {
        GraphElement::Node(id) => ElementRef::Node(**id),
        GraphElement::Edge(id) => ElementRef::Edge(**id),
    }
}

impl SimpleGraphEngine<'_> {
    #[inline]
    fn triple_value_matches(
        &self,
        binders: &(
            BindSpec<SimpleGraphTypes>,
            BindSpec<SimpleGraphTypes>,
            BindSpec<SimpleGraphTypes>,
        ),
        spec: &ValueFilter,
        triple: &Triple<SimpleGraphTypes>,
        ctx: &dyn EvalContext,
    ) -> bool {
        match spec {
            ValueFilter::Always => true,
            ValueFilter::Filter(exprs) => {
                let resolver = self.binder.borrow();
                let (bl, be, br) = binders;
                let Triple { lhs, e, rhs } = triple;
                let bound = [
                    (resolver.resolve(&bl.0), ElementRef::Node(*lhs)),
                    (resolver.resolve(&be.0), ElementRef::Edge(*e)),
                    (resolver.resolve(&br.0), ElementRef::Node(*rhs)),
                ];
                self.filter_matches(exprs, bound, ctx)
            }
        }
    }

    #[inline]
    fn node_matches(
        &self,
        binder: &BindSpec<SimpleGraphTypes>,
        spec: &NodeFilter<SimpleGraphTypes>,
        node: &GNodeId,
        ctx: &dyn EvalContext,
    ) -> bool {
        let NodeFilter { label, filter } = spec;
        match (label, filter) {
            (LabelFilter::Never, _) => false,
            (LabelFilter::Always, ValueFilter::Always) => true,
            (LabelFilter::Always, v) => self.node_value_matches(binder, v, node, ctx),
            (l, ValueFilter::Always) => self.node_label_matches(binder, l, node, ctx),
            (l, v) => {
                self.node_label_matches(binder, l, node, ctx)
                    && self.node_value_matches(binder, v, node, ctx)
            }
        }
    }

    fn node_label_matches(
        &self,
        _binder: &BindSpec<SimpleGraphTypes>,
        spec: &LabelFilter<SimpleGraphTypes>,
        node: &GNodeId,
        _ctx: &dyn EvalContext,
    ) -> bool {
        let labels = &self.graph.nodes[node.0].labels.0;
        label_filter_matches(spec, !labels.is_empty(), &|l| labels.contains(l))
    }

    fn node_value_matches(
        &self,
        binder: &BindSpec<SimpleGraphTypes>,
        spec: &ValueFilter,
        node: &GNodeId,
        ctx: &dyn EvalContext,
    ) -> bool {
        match spec {
            ValueFilter::Always => true,
            ValueFilter::Filter(exprs) => {
                let resolver = self.binder.borrow();
                let bound = [(resolver.resolve(&binder.0), ElementRef::Node(*node))];
                self.filter_matches(exprs, bound, ctx)
            }
        }
    }

    #[inline]
    fn edge_matches(
        &self,
        binder: &BindSpec<SimpleGraphTypes>,
        spec: &EdgeFilter<SimpleGraphTypes>,
        edge: &GEdgeId,
        ctx: &dyn EvalContext,
    ) -> bool {
        let EdgeFilter { label, filter } = spec;
        match (label, filter) {
            (LabelFilter::Never, _) => false,
            (LabelFilter::Always, ValueFilter::Always) => true,
            (LabelFilter::Always, v) => self.edge_value_matches(binder, v, edge, ctx),
            (l, ValueFilter::Always) => self.edge_label_matches(binder, l, edge, ctx),
            (l, v) => {
                self.edge_label_matches(binder, l, edge, ctx)
                    && self.edge_value_matches(binder, v, edge, ctx)
            }
        }
    }

    fn edge_label_matches(
        &self,
        _binder: &BindSpec<SimpleGraphTypes>,
        spec: &LabelFilter<SimpleGraphTypes>,
        edge: &GEdgeId,
        _ctx: &dyn EvalContext,
    ) -> bool {
        let labels = &self.graph.edges[edge.0].labels.0;
        label_filter_matches(spec, !labels.is_empty(), &|l| labels.contains(l))
    }

    fn edge_value_matches(
        &self,
        binder: &BindSpec<SimpleGraphTypes>,
        spec: &ValueFilter,
        edge: &GEdgeId,
        ctx: &dyn EvalContext,
    ) -> bool {
        match spec {
            ValueFilter::Always => true,
            ValueFilter::Filter(exprs) => {
                let resolver = self.binder.borrow();
                let bound = [(resolver.resolve(&binder.0), ElementRef::Edge(*edge))];
                self.filter_matches(exprs, bound, ctx)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use partiql_value::datum::DatumTupleRef;
    use partiql_value::GraphBuilder;

    #[test]
    fn a_pattern_too_large_to_join_is_reported() {
        let graph = Rc::new(GraphBuilder::new().build().expect("graph"));
        let index = Rc::new(GraphIndex::build(&graph));
        let outer = partiql_value::Tuple::new();
        let outer = DatumTupleRef::Tuple(&outer);
        let declared = vec![];
        let engine = SimpleGraphEngine::new(graph, index, &declared, &outer);
        assert!(engine.stop_error().is_none());
        engine.set_pattern(1, 3);
        let _ = engine.too_large();
        assert_eq!(
            engine.stop_error().map(|e| e.to_string()).as_deref(),
            Some("path pattern 2 of 3 has more than 4294967295 matches, more than a graph pattern join can hold")
        );
    }
}

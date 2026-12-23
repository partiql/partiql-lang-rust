use crate::engine::{
    GraphAccess, GraphEngine, GraphExpand, GraphFilter, Stop, EDGE_LOOKUP_COST, STEP_COUNT_COST,
    STEP_READ_COST, TWO_STEP_COUNT_COST,
};
use crate::result::{GraphElement, PathPatternNodes, Triple};
use crate::stats::{product_exceeds, MatchStats, StopReason};

use crate::error::GraphError;
use crate::host::GraphHost;
use crate::plan::{
    label_filter_matches, BindSpec, DirectionFilter, EdgeFilter, FilterId, GraphPlanConvert,
    LabelFilter, NodeFilter, NodeMatch, TripleStepFilter, TripleStepMatch, ValueFilter,
};
use crate::simple_graph::types::SimpleGraphTypes;
use crate::string_graph::StringGraphTypes;
use crate::work::GraphWork;
use indexmap::IndexSet;
use lasso::Rodeo;
use partiql_value::{
    Adjacent, GEdgeId, GElemRef, GNodeId, GraphIndex, GraphTopology, SimpleGraph, Value,
};
use rustc_hash::FxBuildHasher;
use smallvec::SmallVec;
use std::cell::{Cell, RefCell};
use std::fmt::{Debug, Formatter};
use std::rc::Rc;
use std::sync::Arc;

/// [`GraphEngine`] for [`SimpleGraph`], run by the engine `H`.
pub struct SimpleGraphEngine<'o, H: GraphHost> {
    /// The graph.
    pub(crate) graph: EngineGraph,
    /// The work done so far.
    pub(crate) stats: MatchStats,
    /// The most work allowed.
    limit: usize,
    /// The work counter of the whole query, when the engine runs inside one: its limit then
    /// applies to the work of every graph match of the query together.
    shared: Option<&'o GraphWork>,
    /// The path pattern being matched or joined, from 0, and the number of path patterns.
    pattern: Cell<(usize, usize)>,
    /// Why matching stopped, if it did.
    stopped: Cell<Option<StopReason>>,
    /// A string interner for turning string labels into interned labels.
    pub(crate) binder: RefCell<Rodeo>,
    /// The number of variables the pattern declares.
    declared: usize,
    /// The engine that evaluates the pattern's WHERE clauses.
    host: &'o H,
}

/// The graph an engine matches: a graph value, or only the topology of one, for an engine whose
/// host keeps the payloads in its own values.
#[derive(Debug)]
pub(crate) enum EngineGraph {
    Value(Rc<SimpleGraph>),
    Topology(Arc<GraphTopology>),
}

impl EngineGraph {
    pub(crate) fn topology(&self) -> &GraphTopology {
        match self {
            EngineGraph::Value(g) => g.topology(),
            EngineGraph::Topology(t) => t,
        }
    }

    /// The payload of `elem`; none when the engine has only the topology.
    fn payload(&self, elem: GElemRef) -> Option<&Value> {
        match self {
            EngineGraph::Value(g) => g.payload(elem),
            EngineGraph::Topology(_) => None,
        }
    }
}

impl<H: GraphHost> Debug for SimpleGraphEngine<'_, H> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SimpleGraphEngine")
            .field("graph", &self.graph)
            .field("stats", &self.stats)
            .field("limit", &self.limit)
            .field("stopped", &self.stopped)
            .finish_non_exhaustive()
    }
}

impl<'o, H: GraphHost> SimpleGraphEngine<'o, H> {
    /// An engine over `g` that `host` runs. It spends the query's [`GraphHost::graph_work`]
    /// when there is one, under its limit, and otherwise counts its own work against
    /// [`GraphHost::max_graph_bindings`]. It reads the adjacency index the graph was built
    /// with, so it builds nothing.
    pub fn new(g: Rc<SimpleGraph>, host: &'o H) -> Self {
        Self::over(EngineGraph::Value(g), host)
    }

    /// An engine over the graph with `topology`, as [`Self::new`] makes one, for a host that
    /// keeps the payloads: the engine reads no payload, so [`GraphAccess`] gives none, and
    /// [`GraphEvaluator::eval`](crate::evaluator::GraphEvaluator::eval) gives rows with no
    /// variable. Use [`GraphEvaluator::eval_rows`](crate::evaluator::GraphEvaluator::eval_rows).
    pub fn over_topology(topology: Arc<GraphTopology>, host: &'o H) -> Self {
        Self::over(EngineGraph::Topology(topology), host)
    }

    fn over(graph: EngineGraph, host: &'o H) -> Self {
        let shared = host.graph_work();
        Self {
            graph,
            stats: MatchStats::default(),
            limit: shared.map_or_else(|| host.max_graph_bindings(), GraphWork::limit),
            shared,
            pattern: Cell::new((0, 1)),
            stopped: Cell::new(None),
            binder: Rodeo::default().into(),
            declared: host.declared_variables(),
            host,
        }
    }

    fn index(&self) -> &GraphIndex {
        self.graph.topology().index()
    }

    /// The work the limit applies to: the query's, or this engine's own.
    fn used(&self) -> usize {
        self.shared
            .map_or_else(|| self.stats.work.get(), GraphWork::used)
    }

    /// Whether `units` more work stays within the limit.
    fn fits(&self, units: usize) -> bool {
        self.used()
            .checked_add(units)
            .is_some_and(|total| total <= self.limit)
    }

    /// Whether the host stopped the match ([`GraphHost::failed`]). [`Self::stop_error`] is
    /// then `None`, as for a match that finished, so a host that can fail checks its own error
    /// before it reads the rows.
    pub fn stopped_by_host(&self) -> bool {
        matches!(self.stopped.get(), Some(StopReason::HostFailed))
    }

    /// The error that stopped matching, if any. A match the host stopped has none
    /// ([`Self::stopped_by_host`]): the host has its own.
    pub fn stop_error(&self) -> Option<GraphError> {
        Some(match self.stopped.get()? {
            StopReason::Limit { pattern, patterns } => GraphError::LimitExceeded {
                limit: self.limit,
                pattern: pattern + 1,
                patterns,
            },
            StopReason::TooLarge { pattern, patterns } => GraphError::TooLarge {
                pattern: pattern + 1,
                patterns,
            },
            StopReason::InvalidPlan(what) => GraphError::InvalidPlan(what),
            StopReason::HostFailed => return None,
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

    /// The work of evaluating one WHERE with no group bound: it binds every declared
    /// variable, so it costs one unit for each, and at least one.
    fn where_units(&self) -> usize {
        self.declared.max(1)
    }

    /// Whether every expression of a WHERE clause is true for the elements in `bound`.
    fn filter_matches<'n>(
        &'n self,
        exprs: &[FilterId],
        bound: impl IntoIterator<Item = (&'n str, GElemRef)>,
    ) -> bool {
        if self.charge(self.where_units()).is_err() {
            return false;
        }
        let singles: SmallVec<[(&str, GElemRef); 4]> = bound.into_iter().collect();
        self.host.filter(exprs, &singles, &[])
    }
}

impl<H: GraphHost> GraphEngine<SimpleGraphTypes> for SimpleGraphEngine<'_, H> {}

impl<H: GraphHost> GraphAccess<SimpleGraphTypes> for SimpleGraphEngine<'_, H> {
    fn node(&self, id: &GNodeId) -> Option<&Value> {
        self.graph.payload(GElemRef::Node(*id))
    }

    fn edge(&self, id: &GEdgeId) -> Option<&Value> {
        self.graph.payload(GElemRef::Edge(*id))
    }
}

impl<H: GraphHost> GraphPlanConvert<StringGraphTypes, SimpleGraphTypes>
    for SimpleGraphEngine<'_, H>
{
    fn convert_label_filter(
        &self,
        label: &LabelFilter<StringGraphTypes>,
    ) -> LabelFilter<SimpleGraphTypes> {
        match label {
            LabelFilter::Always => LabelFilter::Always,
            LabelFilter::Never => LabelFilter::Never,
            LabelFilter::AnyLabel => LabelFilter::AnyLabel,
            LabelFilter::Named(l) => {
                if let Some(l) = self.graph.topology().label_id(l) {
                    // If the label exists in the graph, filter by it
                    LabelFilter::Named(l)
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

impl<H: GraphHost> GraphPlanConvert<SimpleGraphTypes, StringGraphTypes>
    for SimpleGraphEngine<'_, H>
{
    fn convert_label_filter(
        &self,
        label: &LabelFilter<SimpleGraphTypes>,
    ) -> LabelFilter<StringGraphTypes> {
        match label {
            LabelFilter::Always => LabelFilter::Always,
            LabelFilter::Never => LabelFilter::Never,
            LabelFilter::AnyLabel => LabelFilter::AnyLabel,
            LabelFilter::Named(l) => LabelFilter::Named(
                (self.graph.topology().label_name(*l))
                    .unwrap_or_default()
                    .to_string(),
            ),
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
    fn node(&self, id: &GNodeId) -> Option<&Value> {
        self.payload(GElemRef::Node(*id))
    }

    fn edge(&self, id: &GEdgeId) -> Option<&Value> {
        self.payload(GElemRef::Edge(*id))
    }
}

/// Whether [`GraphExpand::expand`] evaluates no WHERE for `step` but its right-hand node's:
/// none on its edge or the triple.
fn no_where_but_node(step: &TripleStepMatch<SimpleGraphTypes>) -> bool {
    let TripleStepMatch {
        spec: TripleStepFilter { triple, .. },
        filter,
        ..
    } = step;
    [filter, &triple.e.filter]
        .into_iter()
        .all(|f| matches!(f, ValueFilter::Always))
}

/// Whether [`GraphExpand::expand`] evaluates no WHERE for `step`: none on its edge, its
/// right-hand node or the triple. It leaves out the label tests, which evaluate nothing. Keep it
/// in step with the tests `expand` runs on each step it reads.
fn no_where(step: &TripleStepMatch<SimpleGraphTypes>) -> bool {
    let TripleStepMatch {
        spec: TripleStepFilter { triple, .. },
        filter,
        ..
    } = step;
    [filter, &triple.e.filter, &triple.rhs.filter]
        .into_iter()
        .all(|f| matches!(f, ValueFilter::Always))
}

impl<H: GraphHost> GraphExpand<SimpleGraphTypes> for SimpleGraphEngine<'_, H> {
    fn heads(&self, spec: &NodeMatch<SimpleGraphTypes>) -> Result<Vec<GNodeId>, Stop> {
        let NodeMatch { binder, spec } = spec;
        if let Some(heads) = self.seeded_heads(binder, spec) {
            return heads;
        }
        let mut heads = vec![];
        for node in self.graph.topology().nodes() {
            MatchStats::add(&self.stats.nodes_tested, 1);
            self.charge(1)?;
            if self.node_matches(binder, spec, &node) {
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
                LabelFilter::Named(label) => self.index().labeled_steps(*from, adjacent, *label),
                _ => self.index().steps(*from, adjacent),
            };
            for step in steps {
                MatchStats::add(&self.stats.steps_read, 1);
                self.charge(STEP_READ_COST)?;
                // A directed self-loop is in both `Out` and `In`; yield it once.
                if adjacent == Adjacent::In && out && step.other == *from {
                    continue;
                }
                let candidate = Triple {
                    lhs: *from,
                    e: step.edge,
                    rhs: step.other,
                };
                // `no_where` lists the WHEREs of these tests; keep the two in step.
                if self.edge_matches(&binders.1, &triple.e, &step.edge)
                    && self.node_matches(&binders.2, &triple.rhs, &step.other)
                    && self.triple_value_matches(binders, filter, &candidate)
                {
                    result.push((step.edge, step.other));
                }
            }
        }
        Ok(result)
    }

    fn work_done(&self) -> usize {
        self.stats.work.get()
    }

    fn charge(&self, units: usize) -> Result<(), Stop> {
        if self.stopped.get().is_some() {
            return Err(Stop);
        }
        if self.host.failed() {
            return Err(self.stop(StopReason::HostFailed));
        }
        MatchStats::add(&self.stats.work, units);
        let over = match self.shared {
            Some(work) => !work.charge(units),
            None => self.stats.work.get() > self.limit,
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
        if product_exceeds(self.used(), a, b, self.limit) {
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

    fn check_node(&self, spec: &NodeMatch<SimpleGraphTypes>, node: &GNodeId) -> Result<bool, Stop> {
        MatchStats::add(&self.stats.node_checks, 1);
        self.charge(1)?;
        Ok(self.node_matches(&spec.binder, &spec.spec, node))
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

    fn count_steps(
        &self,
        from: &GNodeId,
        step: &TripleStepMatch<SimpleGraphTypes>,
    ) -> Option<Result<usize, Stop>> {
        // With no edge to take off, the count reads one slot and charges `STEP_COUNT_COST`.
        self.count_steps_except(from, step, &[])
    }

    fn count_two_steps(
        &self,
        head: &NodeMatch<SimpleGraphTypes>,
        first: &TripleStepMatch<SimpleGraphTypes>,
        second: &TripleStepMatch<SimpleGraphTypes>,
    ) -> Option<Result<usize, Stop>> {
        // `second.spec.triple.lhs` is never read: a series tests each step's left-hand node
        // only for its first step, as the head, and later steps start from a node the step
        // before has already tested through its right-hand node (see `expand`). So the middle
        // node's tests are all on `first.spec.triple.rhs`.
        if !matches!(head.spec.label, LabelFilter::Always)
            || !matches!(head.spec.filter, ValueFilter::Always)
            || !no_where_but_node(first)
            || !no_where(second)
            || !matches!(second.spec.triple.rhs.label, LabelFilter::Always)
        {
            return None;
        }
        // One direction each, so no directed self-loop is skipped. The paths that reach a
        // middle node `m` through `first` are its steps in the opposite slot: a step from `a`
        // to `m` is listed at `m` once, with `a` at its other end.
        let into = match first.spec.dir {
            DirectionFilter::R => Adjacent::In,
            DirectionFilter::L => Adjacent::Out,
            DirectionFilter::U => Adjacent::Undirected,
            _ => return None,
        };
        let onward = match second.spec.dir {
            DirectionFilter::R => Adjacent::Out,
            DirectionFilter::L => Adjacent::In,
            DirectionFilter::U => Adjacent::Undirected,
            _ => return None,
        };
        for label in [&first.spec.triple.e.label, &second.spec.triple.e.label] {
            // A label the graph does not have matches nothing, which matching finds at once.
            if !matches!(label, LabelFilter::Always | LabelFilter::Named(_)) {
                return None;
            }
        }
        let steps = |node: GNodeId, adjacent: Adjacent, label: &LabelFilter<SimpleGraphTypes>| {
            match label {
                LabelFilter::Named(label) => {
                    self.index().labeled_steps(node, adjacent, *label).len()
                }
                _ => self.index().steps(node, adjacent).len(),
            }
        };
        let middle = &first.spec.triple.rhs;
        let resolver = self.binder.borrow();
        let variable = resolver.resolve(&first.binders.2 .0);
        let mut total: Option<usize> = Some(0);
        // The middle nodes whose WHERE is evaluated: those matching would test, the ones its
        // label admits that some step reaches.
        let mut tested: usize = 0;
        for m in self.graph.topology().nodes() {
            // A label test evaluates nothing and charges nothing.
            if !self.node_label_matches(&first.binders.2, &middle.label, &m) {
                continue;
            }
            let reached = steps(m, into, &first.spec.triple.e.label);
            if reached == 0 {
                continue;
            }
            if let ValueFilter::Filter(exprs) = &middle.filter {
                tested += 1;
                // A WHERE the host cannot answer once per node is matched path by path, so that
                // it records its errors where matching records them. Nothing is charged yet. The
                // answers so far stay in the host's table, and the matching that follows reads
                // and charges them as it tests each node. The WHERE is answered before any
                // charge on purpose: a budget error first would drop the errors matching records
                // before it reaches that point.
                if !self.host.node_where(variable, exprs, m)? {
                    continue;
                }
            }
            let from = steps(m, onward, &second.spec.triple.e.label);
            total = total.and_then(|sum| sum.checked_add(reached.checked_mul(from)?));
        }
        drop(resolver);
        // One unit per node, one per step count read, and one WHERE per middle node tested:
        // the work done, not the work of the paths counted. This charge is not matching's, so
        // there is no unit of matching to stop at. It is made in one go, after the WHERE has
        // been answered for every node without recording anything, and a budget it does not
        // fit stops the count with the budget error.
        let nodes = self.graph.topology().node_count();
        let units = nodes
            .checked_mul(TWO_STEP_COUNT_COST)?
            .checked_add(tested.checked_mul(self.where_units())?)?;
        MatchStats::add(&self.stats.nodes_tested, nodes);
        if let Err(stop) = self.charge(units) {
            return Some(Err(stop));
        }
        let Some(total) = total else {
            return Some(Err(self.too_large()));
        };
        Some(Ok(total))
    }

    fn count_steps_except(
        &self,
        from: &GNodeId,
        step: &TripleStepMatch<SimpleGraphTypes>,
        except: &[GEdgeId],
    ) -> Option<Result<usize, Stop>> {
        let TripleStepMatch {
            spec: TripleStepFilter { dir, triple },
            ..
        } = step;
        if !no_where(step) || !matches!(triple.rhs.label, LabelFilter::Always) {
            return None;
        }
        // One direction, so `expand` skips no directed self-loop.
        let adjacent = match dir {
            DirectionFilter::R => Adjacent::Out,
            DirectionFilter::L => Adjacent::In,
            DirectionFilter::U => Adjacent::Undirected,
            _ => return None,
        };
        let steps = match &triple.e.label {
            // `expand` reads nothing for a label the graph does not have.
            LabelFilter::Never => return Some(Ok(0)),
            LabelFilter::Always => self.index().steps(*from, adjacent),
            LabelFilter::Named(label) => self.index().labeled_steps(*from, adjacent, *label),
            _ => return None,
        };
        let units = except
            .len()
            .saturating_mul(EDGE_LOOKUP_COST)
            .saturating_add(STEP_COUNT_COST);
        if let Err(stop) = self.charge(units) {
            return Some(Err(stop));
        }
        // A slot lists each edge at most once, sorted by edge, and `except` holds distinct
        // edges, so each one found is one step fewer.
        let found = except
            .iter()
            .filter(|edge| steps.binary_search_by_key(*edge, |s| s.edge).is_ok())
            .count();
        Some(Ok(steps.len() - found))
    }
}

type FxIndexSet<T> = IndexSet<T, FxBuildHasher>;

impl<H: GraphHost> GraphFilter<SimpleGraphTypes> for SimpleGraphEngine<'_, H> {
    fn filter_path_nodes(
        &self,
        binders: &[BindSpec<SimpleGraphTypes>],
        spec: &ValueFilter,
        mut bindings: FxIndexSet<PathPatternNodes<SimpleGraphTypes>>,
    ) -> FxIndexSet<PathPatternNodes<SimpleGraphTypes>> {
        match spec {
            ValueFilter::Always => (),
            ValueFilter::Filter(exprs) => {
                let resolver = self.binder.borrow();
                let names: Vec<&str> = binders.iter().map(|b| resolver.resolve(&b.0)).collect();
                bindings.retain(|path_nodes| {
                    let elements = path_nodes.iter().map(|elt| match elt {
                        GraphElement::Node(node_id) => GElemRef::Node(*node_id),
                        GraphElement::Edge(edge_id) => GElemRef::Edge(*edge_id),
                    });
                    self.filter_matches(exprs, names.iter().copied().zip(elements))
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
    ) -> bool
    where
        SimpleGraphTypes: 'e,
    {
        let ValueFilter::Filter(exprs) = spec else {
            return true;
        };
        // Evaluating a WHERE binds every declared variable, so it costs one unit for each, and
        // each element of a group's list one more.
        let entries = groups
            .iter()
            .fold(self.declared.max(1), |n, (_, e)| n.saturating_add(e.len()));
        if self.charge(entries).is_err() {
            return false;
        }
        let resolver = self.binder.borrow();
        let lists: Vec<Vec<GElemRef>> = groups
            .iter()
            .map(|(_, elements)| elements.iter().map(GElemRef::from).collect())
            .collect();
        let singles: SmallVec<[(&str, GElemRef); 4]> = singles
            .iter()
            .map(|(binder, element)| (resolver.resolve(&binder.0), GElemRef::from(element)))
            .collect();
        let groups: SmallVec<[(&str, &[GElemRef]); 2]> = groups
            .iter()
            .zip(&lists)
            .map(|((binder, _), list)| (resolver.resolve(&binder.0), list.as_slice()))
            .collect();
        self.host.filter(exprs, &singles, &groups)
    }
}

impl From<&GraphElement<'_, SimpleGraphTypes>> for GElemRef {
    fn from(element: &GraphElement<'_, SimpleGraphTypes>) -> Self {
        match element {
            GraphElement::Node(id) => GElemRef::Node(**id),
            GraphElement::Edge(id) => GElemRef::Edge(**id),
        }
    }
}

impl<H: GraphHost> SimpleGraphEngine<'_, H> {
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
    ) -> bool {
        match spec {
            ValueFilter::Always => true,
            ValueFilter::Filter(exprs) => {
                let resolver = self.binder.borrow();
                let (bl, be, br) = binders;
                let Triple { lhs, e, rhs } = triple;
                let bound = [
                    (resolver.resolve(&bl.0), GElemRef::Node(*lhs)),
                    (resolver.resolve(&be.0), GElemRef::Edge(*e)),
                    (resolver.resolve(&br.0), GElemRef::Node(*rhs)),
                ];
                self.filter_matches(exprs, bound)
            }
        }
    }

    #[inline]
    fn node_matches(
        &self,
        binder: &BindSpec<SimpleGraphTypes>,
        spec: &NodeFilter<SimpleGraphTypes>,
        node: &GNodeId,
    ) -> bool {
        let NodeFilter { label, filter } = spec;
        match (label, filter) {
            (LabelFilter::Never, _) => false,
            (LabelFilter::Always, ValueFilter::Always) => true,
            (LabelFilter::Always, v) => self.node_value_matches(binder, v, node),
            (l, ValueFilter::Always) => self.node_label_matches(binder, l, node),
            (l, v) => {
                self.node_label_matches(binder, l, node) && self.node_value_matches(binder, v, node)
            }
        }
    }

    fn node_label_matches(
        &self,
        _binder: &BindSpec<SimpleGraphTypes>,
        spec: &LabelFilter<SimpleGraphTypes>,
        node: &GNodeId,
    ) -> bool {
        let labels = self.graph.topology().labels(GElemRef::Node(*node));
        label_filter_matches(spec, !labels.is_empty(), &|l| {
            labels.binary_search(l).is_ok()
        })
    }

    fn node_value_matches(
        &self,
        binder: &BindSpec<SimpleGraphTypes>,
        spec: &ValueFilter,
        node: &GNodeId,
    ) -> bool {
        match spec {
            ValueFilter::Always => true,
            ValueFilter::Filter(exprs) => {
                let resolver = self.binder.borrow();
                let bound = [(resolver.resolve(&binder.0), GElemRef::Node(*node))];
                self.filter_matches(exprs, bound)
            }
        }
    }

    #[inline]
    fn edge_matches(
        &self,
        binder: &BindSpec<SimpleGraphTypes>,
        spec: &EdgeFilter<SimpleGraphTypes>,
        edge: &GEdgeId,
    ) -> bool {
        let EdgeFilter { label, filter } = spec;
        match (label, filter) {
            (LabelFilter::Never, _) => false,
            (LabelFilter::Always, ValueFilter::Always) => true,
            (LabelFilter::Always, v) => self.edge_value_matches(binder, v, edge),
            (l, ValueFilter::Always) => self.edge_label_matches(binder, l, edge),
            (l, v) => {
                self.edge_label_matches(binder, l, edge) && self.edge_value_matches(binder, v, edge)
            }
        }
    }

    fn edge_label_matches(
        &self,
        _binder: &BindSpec<SimpleGraphTypes>,
        spec: &LabelFilter<SimpleGraphTypes>,
        edge: &GEdgeId,
    ) -> bool {
        let labels = self.graph.topology().labels(GElemRef::Edge(*edge));
        label_filter_matches(spec, !labels.is_empty(), &|l| {
            labels.binary_search(l).is_ok()
        })
    }

    fn edge_value_matches(
        &self,
        binder: &BindSpec<SimpleGraphTypes>,
        spec: &ValueFilter,
        edge: &GEdgeId,
    ) -> bool {
        match spec {
            ValueFilter::Always => true,
            ValueFilter::Filter(exprs) => {
                let resolver = self.binder.borrow();
                let bound = [(resolver.resolve(&binder.0), GElemRef::Edge(*edge))];
                self.filter_matches(exprs, bound)
            }
        }
    }

    /// The heads of `spec` from the host's index ([`GraphHost::seed`]), with the results,
    /// errors, counts and work of the scan in [`GraphExpand::heads`]. `None`, with nothing
    /// done, when the head has a label or more than one WHERE, when the host has no index, or
    /// when the scan's work might pass the limit, so that the scan runs and stops where it
    /// always does.
    fn seeded_heads(
        &self,
        binder: &BindSpec<SimpleGraphTypes>,
        spec: &NodeFilter<SimpleGraphTypes>,
    ) -> Option<Result<Vec<GNodeId>, Stop>> {
        let NodeFilter {
            label: LabelFilter::Always,
            filter: ValueFilter::Filter(exprs),
        } = spec
        else {
            return None;
        };
        let [filter] = exprs.as_ref() else {
            return None;
        };
        // The scan charges one unit per node, one per variable for each WHERE (at least one),
        // and one per node kept. Asking for the index only when that fits keeps a small
        // budget from paying for an index build.
        let nodes = self.graph.topology().node_count();
        let per_where = self.where_units();
        let tested = nodes.checked_mul(per_where.checked_add(1)?)?;
        if !self.fits(tested) {
            return None;
        }
        let found = {
            let resolver = self.binder.borrow();
            self.host.seed(resolver.resolve(&binder.0), *filter)?
        };
        // A list that breaks the contract, not strictly increasing or with a node the graph
        // does not have, is not used: the scan runs instead.
        let ordered =
            found.windows(2).all(|w| w[0] < w[1]) && found.last().is_none_or(|n| n.index() < nodes);
        if !ordered || !self.fits(tested.checked_add(found.len())?) {
            return None;
        }
        // Every node is tested; the nodes not found cost their test and their WHERE at once,
        // and each node found is tested as the scan tests it.
        MatchStats::add(&self.stats.nodes_tested, nodes);
        let others = (nodes - found.len()).saturating_mul(per_where);
        if let Err(stop) = self.charge(nodes.saturating_add(others)) {
            return Some(Err(stop));
        }
        let mut heads = Vec::with_capacity(found.len());
        for node in found {
            if self.node_matches(binder, spec, &node) {
                MatchStats::add(&self.stats.paths, 1);
                if let Err(stop) = self.charge(1) {
                    return Some(Err(stop));
                }
                heads.push(node);
            }
        }
        Some(Ok(heads))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_host::TestHost;
    use partiql_value::GraphBuilder;

    /// Ten nodes, and a WHERE true for nodes 3 and 7.
    fn seeded_host(limit: usize, seeded: bool) -> TestHost {
        let mut host = TestHost::new(limit);
        host.declared = 2;
        let filter = host.add(Box::new(
            |singles, _| matches!(singles, [(_, GElemRef::Node(n))] if [3, 7].contains(&n.index())),
        ));
        if seeded {
            host.seeds = vec![(
                "a".to_string(),
                filter,
                vec![GNodeId::new(3), GNodeId::new(7)],
            )];
        }
        host
    }

    fn heads_of(
        host: &TestHost,
        label: LabelFilter<StringGraphTypes>,
    ) -> (Option<Vec<GNodeId>>, MatchStats) {
        let mut g = GraphBuilder::new();
        for i in 0..10 {
            g = g.node(format!("n{i}"), ["A"], None);
        }
        let engine = SimpleGraphEngine::new(Rc::new(g.build().expect("graph")), host);
        let spec = NodeMatch {
            binder: engine.convert_binder(&BindSpec("a".to_string())),
            spec: NodeFilter {
                label: engine.convert_label_filter(&label),
                filter: ValueFilter::Filter(Box::new([FilterId(0)])),
            },
        };
        // A WHERE past the limit is false, and the stop is noted for the caller.
        let heads = engine
            .heads(&spec)
            .ok()
            .filter(|_| engine.stop_error().is_none());
        (heads, engine.stats.clone())
    }

    #[test]
    fn a_seeded_head_is_the_scan_at_every_limit() {
        // The scan costs 10 tests, 10 WHEREs of 2 units and 2 kept nodes: 32 units.
        let (heads, stats) = heads_of(&seeded_host(usize::MAX, false), LabelFilter::Always);
        assert_eq!(heads, Some(vec![GNodeId::new(3), GNodeId::new(7)]));
        assert_eq!(stats.work.get(), 32);
        for limit in (0..=33).chain([usize::MAX]) {
            for label in [LabelFilter::Always, LabelFilter::Named("A".to_string())] {
                let scanned = heads_of(&seeded_host(limit, false), label.clone());
                let seeded = heads_of(&seeded_host(limit, true), label);
                assert_eq!(seeded.0, scanned.0, "limit {limit}");
                assert_eq!(seeded.1.work.get(), scanned.1.work.get(), "limit {limit}");
                assert_eq!(seeded.1.nodes_tested.get(), scanned.1.nodes_tested.get());
                assert_eq!(seeded.1.paths.get(), scanned.1.paths.get());
            }
        }
    }

    #[test]
    fn a_seed_is_read_only_for_its_variable_and_within_the_limit() {
        let mut host = seeded_host(usize::MAX, true);
        // A seed that is wrong for `a` shows whether it was read.
        host.seeds[0].0 = "b".to_string();
        host.seeds.push(("b".to_string(), FilterId(0), vec![]));
        let (heads, _) = heads_of(&host, LabelFilter::Always);
        assert_eq!(heads, Some(vec![GNodeId::new(3), GNodeId::new(7)]));
        // The same wrong seed for `a` is read, when the scan's work fits.
        host.seeds[0].0 = "a".to_string();
        host.seeds[0].2 = vec![GNodeId::new(7)];
        let (heads, _) = heads_of(&host, LabelFilter::Always);
        assert_eq!(heads, Some(vec![GNodeId::new(7)]));
        host.limit = 30;
        let (heads, _) = heads_of(&host, LabelFilter::Always);
        assert_eq!(heads, None);
    }

    #[test]
    fn a_seed_out_of_order_or_out_of_range_is_not_used() {
        for wrong in [vec![3, 3], vec![7, 3], vec![3, 10]] {
            let mut host = seeded_host(usize::MAX, true);
            host.seeds[0].2 = wrong.into_iter().map(GNodeId::new).collect();
            let (heads, _) = heads_of(&host, LabelFilter::Always);
            assert_eq!(heads, Some(vec![GNodeId::new(3), GNodeId::new(7)]));
        }
    }

    #[test]
    fn a_failed_host_stops_the_match_with_no_error_of_its_own() {
        // The WHERE fails the host on node 3, as a STRICT error in a host would.
        let mut host = TestHost::new(usize::MAX);
        host.declared = 1;
        let failed = Rc::clone(&host.failed);
        host.add(Box::new(move |singles, _| {
            if matches!(singles, [(_, GElemRef::Node(n))] if n.index() == 3) {
                failed.set(true);
            }
            true
        }));
        let mut g = GraphBuilder::new();
        for i in 0..10 {
            g = g.node(format!("n{i}"), ["A"], None);
        }
        let engine = SimpleGraphEngine::new(Rc::new(g.build().expect("graph")), &host);
        let spec = NodeMatch {
            binder: engine.convert_binder(&BindSpec("a".to_string())),
            spec: NodeFilter {
                label: LabelFilter::Always,
                filter: ValueFilter::Filter(Box::new([FilterId(0)])),
            },
        };
        assert!(engine.heads(&spec).is_err());
        assert!(engine.stopped_by_host());
        assert_eq!(engine.stop_error(), None);
        // Nodes 0 to 3 were tested, with their WHERE; node 3's head was not kept.
        assert_eq!(engine.stats.nodes_tested.get(), 4);
        assert_eq!(engine.stats.work.get(), 4 + 4 + 3);
    }

    /// An engine over a topology matches as one over the graph value, with the same work, and
    /// reads no payload.
    #[test]
    fn an_engine_over_a_topology_matches_as_one_over_the_graph() {
        use crate::evaluator::GraphEvaluator;
        use crate::plan::{PathMode, PathPatternMatch, TripleFilter, TripleStepMatch};
        use partiql_value::EdgeDirection;
        let g = Rc::new(
            GraphBuilder::new()
                .node("a", ["A"], Some(Value::from(1)))
                .node("b", ["A"], None)
                .edge(
                    "e",
                    "a",
                    "b",
                    ["E"],
                    Some(Value::from(2)),
                    EdgeDirection::Directed,
                )
                .build()
                .expect("graph"),
        );
        let host = TestHost::new(usize::MAX);
        let node = || NodeFilter {
            label: LabelFilter::Always,
            filter: ValueFilter::Always,
        };
        let step = PathPatternMatch::Match(TripleStepMatch {
            binders: (
                BindSpec("x".to_string()),
                BindSpec("e".to_string()),
                BindSpec("y".to_string()),
            ),
            spec: TripleStepFilter {
                dir: DirectionFilter::R,
                triple: TripleFilter {
                    lhs: node(),
                    e: EdgeFilter {
                        label: LabelFilter::Named("E".to_string()),
                        filter: ValueFilter::Always,
                    },
                    rhs: node(),
                },
            },
            filter: ValueFilter::Always,
            path_mode: PathMode::Walk,
        });
        let rows = |engine: SimpleGraphEngine<'_, TestHost>| {
            let evaluator = GraphEvaluator::new(engine);
            let mut rows = vec![];
            evaluator.eval_rows(&step, |named, _, _| {
                let row: Vec<(String, GElemRef)> = named
                    .iter()
                    .map(|(n, e)| (n.to_string(), GElemRef::from(e)))
                    .collect();
                rows.push(row);
                Value::Null
            });
            (rows, evaluator.engine().stats.work.get())
        };
        let topology = SimpleGraphEngine::over_topology(Arc::clone(g.topology()), &host);
        assert_eq!(topology.node(&GNodeId::new(0)), None);
        assert_eq!(topology.edge(&GEdgeId::new(0)), None);
        let (over_topology, work) = rows(topology);
        assert_eq!(over_topology.len(), 1);
        assert_eq!(
            (over_topology, work),
            rows(SimpleGraphEngine::new(g, &host))
        );
    }

    #[test]
    fn a_pattern_too_large_to_join_is_reported() {
        let graph = Rc::new(GraphBuilder::new().build().expect("graph"));
        let host = TestHost::new(usize::MAX);
        let engine = SimpleGraphEngine::new(graph, &host);
        assert!(engine.stop_error().is_none());
        engine.set_pattern(1, 3);
        let _ = engine.too_large();
        assert_eq!(
            engine.stop_error().map(|e| e.to_string()).as_deref(),
            Some("path pattern 2 of 3 has more than 4294967295 matches, more than a graph pattern join can hold")
        );
    }
}

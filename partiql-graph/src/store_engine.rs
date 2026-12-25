use crate::engine::{
    GraphEngine, GraphExpand, GraphFilter, Stop, EDGE_LOOKUP_COST, GROUP_COUNT_COST,
    STEP_COUNT_COST, STEP_READ_COST, TWO_STEP_COUNT_COST,
};
use crate::error::GraphError;
use crate::host::GraphHost;
use crate::kernel::Operable;
use crate::plan::{
    label_filter_matches, BindSpec, DirectionFilter, EdgeFilter, FilterId, GraphPlanConvert,
    LabelFilter, NodeFilter, NodeMatch, TripleFilter, TripleStepFilter, TripleStepMatch,
    ValueFilter,
};
use crate::result::{GraphElement, PathPatternNodes, Triple};
use crate::stats::{product_exceeds, MatchStats, StopReason};
use crate::store_types::StoreTypes;
use crate::string_graph::StringGraphTypes;
use crate::work::GraphWork;
use indexmap::IndexSet;
use lasso::Rodeo;
use partiql_graph_store::{
    Adjacent, EdgeDirection, EdgeShape, Elem, ElemKey, ElemKind, GraphStore, StoreElem, StoreError,
    StoreKey,
};
use partiql_value::BindingsName;
use rustc_hash::FxBuildHasher;
use smallvec::SmallVec;
use std::cell::{Cell, RefCell};
use std::fmt::{Debug, Formatter};
use std::ops::ControlFlow;

/// [`GraphEngine`] for any [`GraphStore`], run by the engine `H`.
pub struct StoreEngine<'o, S: GraphStore, H: GraphHost> {
    /// The graph.
    store: &'o S,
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

impl<S: GraphStore, H: GraphHost> Debug for StoreEngine<'_, S, H> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreEngine")
            .field("nodes", &self.store.node_count())
            .field("stats", &self.stats)
            .field("limit", &self.limit)
            .field("stopped", &self.stopped)
            .finish_non_exhaustive()
    }
}

impl<'o, S: GraphStore, H: GraphHost> StoreEngine<'o, S, H> {
    /// An engine over `store` that `host` runs. It spends the query's [`GraphHost::graph_work`]
    /// when there is one, under its limit, and otherwise counts its own work against
    /// [`GraphHost::max_graph_bindings`]. It reads no property: the host does, for the WHERE
    /// clauses and the rows.
    pub fn new(store: &'o S, host: &'o H) -> Self {
        let shared = host.graph_work();
        Self {
            store,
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

    fn node_count(&self) -> usize {
        usize::try_from(self.store.node_count()).unwrap_or(usize::MAX)
    }

    /// The work of one answer of [`GraphStore::degree`]. Where the store reads each edge to count
    /// it, that is the work of listing them. It is charged after the read, so a match reads at
    /// most one node's edges past its budget.
    fn degree_cost(&self, degree: &Result<u64, StoreError>) -> usize {
        match degree {
            Ok(steps) if self.store.degree_reads_edges() => usize::try_from(*steps)
                .unwrap_or(usize::MAX)
                .saturating_mul(STEP_READ_COST)
                .max(STEP_COUNT_COST),
            _ => STEP_COUNT_COST,
        }
    }

    /// Stops the match because the store failed.
    fn store_failed(&self, error: StoreError) -> Stop {
        let (pattern, patterns) = self.pattern.get();
        self.stop(StopReason::Store {
            error,
            pattern,
            patterns,
        })
    }

    /// `answer`, or `T::default()` when the store failed. The match has then stopped, which the
    /// next charge and [`Self::stop_error`] find, so a test that only gives a truth value can
    /// go on.
    #[inline]
    fn answer<T: Default>(&self, answer: Result<T, StoreError>) -> T {
        answer.unwrap_or_else(|error| {
            self.store_failed(error);
            T::default()
        })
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
            StopReason::Store {
                error: StoreError::Contract(rule),
                pattern,
                patterns,
            } => GraphError::StoreContract {
                pattern: pattern + 1,
                patterns,
                rule,
            },
            StopReason::Store {
                pattern, patterns, ..
            } => GraphError::StoreFailed {
                pattern: pattern + 1,
                patterns,
            },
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
        bound: impl IntoIterator<Item = (&'n str, ElemKey)>,
    ) -> bool {
        if self.charge(self.where_units()).is_err() {
            return false;
        }
        let singles: SmallVec<[(&str, ElemKey); 4]> = bound.into_iter().collect();
        self.host.filter(exprs, &singles, &[])
    }
}

impl<S: GraphStore, H: GraphHost> GraphEngine<StoreTypes<S>> for StoreEngine<'_, S, H> {
    fn binder_name(&self, binder: &BindSpec<StoreTypes<S>>) -> String {
        self.binder.borrow().resolve(&binder.0).to_string()
    }
}

impl<S: GraphStore, H: GraphHost> GraphPlanConvert<StringGraphTypes, StoreTypes<S>>
    for StoreEngine<'_, S, H>
{
    fn convert_label_filter(
        &self,
        label: &LabelFilter<StringGraphTypes>,
        kind: ElemKind,
    ) -> LabelFilter<StoreTypes<S>> {
        match label {
            LabelFilter::Always => LabelFilter::Always,
            LabelFilter::Never => LabelFilter::Never,
            LabelFilter::AnyLabel => LabelFilter::AnyLabel,
            LabelFilter::Named(l) => {
                if let Some(l) = self.answer(self.store.label(l, kind)) {
                    // If the label exists in the graph, filter by it
                    LabelFilter::Named(l)
                } else {
                    // If the label doesn't exist in the graph, it can never match
                    LabelFilter::Never
                }
            }
            LabelFilter::Negated(inner) => {
                LabelFilter::Negated(Box::new(self.convert_label_filter(inner, kind)))
            }
            LabelFilter::Conjunction(inner) => {
                let inner = inner.iter().map(|l| self.convert_label_filter(l, kind));
                LabelFilter::Conjunction(inner.collect())
            }
            LabelFilter::Disjunction(inner) => {
                let inner = inner.iter().map(|l| self.convert_label_filter(l, kind));
                LabelFilter::Disjunction(inner.collect())
            }
        }
    }

    fn convert_binder(&self, binder: &BindSpec<StringGraphTypes>) -> BindSpec<StoreTypes<S>> {
        BindSpec(self.binder.borrow_mut().get_or_intern(&binder.0))
    }
}

/// The adjacency slots that a step in direction `dir` reads: incoming, undirected, outgoing.
fn slots(dir: &DirectionFilter) -> (bool, bool, bool) {
    match dir {
        DirectionFilter::L => (true, false, false),
        DirectionFilter::U => (false, true, false),
        DirectionFilter::R => (false, false, true),
        DirectionFilter::LU => (true, true, false),
        DirectionFilter::UR => (false, true, true),
        DirectionFilter::LR => (true, false, true),
        DirectionFilter::LUR => (true, true, true),
    }
}

/// The number of steps in direction `dir` that [`GraphExpand::expand`] gives an edge, over all
/// the nodes it can start from. A self-loop has one node to start from, and is one step there
/// even where `dir` goes both ways.
fn steps_per_edge(dir: &DirectionFilter, shape: EdgeShape) -> u64 {
    let (in_, undirected, out) = slots(dir);
    let steps = match shape.direction {
        EdgeDirection::Directed => u64::from(in_) + u64::from(out),
        EdgeDirection::Undirected => 2 * u64::from(undirected),
    };
    if shape.self_loop {
        steps.min(1)
    } else {
        steps
    }
}

/// The label whose edges `step` reads, when its edge has a named one. `None` reads every edge.
fn edge_label<S: GraphStore>(step: &TripleStepMatch<StoreTypes<S>>) -> Option<S::Label> {
    match &step.spec.triple.e.label {
        LabelFilter::Named(label) => Some(*label),
        _ => None,
    }
}

/// Whether [`GraphExpand::expand`] evaluates no WHERE for `step` but its right-hand node's:
/// none on its edge or the triple.
fn no_where_but_node<S: GraphStore>(step: &TripleStepMatch<StoreTypes<S>>) -> bool {
    let TripleStepMatch {
        spec: TripleStepFilter { triple, .. },
        filter,
        ..
    } = step;
    [filter, &triple.e.filter]
        .into_iter()
        .all(|f| matches!(f, ValueFilter::Always))
}

impl<S: GraphStore, H: GraphHost> GraphExpand<StoreTypes<S>> for StoreEngine<'_, S, H> {
    fn heads(&self, spec: &NodeMatch<StoreTypes<S>>) -> Result<Vec<S::Node>, Stop> {
        let NodeMatch { binder, spec } = spec;
        if let Some(heads) = self.seeded_heads(binder, spec) {
            return heads;
        }
        if let Some(heads) = self.proven_heads(binder, spec) {
            return heads;
        }
        let mut found = Heads::default();
        // The nodes of one label come from the store's list of them, when it keeps one. They
        // have the label, so only the WHERE is left to test.
        if let LabelFilter::Named(label) = spec.label {
            let unlabeled = NodeFilter {
                label: LabelFilter::Always,
                filter: spec.filter.clone(),
            };
            let read = self.store.for_each_labeled_node(label, |node| {
                self.visit_head(binder, &unlabeled, node, &mut found)
            });
            if let Some(read) = read {
                return self.finish_heads(binder, &unlabeled, read, found);
            }
        }
        let read = self
            .store
            .for_each_node(|node| self.visit_head(binder, spec, node, &mut found));
        self.finish_heads(binder, spec, read, found)
    }

    fn expand(
        &self,
        from: &S::Node,
        step: &TripleStepMatch<StoreTypes<S>>,
    ) -> Result<Vec<(S::Edge, S::Node)>, Stop> {
        let mut steps = vec![];
        self.expand_into(from, step, &mut steps)?;
        Ok(steps)
    }

    fn expand_into(
        &self,
        from: &S::Node,
        step: &TripleStepMatch<StoreTypes<S>>,
        steps: &mut Vec<(S::Edge, S::Node)>,
    ) -> Result<(), Stop> {
        let TripleStepMatch {
            binders,
            spec: TripleStepFilter { dir, triple },
            filter,
            ..
        } = step;
        if matches!(triple.e.label, LabelFilter::Never) {
            return Ok(());
        }
        let (in_, undirected, out) = slots(dir);
        let label = edge_label(step);
        let no_where = step.has_no_where();
        for (wanted, adjacent) in [
            (undirected, Adjacent::Undirected),
            (out, Adjacent::Out),
            (in_, Adjacent::In),
        ] {
            if !wanted {
                continue;
            }
            // A directed self-loop is in both `Out` and `In`; yield it once.
            let again = |other: S::Node| adjacent == Adjacent::In && out && other == *from;
            if no_where {
                let first = steps.len();
                self.read_steps(*from, adjacent, label, None, steps)?;
                // The store gives only the edges with `label`.
                let edge_tested = label.is_some() || matches!(triple.e.label, LabelFilter::Always);
                let node_tested = matches!(triple.rhs.label, LabelFilter::Always);
                if edge_tested && node_tested && !(adjacent == Adjacent::In && out) {
                    continue;
                }
                let mut kept = first;
                for at in first..steps.len() {
                    let (edge, other) = steps[at];
                    if !again(other)
                        && (edge_tested || self.label_matches(&triple.e.label, Elem::Edge(edge)))
                        && (node_tested || self.label_matches(&triple.rhs.label, Elem::Node(other)))
                    {
                        steps[kept] = (edge, other);
                        kept += 1;
                    }
                }
                steps.truncate(kept);
                continue;
            }
            let mut test = |edge: S::Edge, other: S::Node| {
                if again(other) {
                    return;
                }
                let candidate = Triple {
                    lhs: *from,
                    e: edge,
                    rhs: other,
                };
                // `has_no_where` lists the WHEREs of these tests; keep the two in step.
                if self.edge_matches(&binders.1, &triple.e, &edge)
                    && self.node_matches(&binders.2, &triple.rhs, &other)
                    && self.triple_value_matches(binders, filter, &candidate)
                {
                    steps.push((edge, other));
                }
            };
            // A test may read the store, which it may do inside the callback only when the
            // store is reentrant.
            let mut waiting = vec![];
            let mut charged = Ok(());
            let read = self
                .store
                .for_each_neighbor(*from, adjacent, label, |edge, other| {
                    MatchStats::add(&self.stats.steps_read, 1);
                    charged = self.charge(STEP_READ_COST);
                    if charged.is_err() {
                        return ControlFlow::Break(());
                    }
                    if S::REENTRANT {
                        test(edge, other);
                    } else {
                        waiting.push((edge, other));
                    }
                    ControlFlow::Continue(())
                });
            charged?;
            read.map_err(|e| self.store_failed(e))?;
            for (edge, other) in waiting {
                test(edge, other);
            }
        }
        Ok(())
    }

    fn expand_to(
        &self,
        from: &S::Node,
        step: &TripleStepMatch<StoreTypes<S>>,
        to: &S::Node,
        ordered: bool,
        steps: &mut Vec<(S::Edge, S::Node)>,
    ) -> Result<(), Stop> {
        let TripleFilter { e, rhs, .. } = &step.spec.triple;
        let first = steps.len();
        // One direction, so `expand` skips no directed self-loop. A step from `from` to `to` is
        // listed at `to` in the opposite slot, once, with `from` at its other end.
        let slots = match step.spec.dir {
            DirectionFilter::R => Some((Adjacent::Out, Adjacent::In)),
            DirectionFilter::L => Some((Adjacent::In, Adjacent::Out)),
            DirectionFilter::U => Some((Adjacent::Undirected, Adjacent::Undirected)),
            _ => None,
        };
        let slots = slots.filter(|_| {
            step.has_no_where() && matches!(e.label, LabelFilter::Always | LabelFilter::Named(_))
        });
        let Some((here, there)) = slots else {
            self.expand_into(from, step, steps)?;
            let mut found = steps.split_off(first);
            found.retain(|(_, node)| node == to);
            steps.append(&mut found);
            return Ok(());
        };
        let label = edge_label(step);
        // The number of steps at each end, where the store keeps it. A store that fails here
        // fails again when its edges are read, which reports it.
        let number = |node, adjacent| match self.store.degree(node, adjacent, label) {
            Some(Ok(steps)) if !self.store.degree_reads_edges() => usize::try_from(steps).ok(),
            _ => None,
        };
        let back = || {
            let near = number(*from, here)?;
            // With at most one step here, the other end cannot cost less.
            let far = (near > STEP_COUNT_COST).then(|| number(*to, there))??;
            let cost = far.checked_add(STEP_COUNT_COST)?;
            (cost < near).then_some((near, cost))
        };
        match back() {
            Some((near, cost)) => {
                self.charge(STEP_COUNT_COST)?;
                self.read_steps(*to, there, label, Some(*from), steps)?;
                if ordered && steps.len() - first > 1 {
                    // Several edges between the two nodes: the steps at `from` give their order.
                    // With this charge, the cost is that of reading only those.
                    self.charge(near - cost)?;
                    steps.truncate(first);
                    let read = self
                        .store
                        .for_each_neighbor(*from, here, label, |edge, other| {
                            if other == *to {
                                steps.push((edge, other));
                            }
                            ControlFlow::Continue(())
                        });
                    read.map_err(|e| self.store_failed(e))?;
                }
            }
            None => self.read_steps(*from, here, label, Some(*to), steps)?,
        }
        for step in &mut steps[first..] {
            step.1 = *to;
        }
        if steps.len() > first
            && !matches!(rhs.label, LabelFilter::Always)
            && !self.label_matches(&rhs.label, Elem::Node(*to))
        {
            steps.truncate(first);
        }
        Ok(())
    }

    fn steps_to_read(
        &self,
        from: &S::Node,
        step: &TripleStepMatch<StoreTypes<S>>,
    ) -> Option<Result<usize, Stop>> {
        // The slots and the label `expand` reads.
        let label = match &step.spec.triple.e.label {
            LabelFilter::Never => return Some(Ok(0)),
            LabelFilter::Named(label) => Some(*label),
            _ => None,
        };
        let (in_, undirected, out) = slots(&step.spec.dir);
        let mut steps = 0usize;
        for (wanted, adjacent) in [
            (undirected, Adjacent::Undirected),
            (out, Adjacent::Out),
            (in_, Adjacent::In),
        ] {
            if !wanted {
                continue;
            }
            let degree = self.store.degree(*from, adjacent, label)?;
            if let Err(stop) = self.charge(self.degree_cost(&degree)) {
                return Some(Err(stop));
            }
            match degree {
                Ok(degree) => {
                    steps = steps.saturating_add(usize::try_from(degree).unwrap_or(usize::MAX));
                }
                Err(e) => return Some(Err(self.store_failed(e))),
            }
        }
        Some(Ok(steps))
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

    fn check_node(&self, spec: &NodeMatch<StoreTypes<S>>, node: &S::Node) -> Result<bool, Stop> {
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

    fn count_nodes(&self, spec: &NodeMatch<StoreTypes<S>>) -> Option<Result<usize, Stop>> {
        let NodeFilter { label, filter } = &spec.spec;
        if !matches!(filter, ValueFilter::Always) {
            return None;
        }
        let mut groups = GroupCount::new(self, label);
        let read = self
            .store
            .count_nodes_by_labels(|labels, count| groups.add(labels, count))?;
        Some(groups.total(read))
    }

    fn count_edges(
        &self,
        head: &NodeMatch<StoreTypes<S>>,
        step: &TripleStepMatch<StoreTypes<S>>,
    ) -> Option<Result<usize, Stop>> {
        let TripleStepFilter { dir, triple } = &step.spec;
        // As in `count_two_steps`, the left-hand node is tested only as the head.
        if !matches!(head.spec.label, LabelFilter::Always)
            || !matches!(head.spec.filter, ValueFilter::Always)
            || !step.has_no_where()
            || !matches!(triple.rhs.label, LabelFilter::Always)
        {
            return None;
        }
        let mut groups = GroupCount::new(self, &triple.e.label);
        let read = self.store.count_edges_by_labels(|labels, shape, count| {
            groups.add(labels, count.saturating_mul(steps_per_edge(dir, shape)))
        })?;
        Some(groups.total(read))
    }

    fn count_steps(
        &self,
        from: &S::Node,
        step: &TripleStepMatch<StoreTypes<S>>,
    ) -> Option<Result<usize, Stop>> {
        // With no edge to take off, the count charges what reading one degree costs.
        self.count_steps_except(from, step, &[])
    }

    fn count_two_steps(
        &self,
        head: &NodeMatch<StoreTypes<S>>,
        first: &TripleStepMatch<StoreTypes<S>>,
        second: &TripleStepMatch<StoreTypes<S>>,
    ) -> Option<Result<usize, Stop>> {
        // `second.spec.triple.lhs` is never read: a series tests each step's left-hand node
        // only for its first step, as the head, and later steps start from a node the step
        // before has already tested through its right-hand node (see `expand`). So the middle
        // node's tests are all on `first.spec.triple.rhs`.
        if !matches!(head.spec.label, LabelFilter::Always)
            || !matches!(head.spec.filter, ValueFilter::Always)
            || !no_where_but_node(first)
            || !second.has_no_where()
            || !matches!(second.spec.triple.rhs.label, LabelFilter::Always)
        {
            return None;
        }
        // The count reads the store at each node of a scan, and a scan that collects its nodes
        // first would hold them all before anything is charged. It charges at the end, so it
        // would also read every edge first where a degree does.
        if !S::REENTRANT || self.store.degree_reads_edges() {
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
        let label = |step: &TripleStepMatch<StoreTypes<S>>| match &step.spec.triple.e.label {
            LabelFilter::Named(label) => Some(*label),
            _ => None,
        };
        let (into_label, onward_label) = (label(first), label(second));
        let middle = &first.spec.triple.rhs;
        let resolver = self.binder.borrow();
        let variable = resolver.resolve(&first.binders.2 .0);
        let mut total: Option<usize> = Some(0);
        // The middle nodes whose WHERE is evaluated: those matching would test, the ones its
        // label admits that some step reaches.
        let mut tested: usize = 0;
        // `None` leaves the count to matching: the store counts no steps, or the host does not
        // answer the WHERE for a node.
        let mut count = |m: S::Node| -> Option<Result<(), StoreError>> {
            // A label test evaluates nothing and charges nothing.
            if !self.label_matches(&middle.label, Elem::Node(m)) {
                return Some(Ok(()));
            }
            let reached = match self.store.degree(m, into, into_label)? {
                Ok(0) => return Some(Ok(())),
                Ok(reached) => usize::try_from(reached).ok(),
                Err(e) => return Some(Err(e)),
            };
            if let ValueFilter::Filter(exprs) = &middle.filter {
                tested += 1;
                // A WHERE the host cannot answer once per node is matched path by path, so that
                // it records its errors where matching records them. Nothing is charged yet. The
                // answers so far stay in the host's table, and the matching that follows reads
                // and charges them as it tests each node. The WHERE is answered before any
                // charge on purpose: a budget error first would drop the errors matching records
                // before it reaches that point.
                if !self.host.node_where(variable, exprs, m.to_u64())? {
                    return Some(Ok(()));
                }
            }
            let from = match self.store.degree(m, onward, onward_label)? {
                Ok(from) => usize::try_from(from).ok(),
                Err(e) => return Some(Err(e)),
            };
            total = total.and_then(|sum| sum.checked_add(reached?.checked_mul(from?)?));
            Some(Ok(()))
        };
        let mut outcome = Some(Ok(()));
        let read = self.store.for_each_node(|m| {
            outcome = count(m);
            match outcome {
                Some(Ok(())) => ControlFlow::Continue(()),
                _ => ControlFlow::Break(()),
            }
        });
        if let Err(e) = outcome?.and(read) {
            return Some(Err(self.store_failed(e)));
        }
        drop(resolver);
        // One unit per node, one per step count read, and one WHERE per middle node tested:
        // the work done, not the work of the paths counted. This charge is not matching's, so
        // there is no unit of matching to stop at. It is made in one go, after the WHERE has
        // been answered for every node without recording anything, and a budget it does not
        // fit stops the count with the budget error.
        let nodes = self.node_count();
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
        from: &S::Node,
        step: &TripleStepMatch<StoreTypes<S>>,
        except: &[S::Edge],
    ) -> Option<Result<usize, Stop>> {
        let TripleStepMatch {
            spec: TripleStepFilter { dir, triple },
            ..
        } = step;
        if !step.has_no_where() || !matches!(triple.rhs.label, LabelFilter::Always) {
            return None;
        }
        // One direction, so `expand` skips no directed self-loop.
        let adjacent = match dir {
            DirectionFilter::R => Adjacent::Out,
            DirectionFilter::L => Adjacent::In,
            DirectionFilter::U => Adjacent::Undirected,
            _ => return None,
        };
        let label = match &triple.e.label {
            // `expand` reads nothing for a label the graph does not have.
            LabelFilter::Never => return Some(Ok(0)),
            LabelFilter::Always => None,
            LabelFilter::Named(label) => Some(*label),
            _ => return None,
        };
        let steps = self.store.degree(*from, adjacent, label)?;
        let units = except
            .len()
            .saturating_mul(EDGE_LOOKUP_COST)
            .saturating_add(self.degree_cost(&steps));
        if let Err(stop) = self.charge(units) {
            return Some(Err(stop));
        }
        // `expand` gives each edge at most once, and `except` holds distinct edges, so each one
        // that is a step here is one step fewer.
        let is_step = |edge: S::Edge| {
            let ends = self.store.ends(edge)?;
            let here = match adjacent {
                Adjacent::Out => ends.direction == EdgeDirection::Directed && ends.from == *from,
                Adjacent::In => ends.direction == EdgeDirection::Directed && ends.to == *from,
                Adjacent::Undirected => {
                    ends.direction == EdgeDirection::Undirected
                        && (ends.from == *from || ends.to == *from)
                }
            };
            Ok(here
                && match label {
                    Some(label) => self.store.has_label(Elem::Edge(edge), label)?,
                    None => true,
                })
        };
        let count = || {
            let mut steps = steps?;
            for edge in except {
                if is_step(*edge)? {
                    steps = steps.saturating_sub(1);
                }
            }
            Ok(steps)
        };
        Some(match count() {
            Ok(steps) => usize::try_from(steps).map_err(|_| self.too_large()),
            Err(e) => Err(self.store_failed(e)),
        })
    }
}

/// The sum of the counts of the groups of elements whose labels pass a filter, and the charge
/// for reading the groups.
struct GroupCount<'e, 'o, S: GraphStore, H: GraphHost> {
    engine: &'e StoreEngine<'o, S, H>,
    label: &'e LabelFilter<StoreTypes<S>>,
    /// It saturates, and a count that large is more rows than a match may give.
    total: u64,
    charged: Result<(), Stop>,
}

impl<'e, 'o, S: GraphStore, H: GraphHost> GroupCount<'e, 'o, S, H> {
    fn new(engine: &'e StoreEngine<'o, S, H>, label: &'e LabelFilter<StoreTypes<S>>) -> Self {
        Self {
            engine,
            label,
            total: 0,
            charged: Ok(()),
        }
    }

    /// Reads a group with `labels` that gives `count` matches. It does not call the store, so a
    /// store that is not reentrant may call it.
    fn add(&mut self, labels: &[S::Label], count: u64) -> ControlFlow<()> {
        self.charged = self.engine.charge(GROUP_COUNT_COST);
        if self.charged.is_err() {
            return ControlFlow::Break(());
        }
        if label_filter_matches(self.label, !labels.is_empty(), &|l| labels.contains(l)) {
            self.total = self.total.saturating_add(count);
        }
        ControlFlow::Continue(())
    }

    fn total(self, read: Result<(), StoreError>) -> Result<usize, Stop> {
        self.charged?;
        read.map_err(|e| self.engine.store_failed(e))?;
        usize::try_from(self.total).map_err(|_| self.engine.too_large())
    }
}

type FxIndexSet<T> = IndexSet<T, FxBuildHasher>;

impl<S: GraphStore, H: GraphHost> GraphFilter<StoreTypes<S>> for StoreEngine<'_, S, H> {
    #[inline]
    fn property(
        &self,
        element: &GraphElement<'_, StoreTypes<S>>,
        key: &BindingsName<'_>,
    ) -> Option<Operable<'_>> {
        self.host.property(element.into(), key)
    }

    fn charge_where(&self, paths: usize) -> Result<(), Stop> {
        match paths {
            0 => Ok(()),
            _ => self.charge(paths.saturating_mul(self.where_units())),
        }
    }

    fn filter_path_nodes(
        &self,
        binders: &[BindSpec<StoreTypes<S>>],
        spec: &ValueFilter,
        mut bindings: FxIndexSet<PathPatternNodes<StoreTypes<S>>>,
    ) -> FxIndexSet<PathPatternNodes<StoreTypes<S>>> {
        match spec {
            ValueFilter::Always => (),
            ValueFilter::Compare(..) | ValueFilter::Filter(_) => {
                let exprs = spec.exprs();
                let resolver = self.binder.borrow();
                let names: Vec<&str> = binders.iter().map(|b| resolver.resolve(&b.0)).collect();
                bindings.retain(|path_nodes| {
                    let elements = path_nodes.iter().map(|elt| match elt {
                        GraphElement::Node(node_id) => ElemKey::Node(node_id.to_u64()),
                        GraphElement::Edge(edge_id) => ElemKey::Edge(edge_id.to_u64()),
                    });
                    self.filter_matches(exprs, names.iter().copied().zip(elements))
                });
            }
        }
        bindings
    }

    fn filter_bound<'e>(
        &self,
        singles: &[(&BindSpec<StoreTypes<S>>, GraphElement<'e, StoreTypes<S>>)],
        groups: &[(
            &BindSpec<StoreTypes<S>>,
            Vec<GraphElement<'e, StoreTypes<S>>>,
        )],
        spec: &ValueFilter,
    ) -> bool
    where
        StoreTypes<S>: 'e,
    {
        let exprs = spec.exprs();
        if exprs.is_empty() {
            return true;
        }
        // Evaluating a WHERE binds every declared variable, so it costs one unit for each, and
        // each element of a group's list one more.
        let entries = groups
            .iter()
            .fold(self.declared.max(1), |n, (_, e)| n.saturating_add(e.len()));
        if self.charge(entries).is_err() {
            return false;
        }
        let resolver = self.binder.borrow();
        let lists: Vec<Vec<ElemKey>> = groups
            .iter()
            .map(|(_, elements)| elements.iter().map(ElemKey::from).collect())
            .collect();
        let singles: SmallVec<[(&str, ElemKey); 4]> = singles
            .iter()
            .map(|(binder, element)| (resolver.resolve(&binder.0), ElemKey::from(element)))
            .collect();
        let groups: SmallVec<[(&str, &[ElemKey]); 2]> = groups
            .iter()
            .zip(&lists)
            .map(|((binder, _), list)| (resolver.resolve(&binder.0), list.as_slice()))
            .collect();
        self.host.filter(exprs, &singles, &groups)
    }
}

/// The binders of a step: its left node, its edge and its right node.
type TripleBinders<S> = (
    BindSpec<StoreTypes<S>>,
    BindSpec<StoreTypes<S>>,
    BindSpec<StoreTypes<S>>,
);

impl<S: GraphStore, H: GraphHost> StoreEngine<'_, S, H> {
    #[inline]
    fn triple_value_matches(
        &self,
        binders: &TripleBinders<S>,
        spec: &ValueFilter,
        triple: &Triple<StoreTypes<S>>,
    ) -> bool {
        match spec {
            ValueFilter::Always => true,
            ValueFilter::Compare(..) | ValueFilter::Filter(_) => {
                let exprs = spec.exprs();
                let resolver = self.binder.borrow();
                let (bl, be, br) = binders;
                let Triple { lhs, e, rhs } = triple;
                let bound = [
                    (resolver.resolve(&bl.0), ElemKey::Node(lhs.to_u64())),
                    (resolver.resolve(&be.0), ElemKey::Edge(e.to_u64())),
                    (resolver.resolve(&br.0), ElemKey::Node(rhs.to_u64())),
                ];
                self.filter_matches(exprs, bound)
            }
        }
    }

    /// Appends to `steps` the steps at `node` in slot `adjacent` whose edge has `label`, only
    /// those to `to` when given. It charges one unit for each step the store gives, in one
    /// charge, which stops at the unit where charging each of them would.
    #[inline]
    fn read_steps(
        &self,
        node: S::Node,
        adjacent: Adjacent,
        label: Option<S::Label>,
        to: Option<S::Node>,
        steps: &mut Vec<(S::Edge, S::Node)>,
    ) -> Result<(), Stop> {
        let room = match self.limit {
            // A total past `usize::MAX` stays within this limit.
            usize::MAX => usize::MAX,
            limit => limit.saturating_sub(self.used()),
        };
        let mut count = 0usize;
        let read = self
            .store
            .for_each_neighbor(node, adjacent, label, |edge, other| {
                count += 1;
                if to.is_none_or(|to| to == other) {
                    steps.push((edge, other));
                }
                match count > room {
                    true => ControlFlow::Break(()),
                    false => ControlFlow::Continue(()),
                }
            });
        if count > 0 {
            MatchStats::add(&self.stats.steps_read, count);
            self.charge(count.saturating_mul(STEP_READ_COST))?;
        }
        read.map_err(|e| self.store_failed(e))
    }

    #[inline]
    fn label_matches(&self, spec: &LabelFilter<StoreTypes<S>>, elem: StoreElem<S>) -> bool {
        if let LabelFilter::Named(label) = spec {
            return self.answer(self.store.has_label(elem, *label));
        }
        // Only the wildcard asks whether the element has any label.
        let any =
            matches!(spec, LabelFilter::Always) || self.answer(self.store.has_any_label(elem));
        label_filter_matches(spec, any, &|l| self.answer(self.store.has_label(elem, *l)))
    }

    /// Reads `node` as a head: charges for it, and tests it here when the store lets a callback
    /// call it.
    #[inline]
    fn visit_head(
        &self,
        binder: &BindSpec<StoreTypes<S>>,
        spec: &NodeFilter<StoreTypes<S>>,
        node: S::Node,
        found: &mut Heads<S::Node>,
    ) -> ControlFlow<()> {
        MatchStats::add(&self.stats.nodes_tested, 1);
        let mut outcome = self.charge(1);
        if outcome.is_ok() {
            if S::REENTRANT {
                outcome = self.test_head(binder, spec, node, &mut found.heads);
            } else {
                found.waiting.push(node);
            }
        }
        match outcome {
            Ok(()) => ControlFlow::Continue(()),
            Err(Stop) => {
                found.stopped = true;
                ControlFlow::Break(())
            }
        }
    }

    #[inline]
    fn test_head(
        &self,
        binder: &BindSpec<StoreTypes<S>>,
        spec: &NodeFilter<StoreTypes<S>>,
        node: S::Node,
        heads: &mut Vec<S::Node>,
    ) -> Result<(), Stop> {
        if self.node_matches(binder, spec, &node) {
            MatchStats::add(&self.stats.paths, 1);
            self.charge(1)?;
            heads.push(node);
        }
        Ok(())
    }

    /// The heads of a scan that gave each node to [`Self::visit_head`] and returned `read`.
    fn finish_heads(
        &self,
        binder: &BindSpec<StoreTypes<S>>,
        spec: &NodeFilter<StoreTypes<S>>,
        read: Result<(), StoreError>,
        found: Heads<S::Node>,
    ) -> Result<Vec<S::Node>, Stop> {
        let Heads {
            mut heads,
            waiting,
            stopped,
        } = found;
        if stopped {
            return Err(Stop);
        }
        read.map_err(|e| self.store_failed(e))?;
        for node in waiting {
            self.test_head(binder, spec, node, &mut heads)?;
        }
        Ok(heads)
    }

    /// The heads of a scan whose WHERE the host has proven ([`GraphHost::proven_where`]), with the
    /// results, counts and work of the scan in [`GraphExpand::heads`], charged once. `None`, with
    /// nothing done, when the host has no proof or when the work might pass the limit, so that the
    /// scan runs and stops where it always does.
    fn proven_heads(
        &self,
        binder: &BindSpec<StoreTypes<S>>,
        spec: &NodeFilter<StoreTypes<S>>,
    ) -> Option<Result<Vec<S::Node>, Stop>> {
        let ValueFilter::Filter(exprs) = &spec.filter else {
            return None;
        };
        // The scan reads the store inside its callback.
        if !S::REENTRANT {
            return None;
        }
        let resolver = self.binder.borrow();
        let test = self.host.proven_where(resolver.resolve(&binder.0), exprs)?;
        let (read, admitted) = self.scan_size(&spec.label)?;
        let per_where = self.where_units();
        let most = admitted.checked_mul(per_where.checked_add(1)?)?;
        if !self.fits(read.checked_add(most)?) {
            return None;
        }
        let mut heads = vec![];
        let mut broken = false;
        let mut visit = |node: S::Node, admitted: bool| {
            // The proof holds only at the nodes that the label admits.
            if admitted {
                match test(node.to_u64()) {
                    Some(true) => heads.push(node),
                    Some(false) => {}
                    None => {
                        broken = true;
                        return ControlFlow::Break(());
                    }
                }
            }
            ControlFlow::Continue(())
        };
        let listed = match spec.label {
            LabelFilter::Named(label) => self
                .store
                .for_each_labeled_node(label, |node| visit(node, true)),
            _ => None,
        };
        let done = listed.unwrap_or_else(|| {
            self.store.for_each_node(|node| {
                visit(node, self.label_matches(&spec.label, Elem::Node(node)))
            })
        });
        if broken || done.is_err() || self.stopped.get().is_some() {
            return None;
        }
        MatchStats::add(&self.stats.nodes_tested, read);
        MatchStats::add(&self.stats.paths, heads.len());
        Some(
            self.charge(read + admitted * per_where + heads.len())
                .map(|()| heads),
        )
    }

    /// How many nodes the scan of `label` reads, and how many of them the label admits. `None` when
    /// the store has no counts by label, or fails.
    fn scan_size(&self, label: &LabelFilter<StoreTypes<S>>) -> Option<(usize, usize)> {
        if let LabelFilter::Always = label {
            return Some((self.node_count(), self.node_count()));
        }
        let admitted = self.nodes_admitted(label)?;
        let list = match label {
            LabelFilter::Named(l) => self
                .store
                .for_each_labeled_node(*l, |_| ControlFlow::Break(())),
            _ => None,
        };
        let read = match list {
            None => self.node_count(),
            Some(Ok(())) => admitted,
            // The scan reads the list again, and reports the error.
            Some(Err(_)) => return None,
        };
        Some((read, admitted))
    }

    #[inline]
    fn node_matches(
        &self,
        binder: &BindSpec<StoreTypes<S>>,
        spec: &NodeFilter<StoreTypes<S>>,
        node: &S::Node,
    ) -> bool {
        let NodeFilter { label, filter } = spec;
        match (label, filter) {
            (LabelFilter::Never, _) => false,
            (LabelFilter::Always, ValueFilter::Always) => true,
            (LabelFilter::Always, v) => self.node_value_matches(binder, v, node),
            (l, ValueFilter::Always) => self.label_matches(l, Elem::Node(*node)),
            (l, v) => {
                self.label_matches(l, Elem::Node(*node)) && self.node_value_matches(binder, v, node)
            }
        }
    }

    fn node_value_matches(
        &self,
        binder: &BindSpec<StoreTypes<S>>,
        spec: &ValueFilter,
        node: &S::Node,
    ) -> bool {
        match spec {
            ValueFilter::Always => true,
            ValueFilter::Compare(..) | ValueFilter::Filter(_) => {
                let exprs = spec.exprs();
                let resolver = self.binder.borrow();
                let bound = [(resolver.resolve(&binder.0), ElemKey::Node(node.to_u64()))];
                self.filter_matches(exprs, bound)
            }
        }
    }

    #[inline]
    fn edge_matches(
        &self,
        binder: &BindSpec<StoreTypes<S>>,
        spec: &EdgeFilter<StoreTypes<S>>,
        edge: &S::Edge,
    ) -> bool {
        let EdgeFilter { label, filter } = spec;
        match (label, filter) {
            (LabelFilter::Never, _) => false,
            (LabelFilter::Always, ValueFilter::Always) => true,
            (LabelFilter::Always, v) => self.edge_value_matches(binder, v, edge),
            (l, ValueFilter::Always) => self.label_matches(l, Elem::Edge(*edge)),
            (l, v) => {
                self.label_matches(l, Elem::Edge(*edge)) && self.edge_value_matches(binder, v, edge)
            }
        }
    }

    fn edge_value_matches(
        &self,
        binder: &BindSpec<StoreTypes<S>>,
        spec: &ValueFilter,
        edge: &S::Edge,
    ) -> bool {
        match spec {
            ValueFilter::Always => true,
            ValueFilter::Compare(..) | ValueFilter::Filter(_) => {
                let exprs = spec.exprs();
                let resolver = self.binder.borrow();
                let bound = [(resolver.resolve(&binder.0), ElemKey::Edge(edge.to_u64()))];
                self.filter_matches(exprs, bound)
            }
        }
    }

    /// The heads of `spec` from the host's index ([`GraphHost::seed`]), with the results,
    /// errors, counts and work of the scan in [`GraphExpand::heads`]. A label is tested on the
    /// nodes the index gives. `None`, with nothing done, when the head has more than one WHERE,
    /// when the host has no index, when it has a label and the store no counts by label, or when
    /// the work of testing every node might pass the limit, so that the scan runs and stops where
    /// it always does.
    fn seeded_heads(
        &self,
        binder: &BindSpec<StoreTypes<S>>,
        spec: &NodeFilter<StoreTypes<S>>,
    ) -> Option<Result<Vec<S::Node>, Stop>> {
        if let Some(heads) = self.store_heads(binder, spec) {
            return Some(heads);
        }
        let ValueFilter::Filter(exprs) = &spec.filter else {
            return None;
        };
        let ([filter], false) = (exprs.as_ref(), matches!(spec.label, LabelFilter::Never)) else {
            return None;
        };
        // The scan charges one unit per node, one per variable for each WHERE (at least one),
        // and one per node kept, or less when there is a label. Asking for the index only when
        // that fits keeps a small budget from paying for an index build. The scan of one label may
        // cost less than this, and it then runs where the index would have fit too.
        let nodes = self.node_count();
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
        let ordered = found.windows(2).all(|w| w[0] < w[1])
            && found.last().is_none_or(|n| *n < self.store.node_count());
        if !ordered || !self.fits(tested.checked_add(found.len())?) {
            return None;
        }
        // The nodes not found cost what they cost the scan: the test of each node it reads, and the
        // WHERE of each one the label admits. The nodes found have the label, so only the WHERE is
        // left to test.
        // The host has an index only for a graph value, which always counts its nodes by label, so
        // the counts are not asked for before the index.
        let (read, admitted) = self.scan_size(&spec.label)?;
        let mut found = found;
        found.retain(|n| {
            S::Node::from_u64(*n).is_some_and(|n| self.label_matches(&spec.label, Elem::Node(n)))
        });
        MatchStats::add(&self.stats.nodes_tested, read);
        let others = admitted
            .saturating_sub(found.len())
            .saturating_mul(per_where);
        if let Err(stop) = self.charge(read.saturating_add(others)) {
            return Some(Err(stop));
        }
        let mut heads = Vec::with_capacity(found.len());
        for node in found.into_iter().filter_map(S::Node::from_u64) {
            if self.node_value_matches(binder, &spec.filter, &node) {
                MatchStats::add(&self.stats.paths, 1);
                if let Err(stop) = self.charge(1) {
                    return Some(Err(stop));
                }
                heads.push(node);
            }
        }
        Some(Ok(heads))
    }

    /// How many nodes `label` admits, when the store counts its nodes by label. It charges nothing:
    /// its caller charges the scan of those nodes.
    fn nodes_admitted(&self, label: &LabelFilter<StoreTypes<S>>) -> Option<usize> {
        let mut admitted = 0u64;
        let read = self.store.count_nodes_by_labels(|labels, count| {
            if label_filter_matches(label, !labels.is_empty(), &|l| labels.contains(l)) {
                admitted = admitted.saturating_add(count);
            }
            ControlFlow::Continue(())
        })?;
        read.ok()?;
        usize::try_from(admitted).ok()
    }

    /// The heads of `spec` from an index of the store ([`GraphHost::store_seed`]). `None`, with
    /// nothing done, when there is no such index. It charges for the nodes the index gives, not
    /// for the graph's: the scan it replaces may be far past any budget.
    fn store_heads(
        &self,
        binder: &BindSpec<StoreTypes<S>>,
        spec: &NodeFilter<StoreTypes<S>>,
    ) -> Option<Result<Vec<S::Node>, Stop>> {
        let ValueFilter::Filter(exprs) = &spec.filter else {
            return None;
        };
        let ([filter], false) = (exprs.as_ref(), matches!(spec.label, LabelFilter::Never)) else {
            return None;
        };
        let mut found = Heads::default();
        let mut last = None;
        let mut broken = false;
        let read = {
            let resolver = self.binder.borrow();
            let variable = resolver.resolve(&binder.0);
            self.host.store_seed(variable, *filter, &mut |raw| {
                let node = match S::Node::from_u64(raw) {
                    Some(node) if last.is_none_or(|last| last < raw) => node,
                    _ => {
                        broken = true;
                        return ControlFlow::Break(());
                    }
                };
                last = Some(raw);
                self.visit_head(binder, spec, node, &mut found)
            })?
        };
        let read = match broken {
            true => Err(StoreError::Contract("a seed list was not in node order")),
            false => read,
        };
        Some(self.finish_heads(binder, spec, read, found))
    }
}

/// The heads a scan has found, and the nodes it has read but not tested.
struct Heads<N> {
    heads: Vec<N>,
    waiting: Vec<N>,
    stopped: bool,
}

impl<N> Default for Heads<N> {
    fn default() -> Self {
        Heads {
            heads: vec![],
            waiting: vec![],
            stopped: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::simple_graph::engine::SimpleGraphEngine;
    use crate::test_host::TestHost;
    use partiql_value::{GNodeId, GraphBuilder};
    use std::rc::Rc;

    /// Ten nodes, and a WHERE true for nodes 3 and 7.
    fn seeded_host(limit: usize, seeded: bool) -> TestHost {
        let mut host = TestHost::new(limit);
        host.declared = 2;
        let filter = host.add(Box::new(|singles, _| {
            matches!(singles, [(_, ElemKey::Node(3 | 7))])
        }));
        if seeded {
            host.seeds = vec![("a".to_string(), filter, vec![3, 7])];
        }
        host
    }

    /// The heads and counts of `(a:label WHERE ...)` over ten nodes labeled B, nothing, A and B, or A,
    /// in turn. The WHERE is true for two nodes with label A.
    fn heads_of(
        host: &TestHost,
        label: LabelFilter<StringGraphTypes>,
    ) -> (Option<Vec<GNodeId>>, MatchStats) {
        let mut g = GraphBuilder::new();
        for i in 0..10 {
            let labels: &[&str] = [&["B"][..], &[], &["A", "B"], &["A"]][i % 4];
            g = g.node(format!("n{i}"), labels.iter().copied(), None);
        }
        let g = g.build().expect("graph");
        let engine = SimpleGraphEngine::new(g.topology(), host);
        let spec = NodeMatch {
            binder: engine.convert_binder(&BindSpec("a".to_string())),
            spec: NodeFilter {
                label: engine.convert_label_filter(&label, ElemKind::Node),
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
    fn a_proven_where_gives_the_scan_at_every_limit() {
        let named = |l: &str| LabelFilter::Named(l.to_string());
        let counts = |s: &MatchStats| [s.work.get(), s.nodes_tested.get(), s.paths.get()];
        // Each label with how many of the ten nodes it admits.
        let labels = [
            (LabelFilter::Always, 10),
            (named("A"), 4),
            (named("None"), 0),
            (LabelFilter::Never, 0),
            (LabelFilter::AnyLabel, 7),
            (LabelFilter::Negated(Box::new(named("A"))), 6),
        ];
        // The most a scan here costs is 10 tests, 10 WHEREs of 2 units and 2 kept nodes: 32 units.
        for limit in (0..=33).chain([usize::MAX]) {
            for (label, admitted) in &labels {
                // Node 6 has label A. A proof that it breaks is given up, and the scan runs.
                for broken_at in [None, Some(6)] {
                    let scanned = heads_of(&seeded_host(limit, false), label.clone());
                    let mut host = seeded_host(limit, false);
                    host.proven = true;
                    host.broken_at = broken_at;
                    let proven = heads_of(&host, label.clone());
                    let what = format!("{label:?}, limit {limit}, broken at {broken_at:?}");
                    assert_eq!(proven.0, scanned.0, "{what}");
                    assert_eq!(counts(&proven.1), counts(&scanned.1), "{what}");
                    if limit == usize::MAX && broken_at.is_none() {
                        assert_eq!(host.proven_tests.get(), *admitted, "{what}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_seeded_head_is_the_scan_at_every_limit() {
        // The scan costs 10 tests, 10 WHEREs of 2 units and 2 kept nodes: 32 units.
        let (heads, stats) = heads_of(&seeded_host(usize::MAX, false), LabelFilter::Always);
        assert_eq!(heads, Some(vec![GNodeId::new(3), GNodeId::new(7)]));
        assert_eq!(stats.work.get(), 32);
        for limit in (0..=33).chain([usize::MAX]) {
            let named = LabelFilter::Named("A".to_string());
            for label in [
                LabelFilter::Always,
                named.clone(),
                LabelFilter::AnyLabel,
                LabelFilter::Negated(Box::new(named)),
            ] {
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
        host.seeds[0].2 = vec![7];
        let named = LabelFilter::Named("A".to_string());
        for label in [LabelFilter::Always, named.clone(), LabelFilter::AnyLabel] {
            assert_eq!(heads_of(&host, label).0, Some(vec![GNodeId::new(7)]));
        }
        let none = heads_of(&host, LabelFilter::Negated(Box::new(named)));
        assert_eq!(none.0, Some(vec![]));
        host.limit = 30;
        let (heads, _) = heads_of(&host, LabelFilter::Always);
        assert_eq!(heads, None);
    }

    #[test]
    fn a_seed_out_of_order_or_out_of_range_is_not_used() {
        for wrong in [vec![3, 3], vec![7, 3], vec![3, 10]] {
            let mut host = seeded_host(usize::MAX, true);
            host.seeds[0].2 = wrong;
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
            if matches!(singles, [(_, ElemKey::Node(3))]) {
                failed.set(true);
            }
            true
        }));
        let mut g = GraphBuilder::new();
        for i in 0..10 {
            g = g.node(format!("n{i}"), ["A"], None);
        }
        let g = g.build().expect("graph");
        let engine = SimpleGraphEngine::new(g.topology(), &host);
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

    #[test]
    fn a_pattern_too_large_to_join_is_reported() {
        let graph = GraphBuilder::new().build().expect("graph");
        let host = TestHost::new(usize::MAX);
        let engine = SimpleGraphEngine::new(graph.topology(), &host);
        assert!(engine.stop_error().is_none());
        engine.set_pattern(1, 3);
        let _ = engine.too_large();
        assert_eq!(
            engine.stop_error().map(|e| e.to_string()).as_deref(),
            Some("path pattern 2 of 3 has more than 4294967295 matches, more than a graph pattern join can hold")
        );
    }
}

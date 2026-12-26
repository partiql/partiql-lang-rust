use crate::kernel::Operable;
use crate::plan::{BindSpec, GraphPlanConvert, NodeMatch, TripleStepMatch, ValueFilter};
use crate::result::{GraphElement, PathPatternNodes};
use crate::string_graph::StringGraphTypes;
use crate::types::GraphTypes;
use indexmap::IndexSet;
use partiql_value::BindingsName;
use rustc_hash::FxBuildHasher;

/// A graph 'engine'; exposes expansion and plan conversion to a target graph.
pub trait GraphEngine<GT: GraphTypes>:
    GraphExpand<GT> + GraphPlanConvert<StringGraphTypes, GT> + GraphFilter<GT>
{
    /// The name of a variable of the converted plan.
    fn binder_name(&self, binder: &BindSpec<GT>) -> String;
}

/// Matching stopped because the graph pattern spent its budget of work (`max_graph_bindings`).
/// The engine has already recorded the error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stop;

/// The steps found from one node: each edge and the node at its other end.
pub type Steps<GT> = Vec<(<GT as GraphTypes>::EdgeId, <GT as GraphTypes>::NodeId)>;

/// The work of reading one step of a node's adjacency, which [`GraphExpand::expand`] charges
/// for each step it reads.
pub(crate) const STEP_READ_COST: usize = 1;

/// The work of reading how many steps a node has in one slot of the index, which
/// [`GraphExpand::count_steps`] charges once per call, unless the store reads each step to count
/// them ([`GraphStore::degree_reads_edges`](partiql_graph_store::GraphStore::degree_reads_edges)).
pub(crate) const STEP_COUNT_COST: usize = 1;

/// The work per node of [`GraphExpand::count_two_steps`]: one unit for the node, and one for
/// each of the two step counts it reads.
pub(crate) const TWO_STEP_COUNT_COST: usize = 1 + 2 * STEP_COUNT_COST;

/// The work of keeping a path of `edges` edges, which a series charges for each path it keeps
/// or counts, as the path is copied.
pub(crate) fn kept_path_cost(edges: usize) -> usize {
    edges.saturating_add(1)
}

/// The work of looking one edge up in a range of steps sorted by edge, which
/// [`GraphExpand::count_steps_except`] charges for each edge it takes off.
pub(crate) const EDGE_LOOKUP_COST: usize = 1;

/// The work per group of elements that [`GraphExpand::count_nodes`] and
/// [`GraphExpand::count_edges`] read.
pub(crate) const GROUP_COUNT_COST: usize = 1;

/// A trait to find path heads and to extend paths one step at a time.
///
/// # Work
///
/// Matching charges the budget (`max_graph_bindings`) for the work it does, in units. The
/// engine charges, in the method that does the work:
///
/// - one unit per node visited: a node tested as a head or in place, and each node
///   [`Self::count_two_steps`] visits;
/// - one unit per head kept as a path of length 0, in [`Self::heads`];
/// - one unit per adjacency entry read: each step [`Self::expand`] reads, each step count
///   [`Self::count_steps`], [`Self::count_steps_except`], [`Self::count_two_steps`] and
///   [`Self::steps_to_read`] read from the index, and each edge [`Self::count_steps_except`] looks up;
/// - one unit per group of elements [`Self::count_nodes`] and [`Self::count_edges`] read;
/// - the units of each WHERE it evaluates.
///
/// The caller charges, through [`Self::charge`], each path a later step keeps and each join row
/// built.
///
/// A count charges the entries it reads, not the paths it counts. So a counted pattern can
/// charge less than matching the same paths, or, on a graph where most step counts are 0,
/// more. Each charge depends only on the plan and the graph, so `used()` is the same on every
/// run.
pub trait GraphExpand<GT: GraphTypes> {
    /// The nodes that match `spec`, in node order. Each node tested, and each node kept as a
    /// path of length 0, spends one unit of work.
    fn heads(&self, spec: &NodeMatch<GT>) -> Result<Vec<GT::NodeId>, Stop>;

    /// The steps from `from` that match `step`: its direction, its edge filter, its right-hand
    /// node filter and its triple filter. `from` already matches the left-hand node filter.
    /// Each step read from the graph spends one unit of work.
    ///
    /// Each `(edge, node)` step is returned at most once: a directed self-loop that `step`
    /// matches in both directions, and an undirected self-loop, are one step each. A series of
    /// steps then yields each path once, which lets
    /// [`GraphEvaluator::count_rows`](crate::evaluator::GraphEvaluator::count_rows) count paths
    /// without keeping them in a set.
    fn expand(&self, from: &GT::NodeId, step: &TripleStepMatch<GT>) -> Result<Steps<GT>, Stop>;

    /// Appends to `steps` what [`Self::expand`] returns, in the same order. It charges the same
    /// units, and stops at the same unit with the same error. An engine can do it without a
    /// list of its own.
    fn expand_into(
        &self,
        from: &GT::NodeId,
        step: &TripleStepMatch<GT>,
        steps: &mut Steps<GT>,
    ) -> Result<(), Stop> {
        steps.append(&mut self.expand(from, step)?);
        Ok(())
    }

    /// Appends to `steps` the steps [`Self::expand`] returns whose node is `to`: in the same
    /// order when `ordered`, and in any order otherwise. An engine may read the steps at `to`
    /// instead of those at `from`. It then charges one unit for their number, which it reads
    /// first, and one for each. It does so only when that is less than what `expand` charges,
    /// and never charges more than that.
    fn expand_to(
        &self,
        from: &GT::NodeId,
        step: &TripleStepMatch<GT>,
        to: &GT::NodeId,
        ordered: bool,
        steps: &mut Steps<GT>,
    ) -> Result<(), Stop> {
        let _ = ordered;
        let mut all = self.expand(from, step)?;
        all.retain(|(_, node)| node == to);
        steps.append(&mut all);
        Ok(())
    }

    /// The number of steps [`Self::expand`] reads from the graph for `from` and `step`, before
    /// any test, for one unit of work per slot of the index read, or per step where the store
    /// reads each to count them. `None`, with nothing charged, when the graph cannot tell. A
    /// search for a path between two nodes then starts from the first node alone.
    fn steps_to_read(
        &self,
        _from: &GT::NodeId,
        _step: &TripleStepMatch<GT>,
    ) -> Option<Result<usize, Stop>> {
        None
    }

    /// Spends `units` units of work, for paths kept and join rows.
    fn charge(&self, units: usize) -> Result<(), Stop>;

    /// Whether `node` matches `spec`, tested in place by a search, for one unit of work.
    fn check_node(&self, spec: &NodeMatch<GT>, node: &GT::NodeId) -> Result<bool, Stop>;

    /// Counts the entries of a path a search stores; the caller has charged them.
    fn count_stored(&self, entries: usize);

    /// The units of work this engine has charged so far. A search that does work once for
    /// several sources reads it before and after, and charges the difference once more for
    /// each other source, so that the budget does not depend on how sources share work.
    fn work_done(&self) -> usize;

    /// Notes the depth of a search's stack of choices.
    fn note_depth(&self, depth: usize);

    /// Notes that matching or joining is now at path pattern `pattern` (from 0) of `patterns`,
    /// for the error if it stops.
    fn set_pattern(&self, pattern: usize, patterns: usize);

    /// Checks that a cross product of `a` by `b` rows fits in the budget, before it is built.
    fn reserve_product(&self, a: usize, b: usize) -> Result<(), Stop>;

    /// Stops because the current path pattern has more paths than a join can index.
    fn too_large(&self) -> Stop;

    /// Stops because the plan is one the planner never builds; `what` says how.
    fn invalid_plan(&self, what: &'static str) -> Stop;

    /// Counts a row inserted into a join's hash table.
    fn count_join_row_built(&self);

    /// Counts a joined row probed against a join's hash table.
    fn count_join_row_probed(&self);

    /// The number of nodes that match `spec`, read from the counts the graph keeps of its nodes
    /// by label, when `spec` has no WHERE. It charges one unit per group of nodes it reads, and
    /// visits no node.
    ///
    /// `None`, with nothing charged, when `spec` has a WHERE or the graph keeps no such counts.
    /// The caller then counts [`Self::heads`].
    fn count_nodes(&self, _spec: &NodeMatch<GT>) -> Option<Result<usize, Stop>> {
        None
    }

    /// The number of nodes that match `spec`, when `spec` has no WHERE and the graph can tell
    /// without visiting a node. It charges nothing: a join asks before it chooses how to match a
    /// path pattern, and the work of a query must not depend on a question. `None` when the graph
    /// cannot tell.
    fn known_node_count(&self, _spec: &NodeMatch<GT>) -> Option<usize> {
        None
    }

    /// The number of paths of `step` from every node, read from the counts the graph keeps of
    /// its edges by label, when only the label and the direction of the edge are tested: `head`
    /// and the right-hand node have no label, and nothing has a WHERE. It is the number of
    /// steps [`Self::expand`] returns over all nodes, so it follows the same one-step-per-edge
    /// rule. It charges one unit per group of edges it reads.
    ///
    /// `None`, with nothing charged, when something else is tested or the graph keeps no such
    /// counts.
    fn count_edges(
        &self,
        _head: &NodeMatch<GT>,
        _step: &TripleStepMatch<GT>,
    ) -> Option<Result<usize, Stop>> {
        None
    }

    /// The number of steps from `from` that match `step`, when `step` has no test to run: no
    /// WHERE on its edge, its right-hand node or the triple, no right-hand node label, one
    /// direction, and a named label or none on the edge. The count is the number of steps
    /// [`Self::expand`] returns, so it follows the same one-step-per-edge rule.
    ///
    /// It charges the work it does, not the work of the paths it counts: one unit for the step
    /// count it reads from the index, whatever the count. `from` is the end of a path the
    /// caller has already charged, so it is not charged again. An edge label the graph does not
    /// have reads nothing and charges nothing, as in [`Self::expand`].
    ///
    /// `None`, with nothing charged, when `step` has a test to run. The caller then expands
    /// one step at a time.
    fn count_steps(
        &self,
        _from: &GT::NodeId,
        _step: &TripleStepMatch<GT>,
    ) -> Option<Result<usize, Stop>> {
        None
    }

    /// The number of paths of `first` then `second` from every node, counted per middle node
    /// as the product of its two step counts, when nothing but the middle node is tested:
    /// `head` has no label and no WHERE, each step has one direction and a label of the graph
    /// or none on its edge, no WHERE on its edge or the triple, and the last node has neither
    /// a label nor a WHERE. No path is built and no step is read. The middle node may have a
    /// label, and a WHERE that [`GraphHost::node_where`](crate::GraphHost::node_where) answers
    /// for every middle node that a step reaches and its label admits. Each of those is tested
    /// once.
    ///
    /// It charges the work it does, not the work of the paths it counts: one unit per node,
    /// one for each of the two step counts it reads per node, and the units of one WHERE for
    /// each middle node whose WHERE it tests. It charges in one go, after the WHERE has been
    /// answered. It records each node as tested. A sum that does not fit in a `usize` stops as
    /// too large.
    ///
    /// `None`, with nothing charged, when something else is tested, when the host does not
    /// answer the middle node's WHERE for a node, or when the charge does not fit in a
    /// `usize`. The caller then matches the steps one at a time.
    fn count_two_steps(
        &self,
        _head: &NodeMatch<GT>,
        _first: &TripleStepMatch<GT>,
        _second: &TripleStepMatch<GT>,
    ) -> Option<Result<usize, Stop>> {
        None
    }

    /// The number of steps from `from` that [`Self::expand`] returns for `step` and whose edge
    /// is not one of `except`, when `step` has nothing to test, as for [`Self::count_steps`]:
    /// no WHERE on its edge, its right-hand node or the triple, no right-hand node label, one
    /// direction, and a named label or none on the edge. `except` holds distinct edges: the
    /// edges of a `TRAIL` path that `step` extends.
    ///
    /// It charges the work it does, not the work of the steps it counts: one unit for the step
    /// count it reads, and one for each edge of `except` it looks up. An edge label the graph
    /// does not have reads nothing and charges nothing, as in [`Self::expand`].
    ///
    /// `None`, with nothing charged, when `step` has a test to run. That depends on `step`
    /// alone, so a caller that expands instead does so for every path of the step.
    fn count_steps_except(
        &self,
        _from: &GT::NodeId,
        _step: &TripleStepMatch<GT>,
        _except: &[GT::EdgeId],
    ) -> Option<Result<usize, Stop>> {
        None
    }
}

type FxIndexSet<T> = IndexSet<T, FxBuildHasher>;

pub trait GraphFilter<GT: GraphTypes> {
    /// Property `key` of `element`, as [`GraphHost::property`](crate::GraphHost::property)
    /// gives it. The default knows nothing, so each WHERE of a path is evaluated.
    fn property(
        &self,
        _element: &GraphElement<'_, GT>,
        _key: &BindingsName<'_>,
    ) -> Option<Operable<'_>> {
        None
    }

    /// Charges what evaluating `filter` over `paths` whole paths costs in
    /// [`Self::filter_path_nodes`]. An engine that gives [`Self::property`] and has a budget
    /// must charge here. The default charges nothing.
    fn charge_where(&self, _filter: &ValueFilter, _paths: usize) -> Result<(), Stop> {
        Ok(())
    }

    fn filter_path_nodes(
        &self,
        binders: &[BindSpec<GT>],
        spec: &ValueFilter,
        bindings: FxIndexSet<PathPatternNodes<GT>>,
    ) -> FxIndexSet<PathPatternNodes<GT>>;

    /// Whether `spec` is true when each binder of `singles` binds its element and each binder
    /// of `groups` binds its list of elements.
    #[allow(clippy::type_complexity)]
    fn filter_bound<'e>(
        &self,
        singles: &[(&BindSpec<GT>, GraphElement<'e, GT>)],
        groups: &[(&BindSpec<GT>, Vec<GraphElement<'e, GT>>)],
        spec: &ValueFilter,
    ) -> bool
    where
        GT: 'e;
}

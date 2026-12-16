use itertools::Itertools;
use std::any::Any;
use std::borrow::Cow;
use std::cell::{Cell, RefCell};

use delegate::delegate;
use petgraph::algo::toposort;
use petgraph::dot::Dot;
use petgraph::prelude::StableGraph;
use petgraph::{Directed, Incoming, Outgoing};
use std::fmt::Debug;

use partiql_value::{BindingsName, Value};

use crate::env::basic::MapBindings;

use petgraph::graph::NodeIndex;

use crate::error::{EvalErr, EvaluationError};
use partiql_catalog::context::{Bindings, SessionContext, SystemContext};
use petgraph::visit::EdgeRef;
use rustc_hash::FxHashMap;
use unicase::UniCase;

use crate::eval::evaluable::{EvalType, Evaluable};
use crate::plan::EvaluationMode;

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

pub(crate) mod eval_expr_wrapper;
pub mod evaluable;
pub mod expr;
pub mod graph;

/// Represents a `PartiQL` evaluation query plan which is a plan that can be evaluated to produce
/// a result. The plan uses a directed `petgraph::StableGraph`.
#[derive(Debug)]
pub struct EvalPlan {
    mode: EvaluationMode,
    plan_graph: StableGraph<Box<dyn Evaluable>, u8, Directed>,
}

impl Default for EvalPlan {
    fn default() -> Self {
        Self::new(EvaluationMode::Permissive, Default::default())
    }
}

#[inline]
fn err_illegal_state(msg: impl AsRef<str>) -> EvalErr {
    EvalErr {
        errors: vec![EvaluationError::IllegalState(msg.as_ref().to_string())],
    }
}

impl EvalPlan {
    /// Creates a new evaluation plan.
    #[must_use]
    pub fn new(
        mode: EvaluationMode,
        plan_graph: StableGraph<Box<dyn Evaluable>, u8, Directed>,
    ) -> Self {
        EvalPlan { mode, plan_graph }
    }

    #[inline]
    fn plan_graph(&self) -> &StableGraph<Box<dyn Evaluable>, u8> {
        &self.plan_graph
    }

    #[inline]
    fn get_node(&self, idx: NodeIndex) -> Result<&dyn Evaluable, EvalErr> {
        self.plan_graph()
            .node_weight(idx)
            .map(|node| node.as_ref())
            .ok_or_else(|| err_illegal_state("Error in retrieving node"))
    }

    /// Executes the plan while mutating its state by changing the inputs and outputs of plan
    /// operators.
    ///
    /// Every graph pattern the plan matches, in subqueries and lateral items too, spends one
    /// budget of [`EvalContext::max_graph_bindings`] for the whole query: the [`GraphWork`] of
    /// `ctx`, or a new one when no context above it has one.
    pub fn execute(&self, ctx: &dyn EvalContext) -> Result<Evaluated, EvalErr> {
        if ctx.graph_work().is_none() {
            let query = QueryContext {
                inner: ctx,
                work: GraphWork::new(ctx.max_graph_bindings()),
            };
            return self.execute_in(&query);
        }
        self.execute_in(ctx)
    }

    fn execute_in(&self, ctx: &dyn EvalContext) -> Result<Evaluated, EvalErr> {
        // We are only interested in DAGs that can be used as execution plans, which leads to the
        // following definition.
        // A DAG is a directed, cycle-free graph G = (V, E) with a denoted root node v0 ∈ V such
        // that all v ∈ V \{v0} are reachable from v0. Note that this is the definition of trees
        // without the condition |E| = |V | − 1. Hence, all trees are DAGs.
        // Reference: https://link.springer.com/article/10.1007/s00450-009-0061-0
        let ops = toposort(&self.plan_graph, None).map_err(|e| EvalErr {
            errors: vec![EvaluationError::InvalidEvaluationPlan(format!(
                "Malformed evaluation plan detected: {e:?}"
            ))],
        })?;
        let mut inputs: FxHashMap<NodeIndex, [Option<Value>; 2]> = FxHashMap::default();

        // Set source node inputs to empty
        for idx in ops.clone() {
            let source_node = self.plan_graph.edges_directed(idx, Incoming).count() == 0;
            let managed = self
                .get_node(idx)
                .map(|d| d.eval_type() != EvalType::GraphManaged)
                .unwrap_or(false);
            if source_node || managed {
                inputs.insert(idx, [None, None]);
            }
        }

        let mut result = None;
        for idx in ops {
            let destinations: Vec<(usize, (u8, NodeIndex))> = self
                .plan_graph()
                .edges_directed(idx, Outgoing)
                .map(|e| (*e.weight(), e.target()))
                .enumerate()
                .collect_vec();

            // Some evaluables (i.e., `JOIN`) manage their own inputs
            let graph_managed = destinations.is_empty()
                || destinations.iter().any(|(_, (_, dest_idx))| {
                    matches!(
                        self.get_node(*dest_idx).map(|d| d.eval_type()),
                        Ok(EvalType::GraphManaged)
                    )
                });
            if graph_managed {
                let src = self.get_node(idx)?;
                let input = inputs
                    .remove(&idx)
                    .ok_or_else(|| err_illegal_state("Error in retrieving node input"))?;
                result = Some(src.evaluate(input, ctx));

                // Return on the first evaluation error in STRICT mode, and on a fatal one in
                // either mode. The errors are taken from the context and checked here, so that
                // every context stops on a fatal error.
                if ctx.has_errors() {
                    let errors = ctx.errors();
                    if self.mode == EvaluationMode::Strict
                        || errors.iter().any(EvaluationError::is_fatal)
                    {
                        return Err(EvalErr { errors });
                    }
                    for error in errors {
                        ctx.add_error(error);
                    }
                }

                let num_destinations = destinations.len();
                for (i, (branch_num, dst_id)) in destinations {
                    let res = if i == num_destinations - 1 {
                        result.take()
                    } else {
                        result.clone()
                    };

                    let res =
                        res.ok_or_else(|| err_illegal_state("Error in retrieving source value"))?;
                    let inputs = inputs.entry(dst_id).or_insert_with(|| [None, None]);
                    inputs[branch_num as usize] = Some(res);
                }
            }
        }

        let result = result.ok_or_else(|| err_illegal_state("Error in retrieving eval output"))?;
        Ok(Evaluated { result })
    }

    #[must_use]
    pub fn to_dot_graph(&self) -> String {
        format!("{:?}", Dot::with_config(&self.plan_graph, &[]))
    }
}

/// Represents an evaluation result that contains evaluated result or the error.
pub type EvalResult = Result<Evaluated, EvalErr>;

/// Represents result of evaluation as an evaluated entity.
#[non_exhaustive]
#[derive(Debug)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Evaluated {
    pub result: Value,
}

/// Represents an evaluation context that is used during evaluation of a plan.
pub trait EvalContext: Bindings<Value> + SessionContext + Debug {
    /// Records an evaluation error.
    fn add_error(&self, error: EvaluationError);
    /// Whether any error is recorded.
    fn has_errors(&self) -> bool;
    /// Takes the recorded errors, in the order they were added, leaving none. The evaluator
    /// takes them after each plan operator to check for a fatal error, and adds back the
    /// others, so an implementation must remove what it returns.
    fn errors(&self) -> Vec<EvaluationError>;

    /// The most work the graph patterns of one query may do, together, before it stops with
    /// [`EvaluationError::GraphBindingLimitExceeded`]. Work is weighted by width: a node tested
    /// or an edge read costs one unit, a path kept costs its length, a joined row its number of
    /// path patterns, a join key the positions it reads, and each WHERE evaluated the number of
    /// variables the pattern declares. `0` means no limit, for trusted callers only.
    fn max_graph_bindings(&self) -> usize {
        DEFAULT_MAX_GRAPH_BINDINGS
    }

    /// The work counter that every graph pattern of the current query spends, so that nested
    /// and lateral graph matches share one budget. [`EvalPlan::execute`] creates it when no
    /// context above it has one; a wrapping context passes it on from the context it wraps.
    fn graph_work(&self) -> Option<&GraphWork> {
        None
    }
}

/// The work the graph patterns of one query have done, against one limit.
#[derive(Debug)]
#[non_exhaustive]
pub struct GraphWork {
    used: Cell<usize>,
    limit: usize,
}

impl GraphWork {
    /// A counter with `limit` as its most work; `0` means no limit.
    pub fn new(limit: usize) -> Self {
        GraphWork {
            used: Cell::new(0),
            limit,
        }
    }

    /// Spends `units`, and returns whether the work is still within the limit. A total that
    /// does not fit in `usize` counts as past it.
    pub fn charge(&self, units: usize) -> bool {
        match self.used.get().checked_add(units) {
            Some(total) => {
                self.used.set(total);
                self.limit == 0 || total <= self.limit
            }
            None => {
                self.used.set(usize::MAX);
                self.limit == 0
            }
        }
    }

    /// Whether the work has passed the limit.
    pub fn exceeded(&self) -> bool {
        self.limit != 0 && self.used.get() > self.limit
    }

    /// The work spent so far.
    pub fn used(&self) -> usize {
        self.used.get()
    }

    /// The most work allowed; `0` means no limit.
    pub fn limit(&self) -> usize {
        self.limit
    }
}

/// The context of one query: `inner`, with the query's [`GraphWork`].
#[derive(Debug)]
struct QueryContext<'c> {
    inner: &'c dyn EvalContext,
    work: GraphWork,
}

impl SessionContext for QueryContext<'_> {
    delegate! {
        to self.inner {
            fn system_context(&self) -> &SystemContext;
            fn user_context(&self, name: &str) -> Option<&dyn Any>;
        }
    }
}

impl Bindings<Value> for QueryContext<'_> {
    fn get<'a>(&'a self, name: &BindingsName<'_>) -> Option<Cow<'a, Value>> {
        self.inner.get(name)
    }
}

impl EvalContext for QueryContext<'_> {
    delegate! {
        to self.inner {
            fn add_error(&self, error: EvaluationError);
            fn has_errors(&self) -> bool;
            fn errors(&self) -> Vec<EvaluationError>;
            fn max_graph_bindings(&self) -> usize;
        }
    }

    fn graph_work(&self) -> Option<&GraphWork> {
        Some(&self.work)
    }
}

/// The default of [`EvalContext::max_graph_bindings`].
pub const DEFAULT_MAX_GRAPH_BINDINGS: usize = 1_000_000;

#[derive(Debug)]
pub struct BasicContext<'u> {
    pub bindings: MapBindings<Value>,

    pub sys: SystemContext,
    pub user: FxHashMap<UniCase<String>, &'u dyn Any>,

    pub errors: RefCell<Vec<EvaluationError>>,
}

impl BasicContext<'_> {
    #[must_use]
    pub fn new(bindings: MapBindings<Value>, sys: SystemContext) -> Self {
        BasicContext {
            bindings,
            sys,
            user: Default::default(),
            errors: RefCell::new(vec![]),
        }
    }
}

impl<'u> BasicContext<'u> {
    /// This context with [`EvalContext::max_graph_bindings`] set to `limit`.
    #[must_use]
    pub fn with_max_graph_bindings(self, limit: usize) -> GraphLimitContext<BasicContext<'u>> {
        GraphLimitContext {
            inner: self,
            max_graph_bindings: limit,
        }
    }
}

/// A context that is `C` with its own [`EvalContext::max_graph_bindings`]. Build one with
/// [`BasicContext::with_max_graph_bindings`]. The limit takes effect when a query starts
/// with this context; inside a query that already counts its graph work (a context whose
/// [`EvalContext::graph_work`] is set), the query's limit applies.
#[derive(Debug)]
pub struct GraphLimitContext<C> {
    inner: C,
    max_graph_bindings: usize,
}

impl<C> GraphLimitContext<C> {
    /// `inner` with `max_graph_bindings` as its limit.
    pub fn new(inner: C, max_graph_bindings: usize) -> Self {
        GraphLimitContext {
            inner,
            max_graph_bindings,
        }
    }

    /// The wrapped context.
    pub fn inner(&self) -> &C {
        &self.inner
    }
}

impl<C: SessionContext> SessionContext for GraphLimitContext<C> {
    delegate! {
        to self.inner {
            fn system_context(&self) -> &SystemContext;
            fn user_context(&self, name: &str) -> Option<&dyn Any>;
        }
    }
}

impl<C: Bindings<Value>> Bindings<Value> for GraphLimitContext<C> {
    fn get<'a>(&'a self, name: &BindingsName<'_>) -> Option<Cow<'a, Value>> {
        self.inner.get(name)
    }
}

impl<C: EvalContext> EvalContext for GraphLimitContext<C> {
    delegate! {
        to self.inner {
            fn add_error(&self, error: EvaluationError);
            fn has_errors(&self) -> bool;
            fn errors(&self) -> Vec<EvaluationError>;
            fn graph_work(&self) -> Option<&GraphWork>;
        }
    }

    fn max_graph_bindings(&self) -> usize {
        self.max_graph_bindings
    }
}

impl SessionContext for BasicContext<'_> {
    fn system_context(&self) -> &SystemContext {
        &self.sys
    }

    fn user_context(&self, name: &str) -> Option<&dyn Any> {
        let key = name.into();
        self.user.get(&key).copied()
    }
}

impl Bindings<Value> for BasicContext<'_> {
    fn get<'a>(&'a self, name: &BindingsName<'_>) -> Option<Cow<'a, Value>> {
        self.bindings.get(name)
    }
}

impl EvalContext for BasicContext<'_> {
    fn add_error(&self, error: EvaluationError) {
        self.errors.borrow_mut().push(error);
    }

    fn has_errors(&self) -> bool {
        !self.errors.borrow().is_empty()
    }

    fn errors(&self) -> Vec<EvaluationError> {
        self.errors.take()
    }
}

#[derive(Debug)]
pub struct NestedContext<'c> {
    pub bindings: MapBindings<Value>,
    pub parent: &'c dyn EvalContext,
}

impl<'c> NestedContext<'c> {
    pub fn new(bindings: MapBindings<Value>, parent: &'c dyn EvalContext) -> Self {
        NestedContext { bindings, parent }
    }
}

impl SessionContext for NestedContext<'_> {
    delegate! {
        to self.parent {
            fn system_context(&self) -> &SystemContext;
            fn user_context(&self, name: &str) -> Option<&dyn Any>;
        }
    }
}

impl Bindings<Value> for NestedContext<'_> {
    fn get<'a>(&'a self, name: &BindingsName<'_>) -> Option<Cow<'a, Value>> {
        match self.bindings.get(name) {
            Some(v) => Some(v),
            None => self.parent.get(name),
        }
    }
}

impl EvalContext for NestedContext<'_> {
    delegate! {
        to self.parent {
            fn add_error(&self, error: EvaluationError);
            fn has_errors(&self) -> bool;
            fn errors(&self) -> Vec<EvaluationError>;
            fn max_graph_bindings(&self) -> usize;
            fn graph_work(&self) -> Option<&GraphWork>;
        }
    }
}

#[cfg(test)]
mod graph_work_tests {
    use super::GraphWork;

    #[test]
    fn graph_work_counts_against_one_limit() {
        let work = GraphWork::new(10);
        assert!(work.charge(4));
        assert!(work.charge(6));
        assert!(!work.charge(1));
        assert_eq!(work.used(), 11);
        // A total that does not fit counts as past the limit, and never wraps.
        let work = GraphWork::new(usize::MAX);
        assert!(work.charge(usize::MAX));
        assert!(!work.charge(1));
        assert_eq!(work.used(), usize::MAX);
        // 0 means no limit.
        let work = GraphWork::new(0);
        assert!(work.charge(usize::MAX));
        assert!(work.charge(1));
    }
}

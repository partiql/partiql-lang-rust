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

use partiql_value::datum::RefFieldView;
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

pub(crate) mod duplicates;
pub(crate) mod eval_expr_wrapper;
pub mod evaluable;
pub mod expr;
pub mod graph;

pub use partiql_graph::{GraphWork, DEFAULT_MAX_GRAPH_BINDINGS};
pub use partiql_json::path::DEFAULT_MAX_JSON_STEPS;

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
                // either mode.
                if ctx.has_errors()
                    && (self.mode == EvaluationMode::Strict || ctx.has_fatal_error())
                {
                    return Err(EvalErr {
                        errors: ctx.errors(),
                    });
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
    /// The value the session binds to `name`, as a table. The context of a subquery also binds
    /// the variables of the queries around it, and leaves those out here. A context that wraps
    /// another must pass this on to it.
    fn session_binding<'a>(&'a self, name: &BindingsName<'_>) -> Option<Cow<'a, Value>> {
        self.get(name)
    }

    /// Records an evaluation error.
    fn add_error(&self, error: EvaluationError);
    /// Whether any error is recorded.
    fn has_errors(&self) -> bool;
    /// The recorded errors, in the order they were added.
    fn errors(&self) -> Vec<EvaluationError>;

    /// Whether a recorded error is fatal ([`EvaluationError::is_fatal`]). The evaluator checks
    /// this after each plan operator, and a graph match before each evaluation.
    ///
    /// The default takes the errors with [`EvalContext::errors`] and adds them back with
    /// [`EvalContext::add_error`], so it is right only for a context whose `errors` removes
    /// what it returns. A context whose `errors` returns a copy must override it.
    fn has_fatal_error(&self) -> bool {
        if !self.has_errors() {
            return false;
        }
        let errors = self.errors();
        let fatal = errors.iter().any(EvaluationError::is_fatal);
        for error in errors {
            self.add_error(error);
        }
        fatal
    }

    /// The most work the graph patterns of one query may do, together, before it stops with
    /// [`EvaluationError::GraphBindingLimitExceeded`], or with
    /// [`EvaluationError::GraphAggregateLimitExceeded`] when an aggregate over a group passes it;
    /// both are fatal ([`EvaluationError::is_fatal`]). Work is counted in units: nodes tested,
    /// edges read, paths kept (a path costs its length), element WHERE clauses evaluated, and
    /// join rows built and probed (a joined row costs one unit per path pattern in it). A node
    /// scan, as in `MATCH (x)`, costs up to 2 units per node: one to test it and one to keep it.
    ///
    /// The budget is per query: graph matches in subqueries and lateral items, as in
    /// `FROM t, GRAPH_TABLE (t.g MATCH ...)`, share it through [`EvalContext::graph_work`].
    /// `usize::MAX` is in effect no limit, for trusted callers only; `0` allows no work.
    fn max_graph_bindings(&self) -> usize {
        DEFAULT_MAX_GRAPH_BINDINGS
    }

    /// The work counter that every graph pattern of the current query spends, so that nested
    /// and lateral graph matches share one budget. [`EvalPlan::execute`] creates it when no
    /// context above it has one; a wrapping context passes it on from the context it wraps.
    fn graph_work(&self) -> Option<&GraphWork> {
        None
    }

    /// The most steps one SQL/JSON path call of `JSON_VALUE`, `JSON_QUERY` or `JSON_EXISTS` may take (EXPERIMENTAL).
    /// Each call on each row has its own budget, so a large scan is not capped. Past it, the query stops with
    /// JSON_LIMIT_EXCEEDED, which is fatal in both modes. The default is [`DEFAULT_MAX_JSON_STEPS`]. Set another
    /// with [`BasicContext::with_max_json_steps`].
    ///
    /// The budget bounds one call, not the query: a query that runs many calls can do many budgets of work. This
    /// engine has no cancellation, so an embedder that runs untrusted queries needs its own timeout.
    fn max_json_steps(&self) -> u64 {
        DEFAULT_MAX_JSON_STEPS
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
            fn session_binding<'a>(&'a self, name: &BindingsName<'_>) -> Option<Cow<'a, Value>>;
            fn add_error(&self, error: EvaluationError);
            fn has_errors(&self) -> bool;
            fn errors(&self) -> Vec<EvaluationError>;
            fn max_graph_bindings(&self) -> usize;
            fn has_fatal_error(&self) -> bool;
            fn max_json_steps(&self) -> u64;
        }
    }

    fn graph_work(&self) -> Option<&GraphWork> {
        Some(&self.work)
    }
}

#[derive(Debug)]
pub struct BasicContext<'u> {
    pub bindings: MapBindings<Value>,

    pub sys: SystemContext,
    pub user: FxHashMap<UniCase<String>, &'u dyn Any>,

    pub errors: RefCell<Vec<EvaluationError>>,

    /// What [`EvalContext::has_fatal_error`] has learned of `errors`: how many it has checked, and the
    /// position of the first fatal one. Each error is checked once while errors are only added.
    fatal_scan: Cell<FatalScan>,

    /// [`EvalContext::max_json_steps`].
    max_json_steps: u64,
}

impl BasicContext<'_> {
    #[must_use]
    pub fn new(bindings: MapBindings<Value>, sys: SystemContext) -> Self {
        BasicContext {
            bindings,
            sys,
            user: Default::default(),
            errors: RefCell::new(vec![]),
            fatal_scan: Cell::new(FatalScan::default()),
            max_json_steps: DEFAULT_MAX_JSON_STEPS,
        }
    }

    /// This context with [`EvalContext::max_json_steps`] set to `steps` (EXPERIMENTAL).
    #[must_use]
    pub fn with_max_json_steps(mut self, steps: u64) -> Self {
        self.max_json_steps = steps;
        self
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
            fn session_binding<'a>(&'a self, name: &BindingsName<'_>) -> Option<Cow<'a, Value>>;
            fn add_error(&self, error: EvaluationError);
            fn has_errors(&self) -> bool;
            fn errors(&self) -> Vec<EvaluationError>;
            fn graph_work(&self) -> Option<&GraphWork>;
            fn has_fatal_error(&self) -> bool;
            fn max_json_steps(&self) -> u64;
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

/// How far [`BasicContext::has_fatal_error`] has checked the errors.
#[derive(Debug, Default, Clone, Copy)]
struct FatalScan {
    checked: usize,
    first_fatal: Option<usize>,
}

impl EvalContext for BasicContext<'_> {
    fn max_json_steps(&self) -> u64 {
        self.max_json_steps
    }

    fn add_error(&self, error: EvaluationError) {
        self.errors.borrow_mut().push(error);
    }

    fn has_errors(&self) -> bool {
        !self.errors.borrow().is_empty()
    }

    fn errors(&self) -> Vec<EvaluationError> {
        self.fatal_scan.set(FatalScan::default());
        self.errors.take()
    }

    /// Checks only the errors added since the last call, so a query pays once per error. The public
    /// `errors` can also be changed directly: if it is shorter than what was checked, or the fatal
    /// error found is gone, the check starts again from the first error.
    fn has_fatal_error(&self) -> bool {
        let errors = self.errors.borrow();
        let mut scan = self.fatal_scan.get();
        let stale = errors.len() < scan.checked
            || scan
                .first_fatal
                .is_some_and(|at| !errors.get(at).is_some_and(EvaluationError::is_fatal));
        if stale {
            scan = FatalScan::default();
        }
        if scan.first_fatal.is_none() {
            scan.first_fatal = errors
                .iter()
                .skip(scan.checked)
                .position(EvaluationError::is_fatal)
                .map(|at| at + scan.checked);
        }
        scan.checked = errors.len();
        self.fatal_scan.set(scan);
        scan.first_fatal.is_some()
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
            fn session_binding<'a>(&'a self, name: &BindingsName<'_>) -> Option<Cow<'a, Value>>;
            fn add_error(&self, error: EvaluationError);
            fn has_errors(&self) -> bool;
            fn errors(&self) -> Vec<EvaluationError>;
            fn has_fatal_error(&self) -> bool;
            fn max_graph_bindings(&self) -> usize;
            fn graph_work(&self) -> Option<&GraphWork>;
            fn max_json_steps(&self) -> u64;
        }
    }
}

/// The context of one run of a subquery. It borrows the variables around the subquery that the subquery
/// reads, in their order, so that a name reads the first that it matches.
#[derive(Debug)]
pub(crate) struct SubqueryContext<'a, 'c> {
    pub(crate) vars: Vec<RefFieldView<'a, Value>>,
    pub(crate) parent: &'c dyn EvalContext,
}

impl SessionContext for SubqueryContext<'_, '_> {
    delegate! {
        to self.parent {
            fn system_context(&self) -> &SystemContext;
            fn user_context(&self, name: &str) -> Option<&dyn Any>;
        }
    }
}

impl Bindings<Value> for SubqueryContext<'_, '_> {
    fn get<'a>(&'a self, name: &BindingsName<'_>) -> Option<Cow<'a, Value>> {
        let name_matcher = name.matcher();
        let var =
            |field: &&RefFieldView<'_, Value>| name_matcher.matches(field.name.unwrap_or("_1"));
        match self.vars.iter().find(var) {
            Some(field) => Some(Cow::Borrowed(field.value.as_ref())),
            None => self.parent.get(name),
        }
    }
}

impl EvalContext for SubqueryContext<'_, '_> {
    delegate! {
        to self.parent {
            fn session_binding<'a>(&'a self, name: &BindingsName<'_>) -> Option<Cow<'a, Value>>;
            fn add_error(&self, error: EvaluationError);
            fn has_errors(&self) -> bool;
            fn errors(&self) -> Vec<EvaluationError>;
            fn has_fatal_error(&self) -> bool;
            fn max_graph_bindings(&self) -> usize;
            fn graph_work(&self) -> Option<&GraphWork>;
            fn max_json_steps(&self) -> u64;
        }
    }
}

#[cfg(test)]
mod query_context_tests {
    use super::*;

    /// A context whose `errors` returns a copy, so it overrides `has_fatal_error`.
    #[derive(Debug)]
    struct CopyingContext {
        sys: SystemContext,
        errors: RefCell<Vec<EvaluationError>>,
    }

    impl SessionContext for CopyingContext {
        fn system_context(&self) -> &SystemContext {
            &self.sys
        }
        fn user_context(&self, _name: &str) -> Option<&dyn Any> {
            None
        }
    }

    impl Bindings<Value> for CopyingContext {
        fn get<'a>(&'a self, _name: &BindingsName<'_>) -> Option<Cow<'a, Value>> {
            None
        }
    }

    impl EvalContext for CopyingContext {
        fn add_error(&self, error: EvaluationError) {
            self.errors.borrow_mut().push(error);
        }
        fn has_errors(&self) -> bool {
            !self.errors.borrow().is_empty()
        }
        // A copy: the errors stay recorded.
        fn errors(&self) -> Vec<EvaluationError> {
            self.errors
                .borrow()
                .iter()
                .map(|e| EvaluationError::IllegalState(e.to_string()))
                .collect()
        }
        fn has_fatal_error(&self) -> bool {
            self.errors.borrow().iter().any(EvaluationError::is_fatal)
        }
    }

    #[test]
    fn the_query_context_keeps_its_callers_fatal_error_check() {
        let inner = CopyingContext {
            sys: SystemContext {
                now: partiql_value::DateTime::from_system_now_utc(),
            },
            errors: RefCell::new(vec![EvaluationError::IllegalState("not fatal".into())]),
        };
        let query = QueryContext {
            inner: &inner,
            work: GraphWork::new(DEFAULT_MAX_GRAPH_BINDINGS),
        };
        for _ in 0..3 {
            assert!(!query.has_fatal_error());
        }
        assert_eq!(inner.errors.borrow().len(), 1);
    }

    fn basic() -> BasicContext<'static> {
        BasicContext::new(
            MapBindings::default(),
            SystemContext {
                now: partiql_value::DateTime::from_system_now_utc(),
            },
        )
    }

    fn fatal() -> EvaluationError {
        EvaluationError::GraphAggregateLimitExceeded { limit: 1 }
    }

    #[test]
    fn the_basic_context_finds_a_fatal_error_however_it_was_recorded() {
        let ctx = basic();
        assert!(!ctx.has_fatal_error());
        ctx.add_error(EvaluationError::IllegalState("not fatal".into()));
        assert!(!ctx.has_fatal_error());
        ctx.add_error(fatal());
        assert!(ctx.has_fatal_error());
        assert_eq!(ctx.errors().len(), 2);
        assert!(!ctx.has_fatal_error());

        // The public field can change the errors behind the cached position, here a fatal one that was found.
        ctx.add_error(fatal());
        assert!(ctx.has_fatal_error());
        ctx.errors.take();
        ctx.errors
            .borrow_mut()
            .push(EvaluationError::IllegalState("not fatal".into()));
        assert!(!ctx.has_fatal_error());
        ctx.errors.borrow_mut().push(fatal());
        assert!(ctx.has_fatal_error());
    }

    // Each error is checked once, so a check per row stays linear when every row adds an error.
    #[test]
    fn the_basic_context_checks_each_error_once() {
        let ctx = basic();
        for _ in 0..10_000 {
            ctx.add_error(EvaluationError::IllegalState("not fatal".into()));
            assert!(!ctx.has_fatal_error());
            assert_eq!(ctx.fatal_scan.get().checked, ctx.errors.borrow().len());
        }
        ctx.add_error(fatal());
        assert!(ctx.has_fatal_error());
        assert_eq!(ctx.fatal_scan.get().first_fatal, Some(10_000));
    }
}

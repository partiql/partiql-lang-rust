use crate::eval::evaluable::Evaluable;
use crate::eval::expr::EvalExpr;
use crate::eval::EvalContext;
use partiql_catalog::extension::ExtensionResultError;
use partiql_value::datum::RefTupleView;
use partiql_value::Value;
use std::borrow::Cow;
use thiserror::Error;

/// All errors that occurred during [`partiql_logical::LogicalPlan`] to [`crate::eval::EvalPlan`] creation.
#[derive(Debug)]
pub struct PlanErr {
    pub errors: Vec<PlanningError>,
}

/// An error that can happen during [`partiql_logical::LogicalPlan`] to [`crate::eval::EvalPlan`] creation.
#[derive(Error, Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PlanningError {
    /// Feature has not yet been implemented.
    #[error("Not yet implemented: {0}")]
    NotYetImplemented(String),
    /// Internal error that was not due to user input or API violation.
    #[error("Illegal State: {0}")]
    IllegalState(String),
}

/// All errors that occurred during evaluation.
#[derive(Debug)]
pub struct EvalErr {
    pub errors: Vec<EvaluationError>,
}

/// An error that can happen during evaluation.
#[derive(Error, Debug)]
#[non_exhaustive]
pub enum EvaluationError {
    /// Internal error that was not due to user input or API violation.
    #[error("Illegal State: {0}")]
    IllegalState(String),
    /// Malformed evaluation plan with graph containing cycle.
    #[error("Evaluation Error: invalid evaluation plan detected `{0}`")]
    InvalidEvaluationPlan(String),
    /// Feature has not yet been implemented.
    #[error("Not yet implemented: {0}")]
    NotYetImplemented(String),

    /// Error originating in an extension
    #[error("Extension Result Expression Error")]
    ExtensionResultError(#[from] ExtensionResultError),

    /// A graph pattern did more work than [`crate::eval::EvalContext::max_graph_bindings`]
    /// allows. `pattern` is the path pattern being matched or joined, from 1, of `patterns`.
    #[error("path pattern {pattern} of {patterns} used more than {limit} units of graph matching work (max_graph_bindings)")]
    GraphBindingLimitExceeded {
        limit: usize,
        pattern: usize,
        patterns: usize,
    },

    /// An aggregate over a group variable of a graph match passed the query's limit of
    /// [`crate::eval::EvalContext::max_graph_bindings`].
    #[error("an aggregate over a graph group variable used more than {limit} units of graph matching work (max_graph_bindings)")]
    GraphAggregateLimitExceeded { limit: usize },

    /// A path pattern has more matches than a join of path patterns can index.
    #[error("path pattern {pattern} of {patterns} has more than {max} matches, more than a graph pattern join can hold", max = u32::MAX)]
    GraphTooLarge { pattern: usize, patterns: usize },
}

impl EvaluationError {
    /// Whether the error makes a result incomplete, so that evaluation stops with it in either
    /// mode. Other errors stop a STRICT evaluation only.
    pub fn is_fatal(&self) -> bool {
        matches!(
            self,
            EvaluationError::GraphBindingLimitExceeded { .. }
                | EvaluationError::GraphAggregateLimitExceeded { .. }
                | EvaluationError::GraphTooLarge { .. }
        )
    }
}

/// Used when an error occurs during the logical to eval plan conversion. Allows the conversion
/// to continue in order to report multiple errors.
#[derive(Debug)]
pub(crate) struct ErrorNode {}

impl ErrorNode {
    pub(crate) fn new() -> ErrorNode {
        ErrorNode {}
    }
}

impl Evaluable for ErrorNode {
    fn evaluate(&self, _: [Option<Value>; 2], _ctx: &dyn EvalContext) -> Value {
        panic!("ErrorNode will not be evaluated")
    }
}

impl EvalExpr for ErrorNode {
    fn evaluate<'a, 'c, 'o>(
        &'a self,
        _bindings: &'a dyn RefTupleView<'a, Value>,
        _ctx: &'c dyn EvalContext,
    ) -> Cow<'o, Value>
    where
        'c: 'a,
        'a: 'o,
    {
        panic!("ErrorNode will not be evaluated")
    }
}

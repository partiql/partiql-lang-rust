use crate::eval::evaluable::Evaluable;
use crate::eval::expr::EvalExpr;
use crate::eval::EvalContext;
use partiql_catalog::extension::ExtensionResultError;
use partiql_graph::GraphError;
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
    /// The plan holds a node that lowering would not build, such as a JSON operator whose path doesn't compile. A
    /// deserialized plan may, so this is not a bug in this crate.
    #[error("Invalid plan: {0}")]
    InvalidPlan(String),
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

    /// The graph matching of a query did more work than
    /// [`crate::eval::EvalContext::max_graph_bindings`] allows. `pattern` is the path pattern,
    /// from 1, of `patterns`, being matched or joined when the work passed the limit; earlier
    /// graph matches of the query may have done most of the work.
    #[error("the query's graph matching passed its limit of {limit} units of work (max_graph_bindings) at path pattern {pattern} of {patterns}")]
    GraphBindingLimitExceeded {
        limit: usize,
        pattern: usize,
        patterns: usize,
    },

    /// An aggregate over a group variable of a graph match passed the query's limit of
    /// [`crate::eval::EvalContext::max_graph_bindings`].
    #[error("the query's graph matching passed its limit of {limit} units of work (max_graph_bindings) in an aggregate over a group variable")]
    GraphAggregateLimitExceeded { limit: usize },

    /// A path pattern has more matches than a join of path patterns can index.
    #[error("path pattern {pattern} of {patterns} has more than {max} matches, more than a graph pattern join can hold", max = u32::MAX)]
    GraphTooLarge { pattern: usize, patterns: usize },

    /// A graph matching error with no variant of its own above, from a later `partiql-graph`.
    /// It is fatal exactly when the graph error is, so a new limit stops a PERMISSIVE query
    /// too.
    #[error("{0}")]
    Graph(GraphError),

    /// An error of `JSON(...)` (EXPERIMENTAL). It is fatal exactly when the JSON error is: a limit of the JSON
    /// text parser and a feature it doesn't support stop a PERMISSIVE query too.
    #[error("{0}")]
    Json(partiql_json::JsonError),

    /// The total of SUM or AVG is out of the range of a DECIMAL: SQL:2023's 22003. It stops a PERMISSIVE query too.
    #[error("arithmetic error: the total is out of range")]
    TotalOutOfRange,
}

impl From<GraphError> for EvaluationError {
    fn from(error: GraphError) -> Self {
        match error {
            GraphError::LimitExceeded {
                limit,
                pattern,
                patterns,
            } => EvaluationError::GraphBindingLimitExceeded {
                limit,
                pattern,
                patterns,
            },
            GraphError::AggregateLimitExceeded { limit } => {
                EvaluationError::GraphAggregateLimitExceeded { limit }
            }
            GraphError::TooLarge { pattern, patterns } => {
                EvaluationError::GraphTooLarge { pattern, patterns }
            }
            invalid @ GraphError::InvalidPlan(_) => {
                EvaluationError::IllegalState(invalid.to_string())
            }
            // `GraphError` is `#[non_exhaustive]`. No kind reaches this arm today; a later one
            // keeps its own fatality.
            other => EvaluationError::Graph(other),
        }
    }
}

impl EvaluationError {
    /// Whether the error makes a result incomplete, so that evaluation stops with it in either
    /// mode. Other errors stop a STRICT evaluation only.
    pub fn is_fatal(&self) -> bool {
        match self {
            EvaluationError::GraphBindingLimitExceeded { .. }
            | EvaluationError::GraphAggregateLimitExceeded { .. }
            | EvaluationError::GraphTooLarge { .. }
            | EvaluationError::TotalOutOfRange => true,
            EvaluationError::Graph(error) => error.is_fatal(),
            EvaluationError::Json(error) => error.is_fatal(),
            _ => false,
        }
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

#[cfg(test)]
mod graph_error_tests {
    use super::*;

    #[test]
    fn graph_errors_keep_their_texts_and_fatality() {
        let errors = [
            GraphError::LimitExceeded {
                limit: 10,
                pattern: 2,
                patterns: 3,
            },
            GraphError::AggregateLimitExceeded { limit: 10 },
            GraphError::TooLarge {
                pattern: 1,
                patterns: 2,
            },
        ];
        for error in errors {
            let text = error.to_string();
            let mapped = EvaluationError::from(error.clone());
            assert_eq!(mapped.to_string(), text);
            assert!(error.is_fatal() && mapped.is_fatal(), "{text}");
            assert!(!matches!(mapped, EvaluationError::Graph(_)), "{text}");
        }
        let invalid = GraphError::InvalidPlan("a group inside a path of steps");
        let mapped = EvaluationError::from(invalid.clone());
        assert_eq!(
            mapped.to_string(),
            "Illegal State: invalid graph pattern plan: a group inside a path of steps"
        );
        assert!(!invalid.is_fatal() && !mapped.is_fatal());
        // A kind with no variant of its own keeps its text and its fatality.
        for error in [
            GraphError::AggregateLimitExceeded { limit: 3 },
            GraphError::InvalidPlan("x"),
        ] {
            let wrapped = EvaluationError::Graph(error.clone());
            assert_eq!(wrapped.to_string(), error.to_string());
            assert_eq!(wrapped.is_fatal(), error.is_fatal());
        }
    }
}

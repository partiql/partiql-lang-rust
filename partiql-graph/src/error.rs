//! Why a graph match stopped.

use partiql_graph_store::StoreError;
use thiserror::Error;

/// Why a graph match stopped before it finished. Each text is the one `partiql-eval` reports.
#[derive(Error, Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum GraphError {
    /// The graph matching of a query did more work than its limit allows. `pattern` is the path
    /// pattern, from 1, of `patterns`, being matched or joined when the work passed the limit.
    #[error("the query's graph matching passed its limit of {limit} units of work (max_graph_bindings) at path pattern {pattern} of {patterns}")]
    LimitExceeded {
        limit: usize,
        pattern: usize,
        patterns: usize,
    },

    /// An aggregate over a group variable passed the query's limit of work. The host raises
    /// it, since it evaluates the aggregates, and the search never does.
    #[error("the query's graph matching passed its limit of {limit} units of work (max_graph_bindings) in an aggregate over a group variable")]
    AggregateLimitExceeded { limit: usize },

    /// A path pattern has more matches than a join of path patterns can index.
    #[error("path pattern {pattern} of {patterns} has more than {max} matches, more than a graph pattern join can hold", max = u32::MAX)]
    TooLarge { pattern: usize, patterns: usize },

    /// A read of the graph store failed ([`StoreError::Failed`](partiql_graph_store::StoreError)).
    /// The store knows why; nothing it holds is in the message.
    #[error("the graph store failed while matching path pattern {pattern} of {patterns}")]
    StoreFailed { pattern: usize, patterns: usize },

    /// The graph store broke a rule of [`GraphStore`](partiql_graph_store::GraphStore).
    #[error("the graph store broke its contract while matching path pattern {pattern} of {patterns}: {rule}")]
    StoreContract {
        pattern: usize,
        patterns: usize,
        rule: &'static str,
    },

    /// The store failed to read the properties of a matched element, for a WHERE clause or a
    /// column. The host raises it.
    #[error("{0} while reading a property")]
    StoreReadFailed(StoreError),

    /// An unquoted property name matches several properties of the store.
    #[error("property name `{name}` matches {count} properties of this graph that differ only in case; quote the name")]
    AmbiguousProperty { name: String, count: usize },

    /// A property of the store has a value the engine cannot hold; the text says what it has.
    #[error("a property in this graph {0}")]
    StoreValue(String),

    /// The plan is one the planner never builds; the text says how.
    #[error("invalid graph pattern plan: {0}")]
    InvalidPlan(&'static str),
}

impl GraphError {
    /// Whether the error makes a result incomplete, so that evaluation stops with it in either
    /// mode. For an error that is not fatal, the host's mode decides.
    pub fn is_fatal(&self) -> bool {
        !matches!(self, GraphError::InvalidPlan(_))
    }
}

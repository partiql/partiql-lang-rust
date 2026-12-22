//! Graph pattern matching. The search, the joins and the budget live in `partiql-graph`; this
//! module holds what reads values and evaluates expressions: the bindings of a match, and the
//! [`partiql_graph::GraphHost`] that evaluates a pattern's WHERE clauses.

pub(crate) mod binding;
pub(crate) mod host;
pub(crate) mod kernel;
pub(crate) mod seed;

pub(crate) use partiql_graph::{evaluator, plan, simple_graph};
pub use partiql_graph::{string_graph, types};

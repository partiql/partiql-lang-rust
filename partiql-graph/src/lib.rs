#![deny(rust_2018_idioms)]
#![deny(clippy::all)]

//! Graph pattern matching for PartiQL (SQL/PGQ): the plan of a graph pattern, the search and
//! the joins that match it, and the budget of work they spend. An engine runs a match through
//! [`GraphHost`], which evaluates the pattern's WHERE clauses and holds the budget.
//!
//! EXPERIMENTAL: the API of this crate may change in any release, as `partiql-vm` comes to
//! share it.

pub mod element;
pub mod engine;
pub mod error;
pub mod evaluator;
pub mod host;
pub mod kernel;
pub mod lower;
pub mod materialize;
pub mod plan;
pub mod reach;
pub mod result;
pub(crate) mod search;
pub mod seed;
pub mod simple_graph;
pub(crate) mod stats;
pub mod store_engine;
pub mod store_read;
pub mod store_types;
pub mod string_graph;
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub mod testing;
pub mod types;
pub(crate) mod unroll;
pub mod work;

pub use error::GraphError;
pub use host::GraphHost;
pub use plan::FilterId;
pub use work::{GraphWork, DEFAULT_MAX_GRAPH_BINDINGS};

#[cfg(test)]
pub(crate) mod test_host;

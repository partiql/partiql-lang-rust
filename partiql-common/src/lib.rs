#![deny(rust_2018_idioms)]
#![deny(clippy::all)]

pub static FN_VAR_ARG_MAX: usize = 10;

/// The largest bound a graph pattern quantifier may have, as in `{1,1000}` (SQL/PGQ §10.7
/// SR 1, the implementation-defined maximum IL012). PartiQL applies it to lower bounds too, as
/// in `{1000,}`: an implementation restriction. The graph analysis pass rejects a larger bound,
/// and evaluation checks it again before it searches a graph.
pub const MAX_GRAPH_QUANTIFIER_BOUND: u32 = 1_000;

/// The deepest that parenthesized paths and quantifiers may nest in a graph pattern. Planning
/// and evaluating a graph pattern walk its groups, so a bound keeps those walks shallow.
pub const MAX_GRAPH_GROUP_DEPTH: usize = 256;
#[doc(hidden)]
pub mod list_index;
pub mod metadata;
pub mod node;
pub mod pretty;
#[doc(hidden)]
pub mod quote;
pub mod syntax;

pub mod catalog;

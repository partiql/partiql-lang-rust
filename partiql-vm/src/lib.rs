#![deny(rust_2018_idioms)]
#![deny(clippy::all)]

mod aggregate;
mod arena;
mod builtins;
mod cast;
mod catalog;
mod compare;
mod compile;
mod datetime_math;
mod error;
mod expr;
mod field_resolver;
mod graph_match;
mod groups;
mod hash_join;
mod hash_table;
mod join_plan;
mod json;
mod lower_ir;
mod overlaps;
mod plan;
mod row_join;
#[allow(dead_code)]
mod sorter;
mod top_n;

// Reader Contract (for custom data sources)
pub mod source;

// Value types for query results
pub mod value;

// Catalog Support
pub use catalog::{
    CompilationCatalog, CompilationContext, ExecutionCatalog, ExecutionContext,
    DEFAULT_MAX_JOIN_MEMORY, MATCH_ELEMENTS,
};

// Compilation & Execution
pub use compile::PlanCompiler;
pub use plan::{CompiledPlan, EvaluationMode, ExecutionResult, PartiQLVM, QueryIterator};

// Error Handling
pub use error::{EngineError, Result};

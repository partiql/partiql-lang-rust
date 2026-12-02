#![deny(rust_2018_idioms)]
#![deny(clippy::all)]

//! The typed planner: lowers a parsed `PartiQL` statement to a typed [`partiql_ir::Plan`],
//! resolving names against a [`partiql_catalog::typed::Session`] and typing every expression
//! with [`partiql_types::PartiqlShape`].
//!
//! EXPERIMENTAL: the planner types a first part of the language and may change until the
//! typed-plan RFC settles. Handled: FROM over one source (a table, a variable or any
//! expression), WHERE, `SELECT VALUE`, SELECT lists, `SELECT *` and `x.*` over row-typed
//! values, variables, paths (symbol, key and index steps), literals, struct, array and bag
//! constructors, `TUPLEUNION`, and nested `SELECT VALUE` queries. Everything else (calls and
//! operators, casts, CASE, joins, aggregation, subqueries, set operations, ordering, EXCLUDE,
//! PIVOT/UNPIVOT, WITH, typed literals, ...) is reported as
//! [`ProblemCode::NotImplemented`] and planned as an error node.
//!
//! The types follow these rules: no unions and no nullability (several possible types are
//! `DYNAMIC`); `NULL` and `MISSING` are absent values, typed as the bottom type `Undefined`;
//! every shape is built without node ids, so plan equality is structural. See [`partiql_ir`]
//! for the plan's invariants ([`partiql_ir::validate`]).
//!
//! Planning reports problems to a [`ProblemListener`] and continues past them: a failed
//! expression is an error node (typed `Dynamic`), and a plan always comes back unless the
//! listener aborts.
//!
//! Table schemas are normalized to that type set first (no ids, nullable, unions collapsed,
//! structs as `ROW` or `STRUCT`, types without a counterpart `DYNAMIC`). A plan holds
//! [`partiql_ir::validate`]'s invariants, with one known exception taken from the reference
//! typing: `TUPLEUNION` of an argument typed `DYNAMIC` is a spread typed `DYNAMIC`, which
//! `validate` rejects.
//!
//! # Example
//!
//! ```
//! use partiql_catalog::typed::Session;
//! use partiql_irgen::{Collector, Planner};
//!
//! let parsed = partiql_parser::Parser::default()
//!     .parse("SELECT x.a AS a FROM [{'a': 1}] AS x")
//!     .unwrap();
//! let session = Session::empty();
//! let mut problems = Collector::default();
//! let out = Planner::default().plan(&session, &parsed, &mut problems).unwrap();
//! assert!(problems.problems.is_empty());
//! assert!(partiql_ir::validate(&out.plan).is_ok());
//! println!("{}", out.plan.dump());
//! ```

mod convert;
mod internal;
mod normalize;
mod problems;
mod typer;

pub use problems::{
    AbortOnError, Aborted, Collector, Problem, ProblemCode, ProblemListener, Severity,
};

use partiql_ast::ast;
use partiql_catalog::typed::Session;
use partiql_ir::Plan;
use partiql_parser::Parsed;

/// How deeply a query may nest, in levels of the plan (an expression, a path step, a query
/// block's operators), before the planner reports [`ProblemCode::NestingTooDeep`] and plans the
/// deeper part as an error node. It matches [`partiql_ir::MAX_DEPTH`], past which a plan does
/// not validate.
pub const MAX_NESTING: usize = partiql_ir::MAX_DEPTH;

/// Options of the [`Planner`]. None yet.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct PlannerOptions {}

/// What planning produced.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct PlanOutput {
    /// The typed plan.
    pub plan: Plan,
}

/// The typed planner.
#[derive(Debug, Clone, Default)]
pub struct Planner {
    #[allow(dead_code)]
    options: PlannerOptions,
}

impl Planner {
    pub fn new(options: PlannerOptions) -> Self {
        Planner { options }
    }

    /// Plans the single statement of `parsed` in `session`, reporting problems to `listener`.
    /// A text without exactly one statement is planned as an error node, with a
    /// [`ProblemCode::InternalError`].
    ///
    /// Returns `Err` only when the listener aborts.
    pub fn plan(
        &self,
        session: &Session,
        parsed: &Parsed<'_>,
        listener: &mut dyn ProblemListener,
    ) -> Result<PlanOutput, Aborted> {
        match parsed.statements.as_slice() {
            [stmt] => self.plan_statement(session, &stmt.node, listener),
            other => {
                listener.report(Problem::new(
                    ProblemCode::InternalError,
                    format!("expected one statement, found {}", other.len()),
                ))?;
                Ok(PlanOutput {
                    plan: Plan::query(partiql_ir::Rex::error()),
                })
            }
        }
    }

    /// Plans one statement in `session`, reporting problems to `listener`.
    ///
    /// Returns `Err` only when the listener aborts.
    pub fn plan_statement(
        &self,
        session: &Session,
        statement: &ast::Statement,
        listener: &mut dyn ProblemListener,
    ) -> Result<PlanOutput, Aborted> {
        let mut problems = Vec::new();
        let root = convert::Converter::new(&mut problems).statement(statement);
        let rex = typer::Typer::new(session, &mut problems).statement(&root);
        for p in problems {
            listener.report(p)?;
        }
        Ok(PlanOutput {
            plan: Plan::query(rex),
        })
    }
}

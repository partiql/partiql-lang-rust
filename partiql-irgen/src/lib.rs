#![deny(rust_2018_idioms)]
#![deny(clippy::all)]

//! The typed planner: lowers a parsed `PartiQL` statement to a typed [`partiql_ir::Plan`],
//! resolving names against a [`partiql_catalog::typed::Session`] and typing every expression
//! with [`partiql_types::PartiqlShape`].
//!
//! EXPERIMENTAL: the planner types a part of the language and may change until the
//! typed-plan RFC settles. Handled: FROM over sources (a table, a variable or any expression) and
//! their joins (comma, `CROSS`, `INNER`, `LEFT`, `RIGHT` and `FULL` with `ON`), WHERE,
//! `FROM ... AT`, `UNPIVOT` with `AT` of a struct, `DYNAMIC` or `VARIANT` value, GROUP BY and the aggregation calls, HAVING, ORDER BY, LIMIT,
//! OFFSET, `SELECT DISTINCT`, `SELECT VALUE`, SELECT lists, `SELECT *` and `x.*`, EXCLUDE, `PIVOT`,
//! `UNION`, `INTERSECT` and `EXCEPT` of SELECT lists (`OUTER` too), `WITH` (by
//! default each reference to an element inlined as its typed query; the plan's `RelWith` keeps the
//! elements for information only, each typed as the statement's `SELECT VALUE`, as the reference
//! typing results record it, so a consumer should not read an element's type as its value's; with
//! [`PlannerOptions::inline_with`] `false`, references are variables and each element keeps its
//! own query's type), scalar subqueries (whose EXCLUDE variables keep their bindings' types,
//! not yet retyped as the subquery's `SELECT` result),
//! variables, paths (symbol, key and index steps), literals, struct, array and bag constructors,
//! `TUPLEUNION`, nested `SELECT VALUE` queries, function calls, operators and predicates (`IS`,
//! `LIKE`, `BETWEEN`, `IN`, `OVERLAPS`) as calls of routines resolved along the session's routine
//! path, `CAST`, `CASE`, `COALESCE`, `NULLIF` and the session attributes `CURRENT_USER` and
//! `CURRENT_DATE`, and window function calls in a SELECT list or `SELECT VALUE` of a query block
//! without GROUP BY, HAVING or aggregation calls (in-line windows; each call a `RelWindow`,
//! reported as [`ProblemCode::Experimental`], as the reference typing results do).
//! `WITH RECURSIVE` and a `WITH` column list are reported as
//! [`ProblemCode::FeatureNotSupported`], an error, and the `WITH` is then planned as recorded for
//! reference release 1.6.1, which the typing results come from: its elements do not see
//! themselves, and the column list is ignored (so it is still an error node where a `WITH`
//! without them is one). Everything else (`FROM ... BY`, LET,
//! GROUP AS, other window function calls (aggregation calls before `OVER`, `NTILE`,
//! `FIRST_VALUE`, `LAST_VALUE`, `NTH_VALUE`; a name that is no window function is
//! [`ProblemCode::FunctionNotFound`]), interval literals, `MAP` constructors, `UNPIVOT` of a
//! `MAP` or of another value that is not a struct, a set operation's side whose row is not
//! written as a `{...}` constructor and has renamed or repeated field names, or whose row in a
//! collection or map has renamed fields, ...) is reported as
//! [`ProblemCode::NotImplemented`] and planned as an error node.
//!
//! A set operation's side whose row is not written as a `{...}` constructor (a variable or a
//! path) is rebuilt from each field read by key, as in the reference typing results' plan, with
//! two run-time effects kept for parity with it: a row that is `NULL` or `MISSING` at run time
//! becomes a struct of absent fields, and the row expression is evaluated once per field.
//! Also for parity: an enclosing set operation casts the sides of an `OUTER` one, which departs
//! from RFC 0007 (whose `OUTER` operators compare values as they are), and a failed side under
//! an `OUTER` side reports [`ProblemCode::NotImplemented`] each time it is retyped.
//!
//! A `TIME` or `TIMESTAMP` literal has the precision written, else 6, and its value keeps the
//! fraction as written, whatever the precision: `TIME(0) '12:00:00.5'` is typed `TIME(0)` and
//! holds half a second. A datetime literal whose text is not a value of its type is an error
//! node, reported as [`ProblemCode::InternalError`].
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
//! [`partiql_ir::validate`]'s invariants. As in the reference typing, `TUPLEUNION` of an argument
//! typed `DYNAMIC` is a spread typed `DYNAMIC`; such an argument is also what `SELECT *` and `x.*`
//! give over a value that is not a row (`SELECT * FROM <<1>> AS x`): the `CASE` that tests it is
//! typed `DYNAMIC`.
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
use partiql_common::syntax::metadata::LocationMap;
use partiql_ir::Plan;
use partiql_parser::Parsed;

/// How deeply a query may nest, in levels of the plan (an expression, a path step, a query
/// block's operators), before the planner reports [`ProblemCode::NestingTooDeep`] and plans the
/// deeper part as an error node; a typed plan that is still deeper (its shapes nest too) is
/// replaced by an error node, with the same problem. A WITH element too deep only where it is
/// inlined is replaced alone at that reference, with its own problem, and the rest of the
/// statement is kept; under levels that depth check does not see (an implicit cast, a star
/// item, a correlated join's filter), or for a copy deep because of its type, the statement can
/// still be lost; and a too-deep reference in a part the plan drops can still report the problem.
///
/// Each join is a level, and a FROM list joins its sources left-deep, so a top-level query
/// block plans at most 58 FROM sources (fewer when nested).
///
/// It is half of [`partiql_ir::MAX_DEPTH`], the depth `partiql_ir::validate` and
/// `Plan::dump` are sized for on a 2 MiB thread stack in a debug build, so that planning a
/// query and then validating or printing its plan keep a margin on such a stack (frames are
/// larger on some platforms). The deepest plan of the reference typing results nests 38
/// levels.
pub const MAX_NESTING: usize = partiql_ir::MAX_DEPTH / 2;

/// How many problems planning reports: past this many, one [`ProblemCode::LimitExceeded`] is
/// reported and no more. Some constructs repeat their operand's problems (a star item reports
/// them three times, a simple `CASE` once per `WHEN`), so nested ones multiply them.
pub const MAX_PROBLEMS: usize = 10_000;

/// How large the plan of one statement may grow, in units of plan nodes plus the size of the
/// types they carry (a type counts each shape it is made of: fields, elements and so on), plus
/// text: literal text, names and problem messages count one unit per 32 bytes. Work that grows
/// faster than the query text counts too: comparing a projection's parts with the GROUP BY keys
/// (a unit per pair of nodes), and scanning the bindings in scope or the select-item aliases for
/// a name (a unit per candidate, more for a long name). A copy of a select item that an ORDER BY
/// name of its alias makes counts twice, as it is held twice: once as made, once typed.
/// Each aggregation call is a binding that each reference to an aggregation looks among, so a
/// query block plans some 1,400 aggregation calls.
///
/// Every node owns its type, so a reference to a row of W fields costs about W units: `SELECT *`
/// over a table of W columns costs about W², which this allows up to some 1,400 columns; a set
/// operation of two such sides costs twice that and more, so a `UNION` of two `SELECT *` over
/// tables of some 1,000 columns is past it. It bounds the work and memory of planning: a star
/// item copies its operand once per field, `TUPLEUNION` concatenates rows, and each reference to
/// a binding carries the binding's type, so a short query could otherwise build a very large
/// plan. Each reference to a `WITH` element is, unless [`PlannerOptions::inline_with`] is
/// `false`, a copy of the element's typed query and costs its size again, so elements that
/// reference the one before twice double in cost. Past it, [`ProblemCode::LimitExceeded`] is
/// reported once and the rest of the statement is planned as error nodes.
///
/// `MAX_COPIED_NODES` in partiql-logical-planner is half of this: change both together.
pub const MAX_PLAN_SIZE: usize = 2_000_000;

/// How many bytes of text make one unit of [`MAX_PLAN_SIZE`].
///
/// `partiql_logical::size` has the same constant: change both together.
pub(crate) const TEXT_UNIT_BYTES: usize = 32;

/// Options of the [`Planner`].
///
/// Built from [`PlannerOptions::default`], whose fields can then be set:
///
/// ```
/// let mut options = partiql_irgen::PlannerOptions::default();
/// options.inline_with = false;
/// let planner = partiql_irgen::Planner::new(options);
/// # let _ = planner;
/// ```
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct PlannerOptions {
    /// Whether a reference to a `WITH` element is planned as a copy of the element's typed
    /// query (`true`, the default, as in the reference typing results), or as a variable that
    /// refers to the element (`false`): the `RelWith` opens a scope whose bindings are its
    /// elements, seen by its input and by each later element, and a reference to the `i`-th
    /// element is a `RexVar` at offset `i` of that scope, typed as the element's query. With
    /// `false`, each element of the `RelWith` is typed as its own query, and a reference does
    /// not report the element's `ALWAYS_MISSING` problems again. Name resolution is the same
    /// either way. With no copies, planning charges no more of [`MAX_PLAN_SIZE`] and the plan
    /// nests no deeper, so a statement past [`MAX_PLAN_SIZE`] or [`MAX_NESTING`] when inlined
    /// may plan as variables. But each element carries the earlier element's type one level
    /// deeper, so a chain of elements can nest past the limit through its types alone: that
    /// element becomes an error node typed `DYNAMIC`, with `NESTING_TOO_DEEP`, and later
    /// references to it see `DYNAMIC`.
    ///
    /// The plan does not record this setting, and its `RelWith` element types mean different
    /// things in each mode (with `true`, the statement's type, for information only), so a
    /// consumer of the plan must be built for the setting its planner uses.
    pub inline_with: bool,
}

impl Default for PlannerOptions {
    fn default() -> Self {
        PlannerOptions { inline_with: true }
    }
}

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
    options: PlannerOptions,
}

impl Planner {
    /// A planner with `options`.
    pub fn new(options: PlannerOptions) -> Self {
        Planner { options }
    }

    /// Plans the single statement of `parsed` in `session`, reporting problems to `listener`.
    /// A text without exactly one statement is planned as an error node, with a
    /// [`ProblemCode::NotImplemented`].
    ///
    /// The parser's locations tell the default characters of `TRIM(<spec> FROM x)` (a `' '` of
    /// no width) from written ones, so it is planned as `trim(x)`, `trim_leading(x)` or
    /// `trim_trailing(x)`; [`Planner::plan_statement`], which has no locations, plans the
    /// `_chars` routines instead.
    ///
    /// Returns `Err` only when the listener aborts.
    pub fn plan(
        &self,
        session: &Session,
        parsed: &Parsed<'_>,
        listener: &mut dyn ProblemListener,
    ) -> Result<PlanOutput, Aborted> {
        match parsed.statements.as_slice() {
            [stmt] => self.plan_located(session, &stmt.node, Some(&parsed.locations), listener),
            other => {
                let message = match other.len() {
                    0 => "no statement to plan".to_string(),
                    n => format!(
                        "not implemented yet: planning more than one statement (found {n}); \
                         the whole text is planned as an error"
                    ),
                };
                listener.report(Problem::new(ProblemCode::NotImplemented, message))?;
                Ok(PlanOutput {
                    plan: Plan::query(partiql_ir::Rex::error()),
                })
            }
        }
    }

    /// Plans one statement in `session`, reporting problems to `listener`. Without the parser's
    /// locations, no problem has a [`Problem::location`], and `TRIM(BOTH FROM x)` and its
    /// `LEADING` and `TRAILING` forms cannot be told from `TRIM(BOTH ' ' FROM x)` and are planned
    /// as it is (`trim_chars(x, ' ')`, which trims the same); [`Planner::plan`] gives the
    /// locations, and plans them as the routines without characters.
    ///
    /// The statement's node ids must be unique, as the parser makes them: planning tells nodes
    /// apart by their ids (each window function call is reported once per id, for instance).
    ///
    /// Returns `Err` only when the listener aborts.
    pub fn plan_statement(
        &self,
        session: &Session,
        statement: &ast::Statement,
        listener: &mut dyn ProblemListener,
    ) -> Result<PlanOutput, Aborted> {
        self.plan_located(session, statement, None, listener)
    }

    /// [`Planner::plan_statement`], locating the problems the reference parser locates, and
    /// telling the default TRIM characters from written ones, by the statement's `locations`,
    /// when given.
    fn plan_located(
        &self,
        session: &Session,
        statement: &ast::Statement,
        locations: Option<&LocationMap>,
        listener: &mut dyn ProblemListener,
    ) -> Result<PlanOutput, Aborted> {
        let mut problems = Vec::new();
        let mut converter = convert::Converter::new(&mut problems).located(locations);
        let root = converter.statement(statement);
        let work = converter.work();
        // A nesting reported while converting already says the query is too deep; one the typer
        // reports (a WITH element or reference replaced alone) says the rest is kept.
        let converted_too_deep = problems
            .iter()
            .any(|p| p.code() == ProblemCode::NestingTooDeep);
        let converted = problems.len();
        let mut typer =
            typer::Typer::new(session, &mut problems, work).inlining_with(self.options.inline_with);
        let rex = typer.statement(&root);
        let inlined = typer.inlined();
        let mut plan = Plan::query(rex);
        let mut too_deep = typer::deeper_than(&plan, MAX_NESTING);
        if inlined && too_deep {
            // Typed again, replacing each WITH reference too deep where it is inlined: only then,
            // as that check cannot tell a copy the plan keeps from one it drops. At most twice the
            // work of typing, as each pass has the plan size limit.
            problems.truncate(converted);
            let rex = typer::Typer::new(session, &mut problems, work)
                .inlining_with(self.options.inline_with)
                .bounding_references()
                .statement(&root);
            plan = Plan::query(rex);
            too_deep = typer::deeper_than(&plan, MAX_NESTING);
        }
        if too_deep {
            // As the typer reports: at the problem limit, the limit's own problem once instead.
            if converted_too_deep {
                // Already said.
            } else if problems.len() < MAX_PROBLEMS {
                problems.push(Problem::new(
                    ProblemCode::NestingTooDeep,
                    format!(
                        "the typed plan is nested too deeply (limit: {MAX_NESTING} plan levels)"
                    ),
                ));
            } else if !problems
                .iter()
                .any(|p| p.code() == ProblemCode::LimitExceeded)
            {
                problems.push(Problem::new(
                    ProblemCode::LimitExceeded,
                    "too many problems: no more are reported",
                ));
            }
            plan = Plan::query(partiql_ir::Rex::error());
        }
        for p in problems {
            listener.report(p)?;
        }
        Ok(PlanOutput { plan })
    }
}

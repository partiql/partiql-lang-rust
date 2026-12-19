//! A `COUNT(*)` over a `GRAPH_TABLE` with literal columns counts its matches instead of building
//! a row for each. These tests check that it gives what building the rows gives, at every
//! budget.
//!
//! Each case runs the counted query and a reference query with an `ELEMENT_ID(a)` column, which
//! raises no error and does no work but is not a literal, so its rows are built. At every budget
//! from 0 to one past the work the reference uses, in both modes, the results, the recorded
//! errors and the work used must be equal.

use std::any::Any;
use std::borrow::Cow;

use partiql_catalog::catalog::{PartiqlCatalog, SharedCatalog};
use partiql_catalog::context::{Bindings, SessionContext, SystemContext};
use partiql_eval::env::basic::MapBindings;
use partiql_eval::error::EvaluationError;
use partiql_eval::eval::{BasicContext, EvalContext, GraphLimitContext, GraphWork};
use partiql_eval::plan::{EvaluationMode, EvaluatorPlanner};
use partiql_logical_planner::LogicalPlanner;
use partiql_parser::Parser;
use partiql_value::{tuple, BindingsName, DateTime, EdgeDirection, Graph, GraphBuilder, Value};

/// A context whose query counts its graph work, so a test can read the work used.
#[derive(Debug)]
struct WorkContext<'a> {
    inner: GraphLimitContext<BasicContext<'a>>,
    work: GraphWork,
}

impl SessionContext for WorkContext<'_> {
    fn system_context(&self) -> &SystemContext {
        self.inner.system_context()
    }
    fn user_context(&self, name: &str) -> Option<&dyn Any> {
        self.inner.user_context(name)
    }
}

impl Bindings<Value> for WorkContext<'_> {
    fn get<'b>(&'b self, name: &BindingsName<'_>) -> Option<Cow<'b, Value>> {
        self.inner.get(name)
    }
}

impl EvalContext for WorkContext<'_> {
    fn add_error(&self, error: EvaluationError) {
        self.inner.add_error(error);
    }
    fn has_errors(&self) -> bool {
        self.inner.has_errors()
    }
    fn errors(&self) -> Vec<EvaluationError> {
        self.inner.errors()
    }
    fn has_fatal_error(&self) -> bool {
        self.inner.has_fatal_error()
    }
    fn max_graph_bindings(&self) -> usize {
        self.work.limit()
    }
    fn graph_work(&self) -> Option<&GraphWork> {
        Some(&self.work)
    }
}

/// 40 nodes and 130 edges: node labels A and B, most nodes with `{id, w}`, node 7 with no
/// payload, node 11 with a string id, parallel edges and self-loops, edges labeled E, F, or
/// both, and 10 undirected edges.
fn graph() -> Value {
    let mut g = GraphBuilder::new();
    for i in 0..40i64 {
        let label = if i % 2 == 0 { "A" } else { "B" };
        let payload = match i {
            7 => None,
            11 => Some(Value::from(tuple![("id", "eleven"), ("w", i)])),
            _ => Some(Value::from(tuple![("id", i), ("w", (i * 37) % 100)])),
        };
        g = g.node(format!("n{i}"), [label], payload);
    }
    let mut x: u64 = 0x5EED;
    for k in 0..130 {
        x = x
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let src = ((x >> 33) % 40) as usize;
        let src = if k % 5 == 0 { src % 4 } else { src };
        let dst = ((x >> 13) % 40) as usize;
        let labels: &[&str] = match k % 7 {
            0 => &["F"],
            3 => &["E", "F"],
            _ => &["E"],
        };
        let direction = if k >= 120 {
            EdgeDirection::Undirected
        } else {
            EdgeDirection::Directed
        };
        g = g.edge(
            format!("e{k}"),
            format!("n{src}"),
            format!("n{dst}"),
            labels.iter().copied(),
            Some(Value::from(tuple![("w", (k * 13) % 100)])),
            direction,
        );
    }
    Value::from(Graph::from(g.build().expect("graph")))
}

fn plan(query: &str, strict: bool) -> partiql_eval::eval::EvalPlan {
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = Parser::default().parse(query).expect("parse");
    let logical = LogicalPlanner::new(&catalog as &dyn SharedCatalog)
        .lower(&parsed)
        .expect("lower");
    let mode = if strict {
        EvaluationMode::Strict
    } else {
        EvaluationMode::Permissive
    };
    EvaluatorPlanner::new(mode, &catalog)
        .compile(&logical)
        .expect("plan")
}

/// The result or the recorded errors of `query` over `g` with at most `limit` units of graph
/// work, and the work it used.
fn outcome(
    query: &str,
    strict: bool,
    g: &Value,
    limit: usize,
) -> (Result<Value, Vec<String>>, usize) {
    let plan = plan(query, strict);
    let sys = SystemContext {
        now: DateTime::from_system_now_utc(),
    };
    let bindings = MapBindings::from(tuple![("g", g.clone())]);
    let ctx = WorkContext {
        inner: BasicContext::new(bindings, sys).with_max_graph_bindings(limit),
        work: GraphWork::new(limit),
    };
    let result = plan
        .execute(&ctx)
        .map(|e| e.result)
        .map_err(|e| e.errors.iter().map(|e| format!("{e:?}")).collect());
    (result, ctx.work.used())
}

fn count(pattern: &str, columns: &str) -> String {
    format!("SELECT COUNT(*) AS n FROM GRAPH_TABLE (g MATCH {pattern} COLUMNS ({columns})) AS r")
}

/// Whether `query` plans as the fused count.
fn is_counted(query: &str) -> bool {
    [false, true].into_iter().all(|strict| {
        plan(query, strict)
            .to_dot_graph()
            .contains("EvalGraphCount")
    })
}

#[track_caller]
fn same(counted: &str, reference: &str, g: &Value) {
    assert!(is_counted(counted), "{counted} is not counted");
    assert!(!is_counted(reference), "{reference} is counted");
    for strict in [false, true] {
        let (_, used) = outcome(reference, strict, g, usize::MAX);
        assert!(used > 0, "{reference}");
        for limit in (0..=used + 1).chain([usize::MAX]) {
            let a = outcome(counted, strict, g, limit);
            let b = outcome(reference, strict, g, limit);
            assert_eq!(
                a, b,
                "strict {strict} at limit {limit}:\n  {counted}\n  {reference}"
            );
        }
    }
}

const PATTERNS: &[&str] = &[
    "(a) -[:E]-> (m) -[:E]-> (b)",
    "(a) -[:E]-> (m:A WHERE m.w < 50) -[:E]-> (b)",
    "(a) -[:E]-> (b)",
    "(a) -[:F]-> (b)",
    "(a) <-[:E]- (b)",
    "(a) ~[e]~ (b)",
    "(a) -[e]- (b)",
    "(a) -[e]-> (b)",
    "(a) -[:Nope]-> (b)",
    "(a) -[:E|F]-> (b)",
    "(a) -[:E]-> (a)",
    "(a) -[e]-> (m) -[e]-> (b)",
    "TRAIL (a) -[:E]-> (m) -[:E]-> (b)",
    "ACYCLIC (a) -[:E]-> (m) -[:E]-> (b)",
    "SIMPLE (a) -[:E]-> (m) -[:E]-> (a)",
    "(a) -[:E]-> (m) -[e:E WHERE e.w > 10]-> (b)",
    "(a) -[:E]-> (m) -[:E]-> (b:A)",
    "(a) -[:E]-> (m) -[:E]-> (b WHERE b.w > 20)",
    "((a) -[:E]-> (m) WHERE a.w < m.w) -[:E]-> (b)",
    "(a) -[:E]-> (m), (m) -[:F]-> (b)",
    "WALK (a WHERE a.w < 30) -[:E]->{1,3} (b)",
    "TRAIL (a WHERE a.w < 30) -[:E]->{1,3} (b)",
    "(a WHERE a.id < 5)",
    "(a WHERE a.id < 5) -[:E]-> (b)",
];

#[test]
fn counting_gives_what_building_rows_gives() {
    let g = graph();
    for pattern in PATTERNS {
        same(
            &count(pattern, "1 AS k"),
            &count(pattern, "ELEMENT_ID(a) AS k"),
            &g,
        );
    }
}

#[test]
fn several_counts_and_columns() {
    let g = graph();
    let pattern = "(a) -[:E]-> (m) -[:E]-> (b)";
    let query = |columns: &str| {
        format!(
            "SELECT COUNT(*) AS n, COUNT(1) AS c FROM GRAPH_TABLE (g MATCH {pattern} \
             COLUMNS ({columns})) AS r"
        )
    };
    same(&query("1 AS k, 'x' AS s"), &query("ELEMENT_ID(a) AS k"), &g);
}

#[test]
fn a_value_that_is_not_a_graph() {
    let query = count("(a) -[:E]-> (b)", "1 AS k");
    assert!(is_counted(&query));
    for g in [Value::from(3), Value::Null, Value::Missing] {
        for strict in [false, true] {
            let reference = count("(a) -[:E]-> (b)", "ELEMENT_ID(a) AS k");
            assert_eq!(
                outcome(&query, strict, &g, usize::MAX),
                outcome(&reference, strict, &g, usize::MAX),
                "{g:?}, strict {strict}"
            );
        }
    }
}

#[test]
fn other_shapes_are_not_counted() {
    let pattern = "(a) -[:E]-> (b)";
    let table = format!("GRAPH_TABLE (g MATCH {pattern} COLUMNS (1 AS k)) AS r");
    for query in [
        format!("SELECT COUNT(DISTINCT 1) AS n FROM {table}"),
        format!("SELECT COUNT(r.k) AS n FROM {table}"),
        format!("SELECT COUNT(NULL) AS n FROM {table}"),
        format!("SELECT SUM(1) AS n FROM {table}"),
        format!("SELECT r.k, COUNT(*) AS n FROM {table} GROUP BY r.k"),
        format!("SELECT COUNT(*) AS n FROM {table} WHERE r.k = 1"),
        format!("SELECT * FROM {table}"),
        count(pattern, "a.id AS k"),
    ] {
        assert!(!is_counted(&query), "{query}");
    }
}

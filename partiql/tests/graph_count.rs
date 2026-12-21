//! A `COUNT(*)` over a `GRAPH_TABLE` with literal columns counts its matches instead of building
//! a row for each. These tests check that it gives what building the rows gives, at every
//! budget.
//!
//! Each case runs the counted query and a reference query with an `ELEMENT_ID(a) || ''` column,
//! which raises no error and does no work but is not a column the planner proves cannot fail,
//! so its rows are built. At every budget from 0 to one past the work the reference uses, in
//! both modes, the results, the recorded errors and the work used must be equal.
//!
//! A two-step series from every node with nothing tested but the middle node's label is counted
//! per middle node, and charges the work it does: three units per node. For those the results
//! and errors are equal at every budget that fits that work, and below it the count stops with
//! the budget error at the same budget.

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

/// One edge of [`graph`]: its source, its destination, its labels and its direction.
type TestEdge = (usize, usize, &'static [&'static str], EdgeDirection);

/// The 130 edges of [`graph`].
fn edges() -> Vec<TestEdge> {
    let mut edges = vec![];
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
        edges.push((src, dst, labels, direction));
    }
    edges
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
    for (k, (src, dst, labels, direction)) in edges().into_iter().enumerate() {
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

/// The nodes of [`graph`] that a directed `E` edge points to, which `(a) -[:E]-> (m)` reaches.
fn reached_by_e() -> Vec<usize> {
    let mut reached: Vec<usize> = edges()
        .into_iter()
        .filter(|(_, _, labels, dir)| labels.contains(&"E") && *dir == EdgeDirection::Directed)
        .map(|(_, dst, _, _)| dst)
        .collect();
    reached.sort_unstable();
    reached.dedup();
    reached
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

/// Whether `query` plans as the fused count in `strict` mode.
fn is_counted_in(query: &str, strict: bool) -> bool {
    plan(query, strict)
        .to_dot_graph()
        .contains("EvalGraphCount")
}

/// Whether `query` plans as the fused count in both modes.
fn is_counted(query: &str) -> bool {
    [false, true]
        .into_iter()
        .all(|strict| is_counted_in(query, strict))
}

/// The column of a reference query, which is not counted.
const REFERENCE: &str = "ELEMENT_ID(a) || '' AS reference";

#[track_caller]
fn same(counted: &str, reference: &str, g: &Value) {
    same_in(counted, reference, g, &[false, true]);
}

#[track_caller]
fn same_in(counted: &str, reference: &str, g: &Value, modes: &[bool]) {
    for &strict in modes {
        assert!(is_counted_in(counted, strict), "{counted} is not counted");
        assert!(!is_counted_in(reference, strict), "{reference} is counted");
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

/// The nodes of [`graph`]: a factored count charges three units for each.
const NODES: usize = 40;

/// Checks a count whose middle node is factored: it plans as a count, and at every budget its
/// result and errors are the reference's when the budget fits its work of three units per
/// node, and the budget error at that budget otherwise.
#[track_caller]
fn factored(counted: &str, reference: &str, g: &Value) {
    factored_in(counted, reference, g, &[false, true], 3 * NODES);
}

/// [`factored`] in `modes`, with a work of `work` units.
#[track_caller]
fn factored_in(counted: &str, reference: &str, g: &Value, modes: &[bool], work: usize) {
    for &strict in modes {
        assert!(is_counted_in(counted, strict), "{counted} is not counted");
        assert!(!is_counted_in(reference, strict), "{reference} is counted");
        let (expected, _) = outcome(reference, strict, g, usize::MAX);
        assert_eq!(
            outcome(counted, strict, g, usize::MAX),
            (expected.clone(), work)
        );
        for limit in 0..=work {
            let (result, _) = outcome(counted, strict, g, limit);
            if limit < work {
                let (failed, _) = outcome(reference, strict, g, limit);
                assert!(failed.is_err(), "{reference} at {limit}");
                assert_eq!(
                    result, failed,
                    "strict {strict} at limit {limit}: {counted}"
                );
            } else {
                assert_eq!(
                    result, expected,
                    "strict {strict} at limit {limit}: {counted}"
                );
            }
        }
    }
}

/// Two-step series from every node with nothing tested but the middle node's label.
const FACTORED: &[&str] = &[
    "(a) -[:E]-> (m) -[:E]-> (b)",
    "(a) -[:E]-> (m:A) -[:E]-> (b)",
    "(a) -[:E]-> (m:!A) -[]-> (b)",
    "(a) <-[:F]- (m) ~[]~ (b)",
    "(a) ~[:E]~ (m) <-[:E]- (b)",
    "(a) -[e]-> (m) -[f:E]-> (b)",
];

#[test]
fn a_factored_middle_node_charges_its_work() {
    let g = graph();
    for pattern in FACTORED {
        factored(&count(pattern, "1 AS k"), &count(pattern, REFERENCE), &g);
    }
}

/// The variables `a`, `m` and `b`: each WHERE costs three units.
const WHERE_UNITS: usize = 3;

#[test]
fn a_factored_middle_node_tests_its_where_once_per_node() {
    // The WHERE is evaluated once at each middle node that a step reaches and its label admits,
    // for three units, on top of three units per node.
    let g = graph();
    let reached = reached_by_e();
    let a_nodes = reached.iter().filter(|m| *m % 2 == 0).count();
    for (pattern, tested) in [
        ("(a) -[:E]-> (m:A WHERE m.w < 50) -[:E]-> (b)", a_nodes),
        (
            "(a) -[:E]-> (m:A WHERE m.w < 50 AND m.id > 3) -[:E]-> (b)",
            a_nodes,
        ),
        ("(a) -[:E]-> (m:A WHERE m.w < 50) -[]-> (b)", a_nodes),
        (
            "(a) -[:E]-> (m WHERE ELEMENT_ID(m) < 'n5') -[:E]-> (b)",
            reached.len(),
        ),
        (
            "(a) -[:E]-> (m WHERE m IS LABELED A) -[:E]-> (b)",
            reached.len(),
        ),
    ] {
        factored_in(
            &count(pattern, "1 AS k"),
            &count(pattern, REFERENCE),
            &g,
            &[false, true],
            3 * NODES + WHERE_UNITS * tested,
        );
    }
    // Node 7 has no payload and a step reaches it. In permissive mode `m.w` is MISSING there,
    // with no error, so the count is factored. In strict mode it is an error, so the WHERE is
    // matched path by path and records its error as often as building the rows does.
    assert!(reached.contains(&7));
    let pattern = "(a) -[:E]-> (m WHERE m.w < 50) -[:E]-> (b)";
    let (counted, reference) = (count(pattern, "1 AS k"), count(pattern, REFERENCE));
    factored_in(
        &counted,
        &reference,
        &g,
        &[false],
        3 * NODES + WHERE_UNITS * reached.len(),
    );
    same_in(&counted, &reference, &g, &[true]);
}

const PATTERNS: &[&str] = &[
    "(a:A) -[:E]-> (m) -[:E]-> (b)",
    "(a WHERE a.w < 50) -[:E]-> (m) -[:E]-> (b)",
    "(a) -[:E]-> (m) -[:E]-> (b) -[:E]-> (c)",
    "(a) -[:E|F]-> (m) -[:E]-> (b)",
    "(a) -[:E]-> (m) -[:E]-> (a)",
    // A label the graph does not have matches nothing, and is not factored.
    "(a) -[:Nope]-> (m) -[:E]-> (b)",
    "(a) -[]-> (m) -[:Nope]-> (b)",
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
        same(&count(pattern, "1 AS k"), &count(pattern, REFERENCE), &g);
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
    factored(&query("1 AS k, 'x' AS s"), &query(REFERENCE), &g);
    let pattern = "(a:A) -[:E]-> (m) -[:E]-> (b)";
    let query = |columns: &str| {
        format!(
            "SELECT COUNT(*) AS n, COUNT(1) AS c FROM GRAPH_TABLE (g MATCH {pattern} \
             COLUMNS ({columns})) AS r"
        )
    };
    same(&query("1 AS k, 'x' AS s"), &query(REFERENCE), &g);
}

#[test]
fn a_value_that_is_not_a_graph() {
    let query = count("(a) -[:E]-> (b)", "1 AS k");
    assert!(is_counted(&query));
    for g in [Value::from(3), Value::Null, Value::Missing] {
        for strict in [false, true] {
            let reference = count("(a) -[:E]-> (b)", REFERENCE);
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
        count(pattern, "a.id + 1 AS k"),
        count(pattern, "ELEMENT_ID(a) || '' AS k"),
        count(pattern, "PATH_LENGTH(p) AS k").replace("MATCH ", "MATCH p = "),
        count(pattern, "a.w[ELEMENT_ID(a)] AS k"),
        count(pattern, "(SELECT VALUE 1 FROM << 1 >>) AS k"),
        // A group variable is a list, which an element function does not take.
        count("(a) -[:E]->{1,2} (b)", "ELEMENT_ID(a) AS k"),
    ] {
        assert!(!is_counted(&query), "{query}");
    }
}

#[test]
fn columns_that_cannot_fail_are_counted() {
    let g = graph();
    for columns in [
        "ELEMENT_ID(a) AS k",
        "ELEMENT_ID(b) AS k, a IS LABELED A AS l, PROPERTY_EXISTS(b, w) AS p",
    ] {
        for pattern in [
            "(a) -[:E]-> (b)",
            "(a WHERE a.w > 30) -[:F]-> (m) <-[:E]- (b)",
        ] {
            same(
                &count(pattern, columns),
                &count(pattern, &format!("{columns}, {REFERENCE}")),
                &g,
            );
        }
        let pattern = "(a) -[:E]-> (m) -[:E]-> (b)";
        factored(
            &count(pattern, columns),
            &count(pattern, &format!("{columns}, {REFERENCE}")),
            &g,
        );
    }
    // An element function counts over joined path patterns, whose variables are singletons.
    let pattern = "(a) -[:E]-> (m), (m) -[:F]-> (b)";
    same(
        &count(pattern, "ELEMENT_ID(b) AS k"),
        &count(pattern, REFERENCE),
        &g,
    );
}

#[test]
fn a_property_column_is_counted_in_permissive_mode_only() {
    // Node 7 has no payload, so in strict mode `a.id` is an error and the rows are built.
    let g = graph();
    for columns in ["a.id AS k", "a.w AS w, b.id AS i", "a.nope.deeper[0] AS x"] {
        let counted = count("(a) -[:E]-> (b)", columns);
        assert!(!is_counted_in(&counted, true), "{counted}");
        same_in(
            &counted,
            &count("(a) -[:E]-> (b)", &format!("{columns}, {REFERENCE}")),
            &g,
            &[false],
        );
    }
    let strict = outcome(&count("(a) -[:E]-> (b)", "a.id AS k"), true, &g, usize::MAX);
    assert!(strict.0.is_err(), "{strict:?}");
}

#[test]
fn a_count_in_a_correlated_subquery() {
    // A subquery plans the same way, so its count is fused too, and the pattern's WHERE reads
    // the enclosing row.
    let g = graph();
    let query = |columns: &str| {
        format!(
            "SELECT x.t, (SELECT COUNT(*) AS n FROM GRAPH_TABLE (g MATCH (a WHERE a.w < x.t) \
             -[:E]-> (b) COLUMNS ({columns})) AS r) AS c FROM <<{{'t': 30}}, {{'t': 70}}>> AS x"
        )
    };
    same(&query("1 AS k"), &query(REFERENCE), &g);
}

/// A query over [`graph`] inside a row of the enclosing query, `x`, with `t` equal to 1.
fn in_row(query: &str) -> String {
    format!("SELECT x.t, ({query}) AS c FROM <<{{'t': 1}}>> AS x")
}

/// Node WHERE clauses that read only their node, in patterns that are not factored. Each `{w}`
/// is replaced by the WHERE.
const KEPT: &[(&str, &str)] = &[
    ("(a:A) -[:E]-> (m WHERE {w}) -[:E]-> (b)", "m.w < 50"),
    (
        "(a) -[:E]-> (m WHERE {w}) -[:E]-> (b) -[:E]-> (c)",
        "m.id > 5",
    ),
    (
        "(a) -[:E]-> (m WHERE {w}) -[:E]-> (b WHERE b.w > 20)",
        "m.w < 50",
    ),
    (
        "TRAIL (a) -[:E]-> (m WHERE {w}) -[:E]-> (b)",
        "m.w BETWEEN 10 AND 60",
    ),
    ("(a) -[:E|F]-> (m WHERE {w}) -[:E]-> (b)", "NOT (m.w < 50)"),
    ("(a) -[]-> (m WHERE {w}) -[]- (b)", "m.w IS NOT NULL"),
    ("(a WHERE a.w < 60) -[:E]-> (m WHERE {w})", "m.id > 10"),
    (
        "WALK (a WHERE a.w < 30) -[:E]->{1,3} (b WHERE {w})",
        "b.w < 50",
    ),
    ("(a) -[:E]-> (m WHERE {w}), (m) -[:F]-> (b)", "m.w < 50"),
    (
        "(a:B) -[:E]-> (m WHERE {w}) -[:E]-> (b)",
        "ELEMENT_ID(m) || '' < 'n3'",
    ),
];

/// A node WHERE that reads only its node is evaluated once per node where it records no
/// error, and its result is kept. The reference WHERE also reads the enclosing row, so it is
/// evaluated at every test. Both charge the same work at every test, so the results, the errors
/// and the work are equal at every budget, in both modes, whether the rows are built or
/// counted. Node 7 has no payload, so in strict mode most of these WHEREs record errors.
///
/// It guards the rule that a kept result is read only while the context holds no error: in
/// strict mode an operator gives MISSING once its context holds an error, so without the rule
/// the kept WHERE matches more paths after node 7's error than the reference does. The planner
/// unit test checks that each WHERE here is one the planner keeps.
#[test]
fn a_node_where_kept_per_node_gives_what_testing_it_each_time_gives() {
    let g = graph();
    for (pattern, w) in KEPT {
        let kept = pattern.replace("{w}", w);
        let reference = pattern.replace("{w}", &format!("({w}) AND x.t = 1"));
        for columns in ["1 AS k", REFERENCE] {
            let (kept, reference) = (
                in_row(&count(&kept, columns)),
                in_row(&count(&reference, columns)),
            );
            for strict in [false, true] {
                let (_, used) = outcome(&reference, strict, &g, usize::MAX);
                assert!(used > 0, "{reference}");
                for limit in (0..=used + 1).chain([usize::MAX]) {
                    assert_eq!(
                        outcome(&kept, strict, &g, limit),
                        outcome(&reference, strict, &g, limit),
                        "strict {strict} at limit {limit}:\n  {kept}\n  {reference}"
                    );
                }
            }
        }
    }
}

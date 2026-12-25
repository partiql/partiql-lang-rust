//! A `COUNT(*)` over a `GRAPH_TABLE` with literal columns counts its matches instead of building
//! a row for each. These tests check that it gives what building the rows gives, at every
//! budget.
//!
//! Each case runs the counted query and a reference query with an `ELEMENT_ID(a) || ''` column,
//! which raises no error and does no work but is not a column the planner proves cannot fail,
//! so its rows are built. At every budget from 0 to one past the work the reference uses, in
//! both modes, the results, the recorded errors and the work used must be equal.
//!
//! Three counts replace matching, and charge the work they do, not the work of the paths they
//! count. A node pattern with no WHERE, and one step with nothing tested but its edge's label,
//! read the graph's counts of its elements by label, for one unit per group. A last step with
//! nothing to test is counted per path it extends, for one unit each: the step count it reads.
//! A two-step series from every node with nothing tested but the middle node's label is counted
//! per middle node, for three units per node. For those the results and errors are the
//! reference's at every budget that fits that work, the work used is that charge, and below it
//! the count stops with the budget error at that budget.

use std::any::Any;
use std::borrow::Cow;
use std::collections::HashSet;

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
    fn session_binding<'a>(&'a self, name: &BindingsName<'_>) -> Option<Cow<'a, Value>> {
        self.inner.session_binding(name)
    }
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
    graph_with(|i| match i {
        7 => None,
        11 => Some(Value::from(tuple![("id", "eleven"), ("w", i)])),
        _ => Some(Value::from(tuple![("id", i), ("w", (i * 37) % 100)])),
    })
}

/// [`graph`] with `{id, w}` on every node, so no WHERE of these tests raises an error in
/// strict mode.
fn clean_graph() -> Value {
    graph_with(|i| Some(Value::from(tuple![("id", i), ("w", (i * 37) % 100)])))
}

/// [`graph`]'s nodes and edges, with `payload(i)` on node `i`.
fn graph_with(payload: impl Fn(i64) -> Option<Value>) -> Value {
    let mut g = GraphBuilder::new();
    for i in 0..40i64 {
        let label = if i % 2 == 0 { "A" } else { "B" };
        g = g.node(format!("n{i}"), [label], payload(i));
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

/// The sum of every integer field named `n` in `value`, at any depth: the count of a query.
fn rows_of(value: &Value) -> usize {
    match value {
        Value::Bag(b) => b.iter().map(rows_of).sum(),
        Value::List(l) => l.iter().map(rows_of).sum(),
        Value::Tuple(t) => t
            .pairs()
            .map(|(name, v)| match v {
                Value::Integer(i) if name == "n" => usize::try_from(*i).expect("a count"),
                _ => rows_of(v),
            })
            .sum(),
        _ => 0,
    }
}

/// Checks a count whose last step of `steps` is counted per path. `prefix` is the reference
/// query without the last step. Building the rows charges one unit for each step the last step
/// reads and `steps` for each path it keeps, and the count replaces that with one unit for each
/// path it extends, a row of `prefix`. At every budget the count gives the reference's result
/// and errors when the budget fits that work, and the budget error at that budget otherwise.
#[track_caller]
fn last_counted(
    counted: &str,
    reference: &str,
    prefix: &str,
    steps: usize,
    g: &Value,
    modes: &[bool],
) {
    for &strict in modes {
        assert!(is_counted_in(counted, strict), "{counted} is not counted");
        assert!(!is_counted_in(reference, strict), "{reference} is counted");
        let (expected, reference_work) = outcome(reference, strict, g, usize::MAX);
        let (result, used) = outcome(counted, strict, g, usize::MAX);
        assert_eq!(result, expected, "strict {strict}: {counted}");
        let work = match (&expected, outcome(prefix, strict, g, usize::MAX).0) {
            (Ok(rows), Ok(prefix_rows)) => {
                let work = reference_work - (steps + 1) * rows_of(rows) + rows_of(&prefix_rows);
                assert_eq!(used, work, "strict {strict}: {counted}");
                work
            }
            // An error in strict mode leaves no rows to read, so the work is checked only
            // through the budget below. `clean_graph` checks it in strict mode.
            _ => used,
        };
        for limit in 0..=work + 1 {
            within_budget(counted, reference, strict, g, limit, work, &expected);
        }
    }
}

/// [`last_counted`] for [`count`] of `pattern` and `prefix` in both modes, with
/// [`REFERENCE`] added to `columns` for the reference. The prefix has only [`REFERENCE`], since
/// it may not declare every variable `columns` reads.
#[track_caller]
fn last_counted_pattern(pattern: &str, prefix: &str, columns: &str, g: &Value) {
    let reference = format!("{columns}, {REFERENCE}");
    last_counted(
        &count(pattern, columns),
        &count(pattern, &reference),
        &count(prefix, REFERENCE),
        pattern.matches('[').count(),
        g,
        &[false, true],
    );
}

/// Checks `counted` at `limit`: the reference's `expected` result when the limit fits `work`,
/// and otherwise the reference's budget error, or the budget error at `limit` where the
/// reference fits.
#[track_caller]
fn within_budget(
    counted: &str,
    reference: &str,
    strict: bool,
    g: &Value,
    limit: usize,
    work: usize,
    expected: &Result<Value, Vec<String>>,
) {
    let (result, used) = outcome(counted, strict, g, limit);
    if limit >= work {
        assert_eq!(
            (&result, used),
            (expected, work),
            "strict {strict} at limit {limit}: {counted}"
        );
        return;
    }
    let errors = result.expect_err("over the budget");
    let (failed, reference_used) = outcome(reference, strict, g, limit);
    if reference_used > limit {
        assert_eq!(
            Err(errors),
            failed,
            "strict {strict} at limit {limit}: {counted}"
        );
    } else {
        // On a sparse graph the count can charge more than matching.
        assert!(
            errors
                .iter()
                .any(|e| e.contains(&format!("limit of {limit} "))),
            "strict {strict} at limit {limit}: {counted}: {errors:?}"
        );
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
        for limit in 0..=work + 1 {
            within_budget(counted, reference, strict, g, limit, work, &expected);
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
    // matched path by path and records its error as often as building the rows does, and only
    // the last step is counted.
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
    let prefix = count("(a) -[:E]-> (m WHERE m.w < 50)", REFERENCE);
    last_counted(&counted, &reference, &prefix, 2, &g, &[true]);
}

/// Patterns whose last step is counted per path, each with the pattern up to that step.
const LAST_COUNTED: &[(&str, &str)] = &[
    ("(a:A) -[:E]-> (m) -[:E]-> (b)", "(a:A) -[:E]-> (m)"),
    (
        "(a WHERE a.w < 50) -[:E]-> (m) -[:E]-> (b)",
        "(a WHERE a.w < 50) -[:E]-> (m)",
    ),
    (
        "(a) -[:E]-> (m) -[:E]-> (b) -[:E]-> (c)",
        "(a) -[:E]-> (m) -[:E]-> (b)",
    ),
    ("(a) -[:E|F]-> (m) -[:E]-> (b)", "(a) -[:E|F]-> (m)"),
    ("(a:A) -[:E]-> (b)", "(a:A)"),
    ("(a:A) -[:F]-> (b)", "(a:A)"),
    ("(a:A) <-[:E]- (b)", "(a:A)"),
    ("(a:A) ~[e]~ (b)", "(a:A)"),
    ("(a:A) -[e]-> (b)", "(a:A)"),
    ("(a WHERE a.id < 5) -[:E]-> (b)", "(a WHERE a.id < 5)"),
];

#[test]
fn a_counted_last_step_charges_one_unit_per_path() {
    for g in [graph(), clean_graph()] {
        for (pattern, prefix) in LAST_COUNTED {
            last_counted_pattern(pattern, prefix, "1 AS k", &g);
        }
    }
}

/// A graph with what [`graph`] may lack: a node and an edge with no label, a node with two
/// labels, and self-loops and parallel edges in both directions. Its nodes have four lists of
/// labels, and its edges five of labels, direction and whether they are self-loops.
fn shapes() -> Value {
    let g = GraphBuilder::new()
        .node("a", ["A"], None)
        .node("b", ["B"], None)
        .node("ab", ["A", "B"], None)
        .node("none", Vec::<String>::new(), None)
        .node("a2", ["A"], None);
    let directed = EdgeDirection::Directed;
    let undirected = EdgeDirection::Undirected;
    let edges: &[(&str, &str, &[&str], EdgeDirection)] = &[
        ("a", "b", &["E"], directed),
        ("a", "b", &["E"], directed),
        ("b", "a", &["E"], directed),
        ("a", "a", &["E"], directed),
        ("a", "ab", &["E", "F"], undirected),
        ("ab", "a", &["E", "F"], undirected),
        ("ab", "ab", &["F"], undirected),
        ("none", "b", &[], directed),
    ];
    let g = edges
        .iter()
        .enumerate()
        .fold(g, |g, (i, (from, to, labels, direction))| {
            let labels = labels.iter().copied();
            g.edge(format!("{i}"), *from, *to, labels, None, *direction)
        });
    Value::from(Graph::from(g.build().expect("graph")))
}

/// Every label test and direction, over a graph that keeps counts by label. The reference
/// matches each path.
#[test]
fn elements_counted_by_label_are_the_matches() {
    let groups: HashSet<_> = edges()
        .into_iter()
        .map(|(from, to, labels, direction)| (labels, direction, from == to))
        .collect();
    for (g, node_groups, edge_groups) in [(graph(), 2, groups.len()), (shapes(), 4, 5)] {
        for label in ["", ":A", ":Nope", ":A|B", ":A&B", ":!A", ":%", ":!%"] {
            let pattern = format!("(a{label})");
            factored_in(
                &count(&pattern, "1 AS k"),
                &count(&pattern, REFERENCE),
                &g,
                &[false, true],
                node_groups,
            );
        }
        for label in ["", ":E", ":Nope", ":E|F", ":E&F", ":!E", ":%", ":!%"] {
            for (left, right) in [
                ("-", "->"),
                ("<-", "-"),
                ("~", "~"),
                ("<~", "~"),
                ("~", "~>"),
                ("<-", "->"),
                ("-", "-"),
            ] {
                let pattern = format!("(a) {left}[e{label}]{right} (b)");
                factored_in(
                    &count(&pattern, "1 AS k"),
                    &count(&pattern, REFERENCE),
                    &g,
                    &[false, true],
                    edge_groups,
                );
            }
        }
    }
}

/// `(g MATCH ...)` and `GRAPH_TABLE` count the same way: their results, errors and work are
/// equal at every budget.
#[test]
fn a_match_expression_is_counted_as_a_graph_table() {
    let g = graph();
    let last_counted = LAST_COUNTED.iter().map(|(pattern, _)| pattern);
    let one = ["(a)", "(a:A)", "(a) -[:E]-> (b)", "(a) -[e]- (b)"];
    for pattern in PATTERNS
        .iter()
        .chain(FACTORED)
        .chain(last_counted)
        .chain(&one)
    {
        let table = count(pattern, "1 AS k");
        let expression = format!("SELECT COUNT(*) AS n FROM (g MATCH {pattern}) AS r");
        for strict in [false, true] {
            assert!(is_counted_in(&expression, strict), "{expression}");
            let (_, used) = outcome(&table, strict, &g, usize::MAX);
            for limit in [0, used / 2, used.saturating_sub(1), used, usize::MAX] {
                assert_eq!(
                    outcome(&expression, strict, &g, limit),
                    outcome(&table, strict, &g, limit),
                    "strict {strict} at limit {limit}: {expression}"
                );
            }
        }
    }
}

/// Patterns that match as building rows does, with the same work.
const PATTERNS: &[&str] = &[
    "(a) -[:E]-> (m) -[:E]-> (a)",
    // A label the graph does not have matches nothing, and is not factored.
    "(a) -[:Nope]-> (m) -[:E]-> (b)",
    "(a) -[]-> (m) -[:Nope]-> (b)",
    "(a:A) -[e]- (b)",
    "(a:A) -[:Nope]-> (b)",
    "(a:A) -[:E|F]-> (b)",
    "(a) -[:E]-> (b:A)",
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
    "(a WHERE a.id < 5)",
    "(a:A WHERE a.w < 50)",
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
    let query = |pattern: &str, columns: &str| {
        format!(
            "SELECT COUNT(*) AS n, COUNT(1) AS c FROM GRAPH_TABLE (g MATCH {pattern} \
             COLUMNS ({columns})) AS r"
        )
    };
    let (pattern, prefix) = ("(a:A) -[:E]-> (m) -[:E]-> (b)", "(a:A) -[:E]-> (m)");
    last_counted(
        &query(pattern, "1 AS k, 'x' AS s"),
        &query(pattern, REFERENCE),
        &query(prefix, REFERENCE),
        2,
        &g,
        &[false, true],
    );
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
        for (pattern, prefix) in [
            ("(a:A) -[:E]-> (b)", "(a:A)"),
            (
                "(a WHERE a.w > 30) -[:F]-> (m) <-[:E]- (b)",
                "(a WHERE a.w > 30) -[:F]-> (m)",
            ),
        ] {
            last_counted_pattern(pattern, prefix, columns, &g);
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
        let counted = count("(a:B) -[:E]-> (b)", columns);
        assert!(!is_counted_in(&counted, true), "{counted}");
        let reference = format!("{columns}, {REFERENCE}");
        last_counted(
            &counted,
            &count("(a:B) -[:E]-> (b)", &reference),
            &count("(a:B)", &reference),
            1,
            &g,
            &[false],
        );
    }
    let strict = outcome(
        &count("(a:B) -[:E]-> (b)", "a.id AS k"),
        true,
        &g,
        usize::MAX,
    );
    assert!(strict.0.is_err(), "{strict:?}");
}

#[test]
fn a_count_in_a_correlated_subquery() {
    // A subquery plans the same way, so its count is fused too, and the pattern's WHERE reads
    // the enclosing row. The subquery's one value is the column `n`, which the work reads.
    let g = graph();
    let query = |step: &str, columns: &str| {
        format!(
            "SELECT x.t, (SELECT COUNT(*) AS n FROM GRAPH_TABLE (g MATCH (a WHERE a.w < x.t) \
             {step} COLUMNS ({columns})) AS r) AS n FROM <<{{'t': 30}}, {{'t': 70}}>> AS x"
        )
    };
    last_counted(
        &query("-[:E]-> (b)", "1 AS k"),
        &query("-[:E]-> (b)", REFERENCE),
        &query("", REFERENCE),
        1,
        &g,
        &[false, true],
    );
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
/// the kept WHERE matches more paths after node 7's error than the reference does. That keeping
/// takes effect end to end is shown by `a_factored_middle_node_tests_its_where_once_per_node`,
/// whose work counts one WHERE per middle node only when the host answers it from the table.
/// The planner's unit test checks the operator forms used here.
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

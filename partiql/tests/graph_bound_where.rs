//! A `WHERE` over a path that only compares properties is tested as soon as its variables are
//! bound, and a variable used twice is reached from the end with fewer edges. These tests check
//! that both give what matching whole paths and then testing them gives.
//!
//! Each `WHERE` runs beside a reference with `AND TRUE`, which the matcher evaluates on whole
//! paths. The rows, their order and the errors must be equal in both modes and on both engines, at
//! every budget that is enough for the reference, and the work used must not be more.

mod vm_runner;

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

/// The rows of a query in order, or its errors, and the graph work it used.
type Outcome = (Result<Vec<Value>, Vec<String>>, usize);

fn eval(graph: &Value, strict: bool, limit: usize, query: &str) -> Outcome {
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = Parser::default().parse(query).expect("parse");
    let logical = LogicalPlanner::new(&catalog as &dyn SharedCatalog)
        .lower(&parsed)
        .expect("lower");
    let mode = match strict {
        true => EvaluationMode::Strict,
        false => EvaluationMode::Permissive,
    };
    let plan = EvaluatorPlanner::new(mode, &catalog)
        .compile(&logical)
        .expect("plan");
    let sys = SystemContext {
        now: DateTime::from_system_now_utc(),
    };
    let bindings = MapBindings::from(tuple![("g", graph.clone())]);
    let ctx = WorkContext {
        inner: BasicContext::new(bindings, sys).with_max_graph_bindings(limit),
        work: GraphWork::new(limit),
    };
    let rows = plan
        .execute(&ctx)
        .map(|e| match e.result {
            Value::Bag(rows) => rows.iter().cloned().collect(),
            other => vec![other],
        })
        .map_err(|e| e.errors.iter().map(|e| format!("{e:?}")).collect());
    (rows, ctx.work.used())
}

fn vm(graph: &Value, strict: bool, limit: usize, query: &str) -> Outcome {
    let mut rows = vec![];
    let (outcome, used) =
        vm_runner::run_vm_rows(graph, strict, limit, query, &mut |row| rows.push(row));
    (outcome.map(|_| rows).map_err(|e| vec![e]), used)
}

/// A graph of `nodes` nodes and `edges` edges from `seed`, small enough for parallel edges and
/// self-loops, of which one in four edges is undirected. Every element has an integer `n` and a
/// string `s`, except one in `odd`, if any, which has no payload, no `n`, or a NULL, string or
/// decimal one.
fn graph(seed: u64, nodes: usize, edges: usize, odd: Option<u64>) -> Value {
    let mut x = seed;
    let mut next = move |below: u64| {
        x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = x;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) % below
    };
    let payload = |next: &mut dyn FnMut(u64) -> u64| {
        let (n, s) = (next(9) as i64, ["a", "b", ""][next(3) as usize]);
        if odd.is_none_or(|odd| next(odd) > 0) {
            return Some(Value::from(tuple![("n", n), ("s", s)]));
        }
        Some(Value::from(match next(5) {
            0 => return None,
            1 => tuple![("s", s)],
            2 => tuple![("n", Value::Null), ("s", s)],
            3 => tuple![("n", s), ("s", s)],
            _ => tuple![
                ("n", Value::from(rust_decimal::Decimal::new(n, 0))),
                ("s", s)
            ],
        }))
    };
    let mut g = GraphBuilder::new();
    for i in 0..nodes {
        let label = ["A", "B"][next(2) as usize];
        g = g.node(format!("n{i}"), [label], payload(&mut next));
    }
    for i in 0..edges {
        let (from, to) = (next(nodes as u64), next(nodes as u64));
        let labels: &[&str] = [&["E"][..], &["E", "F"], &["F"]][next(3) as usize];
        let direction = match next(4) {
            0 => EdgeDirection::Undirected,
            _ => EdgeDirection::Directed,
        };
        g = g.edge(
            format!("e{i}"),
            format!("n{from}"),
            format!("n{to}"),
            labels.iter().copied(),
            payload(&mut next),
            direction,
        );
    }
    Value::from(Graph::from(g.build().expect("graph")))
}

/// The queries over `pattern` that the matcher counts, counts per group, and builds rows for.
fn queries(pattern: &str) -> [String; 4] {
    let from = |columns: &str| format!("GRAPH_TABLE (g MATCH {pattern} COLUMNS ({columns})) AS r");
    [
        format!("SELECT COUNT(*) AS c FROM {}", from("1 AS k")),
        format!("SELECT COUNT(*) AS c FROM (g MATCH {pattern}) AS r"),
        format!(
            "SELECT x, COUNT(*) AS c FROM {} GROUP BY r.x AS x",
            from("ELEMENT_ID(b) AS x")
        ),
        format!(
            "SELECT r.x, r.y, r.b FROM {}",
            from("ELEMENT_ID(x) AS x, ELEMENT_ID(y) AS y, b.n + 0 AS b")
        ),
    ]
}

/// Checks `query` against `reference` as the module says. `equal_work` when both must charge the
/// same.
fn check(graph: &Value, query: &str, reference: &str, equal_work: bool) {
    for strict in [false, true] {
        for (engine, run) in [("eval", eval as fn(&_, _, _, &_) -> _), ("VM", vm)] {
            let at = |limit| format!("{engine}, strict {strict}, limit {limit}:\n{query}");
            let (rows, used): Outcome = run(graph, strict, usize::MAX, query);
            let (expected, most): Outcome = run(graph, strict, usize::MAX, reference);
            assert_eq!(rows, expected, "{}", at(usize::MAX));
            assert!(used <= most, "{used} > {most}: {}", at(usize::MAX));
            // An engine that stops at the first error has not done all of its work.
            assert!(
                used == most || !equal_work,
                "{used} < {most}: {}",
                at(usize::MAX)
            );
            for limit in [0, 1, most / 3, most / 2, most.saturating_sub(1), most] {
                let (rows, _) = run(graph, strict, limit, query);
                let (stopped, _) = run(graph, strict, limit, reference);
                if limit >= most {
                    assert_eq!(rows, stopped, "{}", at(limit));
                    continue;
                }
                // Both charge in different orders, so with less than the reference needs, a
                // query stops with some of the WHERE's errors, or finishes when it needs less.
                let stops = |outcome: &Result<_, Vec<String>>| match (outcome, &expected) {
                    (Err(errors), Err(all)) => {
                        let (_, before) = errors.split_last().expect("an error");
                        all.starts_with(before)
                    }
                    (Err(errors), Ok(_)) => {
                        let budget = ["LimitExceeded", "passed its limit"];
                        errors.len() == 1 && budget.iter().any(|b| errors[0].contains(b))
                    }
                    _ => false,
                };
                assert!(
                    stops(&rows) || (!equal_work && rows == expected) || rows == stopped,
                    "{rows:?}: {}",
                    at(limit)
                );
            }
        }
    }
}

/// Path patterns, and whether every variable of a WHERE over `x`, `y` and `b` is bound only at
/// their last step.
const PATTERNS: &[(&str, bool)] = &[
    ("(a) -[x:E]-> (m) -[y:E]-> (b)", true),
    ("(a:A) -[x:E]-> (m:B) <-[y]- (b)", true),
    ("(a) ~[x]~ (m) -[y:E|F]- (b:A)", true),
    ("(a) -[x]-> (m) -[y]-> (b) -[:E]-> (c)", false),
    ("(a) -[x]-> (m) -[y]-> (b) -[z]- (a)", false),
    ("(a) -[x]-> (m) -[y]-> (b) -[y]-> (c)", false),
    ("TRAIL (a) -[x]- (m) -[y]- (b) -[:F]-> (c)", false),
    ("ACYCLIC (a) -[x]-> (m) -[y]- (b)", true),
    // The step back reads the edges of either end, so a WHERE that waits must get them in order.
    ("(b) -[x]-> (m) -[y]-> (b)", true),
    // Two variables whose names differ only in case.
    ("(\"B\") -[x]-> (m) -[y]-> (b)", true),
    ("SIMPLE (a) -[x]- (m) -[y]- (b) -[:E]- (a)", false),
    // A WHERE of a step is evaluated for every path before the next step starts.
    ("(a) -[x WHERE x.n < 7]-> (m) -[y]-> (b)", true),
    ("(a WHERE a.n > 2) -[x]-> (m) -[y]-> (b)", true),
];

const WHERES: &[&str] = &[
    "x.n < y.n",
    "x.n = y.n",
    "x.n <> y.n",
    "b.n >= x.n AND x.s <> y.s",
    "x.s = y.s AND y.n < 5 AND 1 <= b.n",
    "x.s < 'b' AND y.n <> 'a'",
    "y.n = 'a'",
    "x.\"N\" = y.n",
    "x.\"n\" = y.N",
];

#[test]
fn a_comparison_tested_in_place_gives_what_the_where_gives() {
    let graphs = [
        (1, None),
        (2, None),
        (3, Some(40)),
        (4, Some(6)),
        (5, Some(2)),
    ];
    for (seed, odd) in graphs {
        let graph = graph(seed, 9, 26, odd);
        for (pattern, last) in PATTERNS {
            for w in WHERES {
                let tested = queries(&format!("{pattern} WHERE {w}"));
                let reference = queries(&format!("{pattern} WHERE {w} AND TRUE"));
                for (query, reference) in tested.iter().zip(&reference) {
                    check(&graph, query, reference, *last);
                }
            }
        }
    }
}

/// A variable that repeats is reached from either end. The reference names it twice and compares.
#[test]
fn a_bound_node_is_reached_from_the_end_with_fewer_edges() {
    for seed in 0..6 {
        let graph = graph(seed, 6, 40, None);
        for (pattern, twice) in [
            (
                "(a) -[x:E]-> (b) -[y:F]-> (a)",
                "(a) -[x:E]-> (b) -[y:F]-> (c)",
            ),
            ("(a) <-[x]- (b) <-[y:E]- (a)", "(a) <-[x]- (b) <-[y:E]- (c)"),
            ("(a) -[x]- (b) ~[y]~ (a:A)", "(a:A) -[x]- (b) ~[y]~ (c)"),
            ("(a) -[x]- (b) -[y]- (a)", "(a) -[x]- (b) -[y]- (c)"),
            (
                "(a) -[x]-> (m) -[]-> (b) -[y:E]-> (a)",
                "(a) -[x]-> (m) -[]-> (b) -[y:E]-> (c)",
            ),
            // `expand_to` filters what `expand_into` gives for these.
            (
                "(a) -[x]-> (b) -[y:E|F]-> (a)",
                "(a) -[x]-> (b) -[y:E|F]-> (c)",
            ),
            (
                "(a) -[x]-> (b) -[y WHERE y.n < 6]-> (a)",
                "(a) -[x]-> (b) -[y WHERE y.n < 6]-> (c)",
            ),
            ("(a) -[x]-> (b) <-[y]-> (a)", "(a) -[x]-> (b) <-[y]-> (c)"),
            (
                "(a) -[x]-> (b) -[y]-> (b) -[]-> (d)",
                "(a) -[x]-> (b) -[y]-> (c) -[]-> (d)",
            ),
        ] {
            let same = match twice.contains("(d)") {
                true => "SAME(b, c)",
                false => "SAME(a, c)",
            };
            // It reads every variable, so that testing it costs more than reaching the node does.
            let reads: String = ["a", "b", "c", "d", "m", "x", "y"]
                .iter()
                .filter(|v| {
                    [format!("({v}"), format!("[{v}")]
                        .iter()
                        .any(|declared| twice.contains(declared))
                })
                .map(|v| format!(" AND ELEMENT_ID({v}) <> ''"))
                .collect();
            check_rows(&graph, pattern, &format!("{twice} WHERE {same}{reads}"));
        }
    }
}

fn check_rows(graph: &Value, pattern: &str, reference: &str) {
    let (tested, expected) = (queries(pattern), queries(reference));
    // `SAME` stands only in the `GRAPH_TABLE` form.
    let pairs = tested.iter().zip(&expected);
    for (query, reference) in pairs.filter(|(query, _)| query.contains("GRAPH_TABLE")) {
        check(graph, query, reference, false);
    }
}

/// A path rejected before its last step does none of the work after it.
#[test]
fn a_path_rejected_early_costs_nothing_more() {
    let node = |n: i64| Some(Value::from(tuple![("n", n)]));
    let mut g = GraphBuilder::new()
        .node("a", ["A"], node(1))
        .node("m", ["M"], node(2));
    g = g.edge("x", "a", "m", ["E"], node(1), EdgeDirection::Directed);
    for i in 0..100 {
        let id = format!("b{i}");
        g = g.node(id.clone(), ["B"], node(3));
        g = g.edge(
            format!("y{i}"),
            "m",
            id,
            ["E"],
            node(1),
            EdgeDirection::Directed,
        );
    }
    let graph = Value::from(Graph::from(g.build().expect("graph")));
    let query = |test| {
        format!(
            "SELECT COUNT(*) AS c FROM GRAPH_TABLE (g MATCH (a:A) -[x]-> (m) -[y]-> (b) \
             WHERE {test} COLUMNS (1 AS k)) AS r"
        )
    };
    for run in [eval, vm] {
        for (test, count, work) in [
            ("a.n < m.n", 100, 100..usize::MAX),
            ("a.n > m.n", 0, 0..10),
            // The reference of the other tests matches whole paths.
            ("a.n > m.n AND TRUE", 0, 100..usize::MAX),
        ] {
            let (rows, used) = run(&graph, true, usize::MAX, &query(test));
            assert_eq!(rows, Ok(vec![Value::from(tuple![("c", count)])]));
            assert!(work.contains(&used), "{used}: {test}");
        }
    }
}

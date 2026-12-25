//! A `GROUP BY` that counts a graph match's rows by one element of each row. The matcher groups
//! the matches by that element while it matches, and the `GROUP BY` then groups one row per
//! element. These tests check, over random graphs, that each engine gives what it gives when it
//! builds a row per match, and that both engines do the same work.
//!
//! The reference has the column `ELEMENT_ID(a) || ''`, which raises no error but which the
//! planner does not prove cannot fail, or joins the match with one row, so its rows are built.

use partiql_catalog::catalog::PartiqlCatalog;
use partiql_eval::plan::EvaluationMode;
use partiql_graph::lower::grouped_graph_match;
use partiql_value::{tuple, Bag, EdgeDirection, Graph, GraphBuilder, Tuple, Value};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use rust_decimal::Decimal;

use crate::common::{compile, lower, parse, CountingContext};

mod common;
mod vm_runner;

/// The rows or the errors of a query, and its graph work.
type Outcome = (Result<Value, String>, usize);

fn eval(graph: &Value, strict: bool, limit: usize, query: &str) -> Outcome {
    let mode = match strict {
        true => EvaluationMode::Strict,
        false => EvaluationMode::Permissive,
    };
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let lowered = lower(&catalog, &parse(query).expect("parse")).expect("lower");
    let plan = compile(mode, &catalog, lowered).expect("compile");
    let ctx = CountingContext::new(tuple![("g", graph.clone())].into(), limit);
    let result = plan.execute(&ctx).map(|r| r.result).map_err(|e| {
        let errors: Vec<String> = e.errors.iter().map(ToString::to_string).collect();
        errors.join("; ")
    });
    (result, ctx.used())
}

fn vm(graph: &Value, strict: bool, limit: usize, query: &str) -> Outcome {
    let run = vm_runner::run_vm(graph, strict, limit, query);
    (run.result, run.used)
}

/// Whether the planner groups the matches of `query` by an element.
fn is_grouped(query: &str, strict: bool) -> bool {
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let plan = lower(&catalog, &parse(query).expect("parse")).expect("lower");
    plan.flows().iter().any(|(from, to, _)| {
        let (Some(from), Some(to)) = (plan.operator(*from), plan.operator(*to)) else {
            return false;
        };
        grouped_graph_match(from, to, strict).is_some()
    })
}

/// A payload with a property `k` that groups may or may not tell apart, or without it.
fn payload(rng: &mut StdRng) -> Option<Value> {
    let k = match rng.random_range(0..8) {
        0 => return None,
        1 => return Some(Value::from(tuple![("other", 1)])),
        2 => Value::Null,
        3 => Value::from(1),
        4 => Value::from(1.0),
        5 => Value::from(Decimal::new(10, 1)),
        6 => Value::from("1"),
        _ => Value::from(2),
    };
    let w = rng.random_range(0..4);
    Some(Value::from(Tuple::from([("k", k), ("w", Value::from(w))])))
}

/// A random graph of up to 6 nodes and 14 edges, so most have self-loops and parallel edges, with
/// up to two labels on each element.
fn random_graph(rng: &mut StdRng) -> Value {
    fn some<'l>(rng: &mut StdRng, labels: [&'l str; 2]) -> Vec<&'l str> {
        labels
            .into_iter()
            .filter(|_| rng.random_bool(0.6))
            .collect()
    }
    let mut g = GraphBuilder::new();
    let nodes = rng.random_range(1..=6);
    for i in 0..nodes {
        let (labels, payload) = (some(rng, ["A", "B"]), payload(rng));
        g = g.node(format!("n{i}"), labels, payload);
    }
    for i in 0..rng.random_range(0..=14) {
        let (from, to) = (rng.random_range(0..nodes), rng.random_range(0..nodes));
        let direction = match rng.random_bool(0.3) {
            true => EdgeDirection::Undirected,
            false => EdgeDirection::Directed,
        };
        let (labels, payload) = (some(rng, ["E", "F"]), payload(rng));
        g = g.edge(
            format!("e{i}"),
            format!("n{from}"),
            format!("n{to}"),
            labels,
            payload,
            direction,
        );
    }
    Value::from(Graph::from(g.build().expect("a graph")))
}

/// Patterns that bind `a`, `b` and the edge `e`.
const PATTERNS: &[&str] = &[
    "(a) -[e]-> (b)",
    "(a) -[e]- (b)",
    "(a:A) -[e:E]-> (b) -[:F]-> (c)",
    "(a) -[e]-> (b) -[]-> (c)",
    "(a) ~[e]~ (b) <-[:E]- (c)",
    "(b) <-[:E|F]- (a) -[e:E]-> (c)",
    "(a) -[e]-> (b) -[]-> (a)",
    "(a) -[e:E]-> (b:B) -[]- (c)",
    "(a) -[e]-> (b WHERE b.w > 1) -[]-> (c)",
    "(a WHERE a.w > 0) -[:E]-> (c) -[e]-> (b)",
    "((a) -[e]-> (b) WHERE a.w < b.w) -[]-> (c)",
    "TRAIL (a) -[e]-> (b) -[]-> (c)",
    "(a) -[e]-> (c), (b) -[]-> (c)",
];

/// Columns and the keys that read them, each of one variable.
const KEYS: &[(&str, &str)] = &[
    ("a.k AS x", "r.x AS x"),
    ("b.k AS x, a.w AS unread", "r.x AS x"),
    ("e.k AS x", "r.x AS x"),
    ("a.k AS x, a.w AS y", "r.x AS x, r.Y AS y"),
    ("b.k AS x, 7 AS y", "r.x AS x, r.y AS y"),
    ("ELEMENT_ID(a) AS x", "r.x AS x"),
    (
        "ELEMENT_ID(b) AS x, b IS LABELED A AS y",
        "r.x AS x, r.y AS y",
    ),
    ("b IS LABELED A AS x", "r.x AS x"),
    ("ELEMENT_ID(e) AS x", "x AS x"),
    ("ELEMENT_ID(a) AS x", "r.x.z AS x"),
    ("ELEMENT_ID(a) AS x", "r.x[0] AS x"),
    // The rewritten rows hold their number of matches as `$matches`.
    ("a.k AS \"$Matches\"", "r.$matches AS x"),
    ("a.k AS \"$matche\u{17f}\"", "r.$matches AS x"),
    (
        "a.k AS \"$Matches\", a.w AS \"$MATCHES$\"",
        "r.$Matches AS x, r.$matches$ AS y",
    ),
];

/// Checks that `grouped` gives what `reference` gives on each engine, that both engines do the
/// same work when it succeeds, and that it stops with the budget error below that work.
#[track_caller]
fn check(graph: &Value, strict: bool, grouped: &str, reference: &str) {
    assert!(is_grouped(grouped, strict), "{grouped} is not grouped");
    assert!(!is_grouped(reference, strict), "{reference} is grouped");
    let mut work = vec![];
    for (engine, run) in [("eval", eval as fn(&_, _, _, &_) -> _), ("VM", vm)] {
        let at = |limit| format!("{engine}, strict {strict}, limit {limit}: {grouped}\n{graph:?}");
        let (expected, _) = run(graph, strict, usize::MAX, reference);
        let (rows, used): Outcome = run(graph, strict, usize::MAX, grouped);
        assert_eq!(rows, expected, "{}", at(usize::MAX));
        // Two bags are equal in any order, and 1 is equal to 1.0 in them. What they print is not.
        let printed = |rows: &Result<Value, String>| format!("{rows:?}");
        assert_eq!(printed(&rows), printed(&expected), "{}", at(usize::MAX));
        assert_eq!(run(graph, strict, used, grouped), (rows.clone(), used));
        if rows.is_err() {
            // A budget error does not come before an error that a WHERE recorded.
            for limit in 0..used {
                let error = run(graph, strict, limit, grouped).0;
                let (expected, reference_used) = run(graph, strict, limit, reference);
                if reference_used > limit {
                    assert_eq!(error, expected, "{}", at(limit));
                } else {
                    // On a sparse graph the count can charge more than matching.
                    let error = error.expect_err("an error");
                    let expected = format!("limit of {limit} ");
                    assert!(error.contains(&expected), "{}: {error}", at(limit));
                }
            }
            // After an error in strict mode, `eval` finishes the match and the VM does not.
            continue;
        }
        work.push(used);
        if let Some(limit) = used.checked_sub(1) {
            let error = run(graph, strict, limit, grouped).0.expect_err("an error");
            let expected = format!("limit of {limit} ");
            assert!(error.contains(&expected), "{}: {error}", at(limit));
        }
    }
    assert!(
        work.windows(2).all(|w| w[0] == w[1]),
        "strict {strict}: {grouped}"
    );
}

#[test]
fn grouping_by_an_element_first_gives_the_same_groups() {
    let mut rng = StdRng::seed_from_u64(0x6A06);
    for _ in 0..40 {
        let graph = random_graph(&mut rng);
        for pattern in PATTERNS {
            for (columns, keys) in KEYS {
                let query = |columns: &str| {
                    format!(
                        "SELECT x, COUNT(*) AS n, COUNT(1) AS m FROM GRAPH_TABLE (g MATCH \
                         {pattern} COLUMNS ({columns})) AS r GROUP BY {keys}"
                    )
                };
                let grouped = query(columns);
                let reference = query(&format!("{columns}, ELEMENT_ID(a) || '' AS reference"));
                check(&graph, false, &grouped, &reference);
                // In strict mode, only a key that cannot fail is grouped first.
                if columns.contains(".k") || keys.contains(".z") || keys.contains("[0]") {
                    assert!(!is_grouped(&grouped, true), "{grouped}");
                } else {
                    check(&graph, true, &grouped, &reference);
                }
            }
            for keys in [
                "m.a.k AS x",
                "m.b AS x",
                "m.e.k AS x, m.E.w AS y",
                "m.a.k.z AS x",
            ] {
                let query = |from: &str| {
                    format!("SELECT x, COUNT(*) AS n FROM (g MATCH {pattern}) AS m{from} GROUP BY {keys}")
                };
                let grouped = query("");
                assert!(!is_grouped(&grouped, true), "{grouped}");
                check(&graph, false, &grouped, &query(", <<1>> AS u"));
            }
        }
    }
}

/// Both engines count the matches without building them: the work is less than one unit per match.
#[test]
fn grouping_does_less_work_than_the_matches() {
    const PARALLEL: usize = 100;
    let mut g = GraphBuilder::new().node("a", ["A"], None);
    for (id, label) in [("b", "B"), ("c", "B")] {
        g = g.node(id, [label], None);
    }
    g = g.edge("e", "a", "b", ["E"], None, EdgeDirection::Directed);
    for i in 0..PARALLEL {
        g = g.edge(
            format!("f{i}"),
            "b",
            "c",
            ["F"],
            None,
            EdgeDirection::Directed,
        );
    }
    let graph = Value::from(Graph::from(g.build().expect("a graph")));
    let query = "SELECT x, COUNT(*) AS n FROM GRAPH_TABLE (g MATCH (a) -[:E]-> (b) -[:F]-> (c) \
                 COLUMNS (ELEMENT_ID(a) AS x)) AS r GROUP BY r.x AS x";
    for (engine, run) in [("eval", eval as fn(&_, _, _, &_) -> _), ("VM", vm)] {
        let (rows, used): Outcome = run(&graph, true, usize::MAX, query);
        let expected = Value::from(tuple![("x", "a"), ("n", PARALLEL as i64)]);
        assert_eq!(rows, Ok(Value::from(Bag::from(vec![expected]))), "{engine}");
        assert!(used < PARALLEL, "{engine}: {used} units");
    }
}

/// A value that is no graph is scanned as one row, whose count is 1.
#[test]
fn a_value_that_is_not_a_graph_is_one_group() {
    let query = |columns: &str| {
        format!(
            "SELECT x, COUNT(*) AS n FROM GRAPH_TABLE (g MATCH (a) -[e]-> (b) COLUMNS \
             ({columns})) AS r GROUP BY r.x AS x"
        )
    };
    let grouped = query("ELEMENT_ID(a) AS x");
    let reference = query("ELEMENT_ID(a) AS x, ELEMENT_ID(a) || '' AS reference");
    for strict in [false, true] {
        assert!(is_grouped(&grouped, strict) && !is_grouped(&reference, strict));
        for value in [Value::Null, Value::Missing, Value::from(3)] {
            for run in [eval, vm] {
                assert_eq!(
                    run(&value, strict, usize::MAX, &grouped),
                    run(&value, strict, usize::MAX, &reference),
                    "{value:?}, strict {strict}"
                );
            }
        }
    }
}

/// Each of these reads a row of its own for each match, or may fail.
#[test]
fn other_queries_build_a_row_per_match() {
    let from =
        |columns: &str| format!("GRAPH_TABLE (g MATCH (a) -[e]-> (b) COLUMNS ({columns})) AS r");
    let two = from("a.k AS x, b.k AS y");
    for query in [
        format!("SELECT x, COUNT(*) AS n FROM {two} GROUP BY r.x AS x, r.y AS y"),
        format!("SELECT x, COUNT(r.y) AS n FROM {two} GROUP BY r.x AS x"),
        format!("SELECT x, SUM(r.y) AS n FROM {two} GROUP BY r.x AS x"),
        format!("SELECT x, COUNT(DISTINCT 1) AS n FROM {two} GROUP BY r.x AS x"),
        format!("SELECT x, COUNT(*) AS n FROM {two} GROUP BY r.x + 1 AS x"),
        format!("SELECT x, COUNT(*) AS n FROM {two} GROUP BY 1 AS x"),
        format!("SELECT x, COUNT(*) AS n FROM {two} GROUP BY r.x AS x GROUP AS rows"),
        format!("SELECT x, COUNT(*) AS n FROM {two} WHERE r.y = 1 GROUP BY r.x AS x"),
        format!("SELECT x, COUNT(*) AS n FROM {} GROUP BY r.x AS x", from("a.k AS x, b.w + 1 AS y")),
        "SELECT x, COUNT(*) AS n FROM GRAPH_TABLE (g MATCH (a) -[e]->{1,2} (b) COLUMNS (a.k AS x)) AS r GROUP BY r.x AS x".to_string(),
    ] {
        assert!(!is_grouped(&query, false), "{query}");
    }
}

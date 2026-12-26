//! `(g MATCH ...)` and `GRAPH_TABLE` run one pattern the same way: the same rows in the same order,
//! the same errors and the same work, at every budget, on both engines. The WHERE of a node or edge
//! pattern may read other variables only in the `(g MATCH ...)` form, and each reads its own element.

use partiql_catalog::catalog::PartiqlCatalog;
use partiql_eval::eval::EvalPlan;
use partiql_eval::graph_test_support::{kernel_proof_passes, seed_index_builds};
use partiql_eval::plan::EvaluationMode;
use partiql_value::{tuple, EdgeDirection, Graph, GraphBuilder, Value};

use crate::common::{compile, lower, parse, CountingContext};

mod common;
mod vm_runner;

/// 12 nodes labeled A or B, with two edges from each. With `mixed`, node 3 has no payload,
/// node 5 no `id`, node 7 a NULL one, node 9 a string one and node 11 a payload that is a number.
fn graph(mixed: bool) -> Value {
    let mut g = GraphBuilder::new();
    for i in 0..12i64 {
        let w = (i * 7) % 5;
        let payload: Option<Value> = match i {
            3 if mixed => None,
            5 if mixed => Some(tuple![("w", w)].into()),
            7 if mixed => Some(tuple![("id", Value::Null), ("w", w)].into()),
            9 if mixed => Some(tuple![("id", "nine"), ("w", w)].into()),
            11 if mixed => Some(Value::from(11)),
            _ => Some(tuple![("id", i), ("w", w)].into()),
        };
        let label = if i % 2 == 0 { "A" } else { "B" };
        g = g.node(format!("n{i}"), [label], payload);
    }
    for i in 0..12i64 {
        for (k, to) in [(0, (i * 5 + 1) % 12), (1, (i + 3) % 12)] {
            g = g.edge(
                format!("e{i}_{k}"),
                format!("n{i}"),
                format!("n{to}"),
                ["E"],
                Some(Value::from(tuple![("w", (i + k) % 4)])),
                EdgeDirection::Directed,
            );
        }
    }
    Value::from(Graph::from(g.build().expect("graph")))
}

/// The rows of a query in order, or its error, and its graph work.
type Outcome = (Result<Vec<String>, String>, usize);

fn rows(result: Value) -> Vec<String> {
    match result {
        Value::Bag(bag) => bag.into_iter().map(|v| v.to_string()).collect(),
        other => vec![other.to_string()],
    }
}

fn plan(query: &str, strict: bool) -> EvalPlan {
    let mode = match strict {
        true => EvaluationMode::Strict,
        false => EvaluationMode::Permissive,
    };
    let parsed = parse(query).expect("parse");
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let lowered = lower(&catalog, &parsed).expect("lower");
    compile(mode, &catalog, lowered).expect("compile")
}

fn run(graph: &Value, query: &str, strict: bool, vm: bool, limit: usize) -> Outcome {
    if vm {
        let run = vm_runner::run_vm(graph, strict, limit, query);
        return (run.result.map(rows), run.used);
    }
    let ctx = CountingContext::new(tuple![("g", graph.clone())].into(), limit);
    let result = plan(query, strict).execute(&ctx);
    let result = result
        .map(|r| rows(r.result))
        .map_err(|e| format!("{:?}", e.errors));
    (result, ctx.used())
}

/// Patterns that declare `a` and `b`.
const PATTERNS: [&str; 15] = [
    "(a WHERE a.id = 4) -[e:E]-> (b)",
    "(a:A WHERE a.id = 4) -[e:E]-> (b)",
    "(a WHERE a.id = 'nine' AND a.w > 0) -[e:E]-> (b)",
    "(a) -[e:E]-> (b:B WHERE b.w >= 2)",
    "(a WHERE 2 < a.w) -[e:E WHERE e.w = 1]-> (b)",
    "(a WHERE a.\"id\" = 4) (-[x:E WHERE x.w < 3]-> ()){1,3} (b WHERE NOT b.w = 1)",
    "TRAIL (a WHERE A.id = 4) -[e:E]->{1,3} (b)",
    "(b) <-[e:E]- (a WHERE a['id'] = 4)",
    "(a WHERE a.id = 4) -[e:E]-> (m), (m) -[f:E]-> (b WHERE b.w = 0)",
    "(a WHERE a.id = 4) -[e:E]-> (b), (a) -[f:E]-> (m)",
    // The WHERE of a path.
    "(a) -[e:E]-> (m) -[f:E]-> (b) WHERE e.w < f.w",
    "((a) -[e:E]-> (m) WHERE a.w < m.w) -[f:E]-> (b)",
    "(a) (-[e:E]-> (m) WHERE e.w < m.w){1,2} (b) WHERE a.w = b.w",
    "(a) -[e:E]-> (b), (b) -[f:E]-> (m) WHERE a.w = m.w AND e.w > 1",
    "(a) -[e:E]-> (b) WHERE a.id = 4 AND b.w > 0",
];

#[test]
fn both_forms_give_the_same_rows_and_work() {
    for pattern in PATTERNS {
        let table = format!(
            "SELECT r.i AS i, r.w AS w FROM GRAPH_TABLE (g MATCH {pattern} COLUMNS (a.id AS i, b.w AS w)) AS r"
        );
        let form = format!("SELECT r.a.id AS i, r.b.w AS w FROM (g MATCH {pattern}) AS r");
        for (mixed, strict) in [(true, false), (false, false), (false, true)] {
            let graph = graph(mixed);
            for vm in [false, true] {
                let (_, used) = run(&graph, &table, strict, vm, usize::MAX);
                assert!(used > 0, "{pattern}");
                for limit in (0..=used + 1).chain([usize::MAX]) {
                    assert_eq!(
                        run(&graph, &form, strict, vm, limit),
                        run(&graph, &table, strict, vm, limit),
                        "mixed {mixed}, strict {strict}, vm {vm}, limit {limit}: {pattern}"
                    );
                }
            }
        }
    }
}

/// A WHERE that finds no value is an error in strict mode, in both forms.
#[test]
fn both_forms_raise_the_same_errors() {
    let graph = graph(true);
    for pattern in PATTERNS {
        let table =
            format!("SELECT r.c AS c FROM GRAPH_TABLE (g MATCH {pattern} COLUMNS (1 AS c)) AS r");
        let form = format!("SELECT 1 AS c FROM (g MATCH {pattern}) AS r");
        for vm in [false, true] {
            assert_eq!(
                run(&graph, &form, true, vm, usize::MAX),
                run(&graph, &table, true, vm, usize::MAX),
                "vm {vm}: {pattern}"
            );
        }
    }
}

/// The start of a path is read from the index of its property, which is built once.
#[test]
fn a_match_form_starts_from_an_index() {
    let graph = graph(false);
    let query = "SELECT r.b.id AS i FROM (g MATCH (a WHERE a.id = 4) -[e:E]-> (b)) AS r";
    let plan = plan(query, false);
    assert!(plan.to_dot_graph().contains("SeedHint"));
    let before = seed_index_builds();
    for _ in 0..3 {
        let ctx = CountingContext::new(tuple![("g", graph.clone())].into(), usize::MAX);
        assert_eq!(rows(plan.execute(&ctx).expect("result").result).len(), 2);
    }
    assert_eq!(seed_index_builds() - before, 1);

    let graph = self::graph(false);
    let before = seed_index_builds();
    for _ in 0..3 {
        let (rows, _) = run(&graph, query, false, true, usize::MAX);
        assert_eq!(rows.expect("result").len(), 2);
    }
    assert_eq!(seed_index_builds() - before, 1);
}

/// A WHERE that cannot raise an error is proven once for the graph, and tested in place after that.
#[test]
fn a_match_form_tests_a_where_in_place() {
    let query = "SELECT r.a.id AS i FROM (g MATCH (a:A WHERE a.w > 1)) AS r";
    for vm in [false, true] {
        let graph = graph(false);
        let before = kernel_proof_passes();
        for _ in 0..3 {
            let (rows, _) = run(&graph, query, false, vm, usize::MAX);
            assert_eq!(rows.expect("result").len(), 3);
        }
        assert_eq!(kernel_proof_passes() - before, 1, "vm {vm}");
    }
}

/// The WHERE of an element pattern that names another variable tests that variable, not the element
/// it is written on.
#[test]
fn a_where_does_not_test_its_element_for_another() {
    let graph = graph(false);
    for (pattern, moved) in [
        (
            "(a) -[e:E]-> (b WHERE a.id = 4)",
            "(a) -[e:E]-> (b) WHERE a.id = 4",
        ),
        (
            "(a) -[e:E]-> (b:A WHERE a.id < 100)",
            "(a) -[e:E]-> (b:A) WHERE a.id < 100",
        ),
        (
            "(a) -[e:E WHERE a.w < 100]-> (b)",
            "(a) -[e:E]-> (b) WHERE a.w < 100",
        ),
        (
            "(\"A\") -[e:E]-> (b WHERE \"A\".id = 4)",
            "(\"A\") -[e:E]-> (b) WHERE \"A\".id = 4",
        ),
        // One part of the WHERE reads the element, and the other part does not
        (
            "(a WHERE a.id = 4 AND b.id < 100) -[e:E]-> (b)",
            "(a) -[e:E]-> (b) WHERE a.id = 4 AND b.id < 100",
        ),
        (
            "(a) -[e:E]-> (b WHERE b.id < 100 AND a.id = 4)",
            "(a) -[e:E]-> (b) WHERE b.id < 100 AND a.id = 4",
        ),
    ] {
        for vm in [false, true] {
            let rows = |pattern: &str| {
                let query = format!("SELECT r.b.id AS i FROM (g MATCH {pattern}) AS r");
                run(&graph, &query, false, vm, usize::MAX)
                    .0
                    .expect("result")
            };
            assert!(!rows(pattern).is_empty(), "vm {vm}: {pattern}");
            assert_eq!(rows(pattern), rows(moved), "vm {vm}: {pattern}");
        }
    }
}

/// An element with no payload reads MISSING, not a global that has the name of its variable.
#[test]
fn a_variable_hides_a_global_of_its_name() {
    let g = graph(true);
    let bindings = tuple![("g", g), ("a", Value::from(tuple![("id", 4)]))];
    for query in [
        "SELECT 1 AS c FROM (g MATCH (a WHERE a.id = 4)) AS r",
        "SELECT 1 AS c FROM GRAPH_TABLE (g MATCH (a WHERE a.id = 4) COLUMNS (1 AS c)) AS r",
        "SELECT 1 AS c FROM (g MATCH (a) WHERE a.id = 4) AS r",
    ] {
        let ctx = CountingContext::new(bindings.clone().into(), usize::MAX);
        let result = plan(query, false).execute(&ctx).expect("result").result;
        assert_eq!(rows(result).len(), 1, "{query}");
    }
}

/// In strict mode the same read is an error, which the global does not hide.
#[test]
fn a_global_does_not_hide_the_error_of_an_absent_payload() {
    let node = GraphBuilder::new().node("n", ["A"], None).build();
    let bindings = tuple![
        ("g", Value::from(Graph::from(node.expect("graph")))),
        ("a", Value::from(tuple![("id", 4)])),
    ];
    let errors = [
        "SELECT 1 AS c FROM (g MATCH (a WHERE a.id = 4)) AS r",
        "SELECT 1 AS c FROM GRAPH_TABLE (g MATCH (a WHERE a.id = 4) COLUMNS (1 AS c)) AS r",
    ]
    .map(|query| {
        let ctx = CountingContext::new(bindings.clone().into(), usize::MAX);
        let error = plan(query, true).execute(&ctx).expect_err(query);
        format!("{:?}", error.errors)
    });
    assert_eq!(errors[0], errors[1]);
}

/// A graph match inside the WHERE of an element pattern has names of its own, and reads the
/// element around it by name.
#[test]
fn a_nested_match_reads_the_element_around_it() {
    let graph = graph(false);
    let query = "SELECT r.a.id AS i FROM (g MATCH (a WHERE EXISTS((g MATCH (b WHERE a.id = 4 AND b.id = 5))))) AS r";
    for vm in [false, true] {
        let (rows, _) = run(&graph, query, false, vm, usize::MAX);
        assert_eq!(rows, Ok(vec!["{ 'i': 4 }".to_string()]), "vm {vm}");
    }
}

//! A node pattern with one label starts from the graph's list of the nodes that have it. Each
//! case compares it with the label written `A|A`, which admits the same nodes and has no list,
//! so every node is read and its label tested. Rows, their order and the first error must be
//! equal on both engines and in both modes, and the list saves one unit for each other node.

use partiql_catalog::catalog::PartiqlCatalog;
use partiql_eval::graph_test_support::seed_index_builds;
use partiql_eval::plan::EvaluationMode;
use partiql_value::{tuple, EdgeDirection, Graph, GraphBuilder, Tuple, Value};
use rust_decimal::Decimal;

use crate::common::{compile, lower, parse, CountingContext};

mod common;
mod vm_runner;

const NODES: usize = 60;

/// The rows in order, or the first error, and the graph work.
type Outcome = (Result<Vec<Value>, String>, usize);

fn eval(graph: &Value, strict: bool, limit: usize, query: &str) -> Outcome {
    let mode = match strict {
        true => EvaluationMode::Strict,
        false => EvaluationMode::Permissive,
    };
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = parse(query).expect("parse");
    let lowered = lower(&catalog, &parsed).expect("lower");
    let plan = compile(mode, &catalog, lowered).expect("compile");
    let ctx = CountingContext::new(tuple![("g", graph.clone())].into(), limit);
    let result = plan
        .execute(&ctx)
        .map(|r| r.result.into_iter().collect())
        .map_err(|e| e.errors[0].to_string());
    (result, ctx.used())
}

fn vm(graph: &Value, strict: bool, limit: usize, query: &str) -> Outcome {
    let run = vm_runner::run_vm(graph, strict, limit, query);
    (run.result.map(|r| r.into_iter().collect()), run.used)
}

/// The labels of node `i`: none, one or two.
fn labels(i: usize) -> &'static [&'static str] {
    [&["A"][..], &["B"], &[], &["B", "A"], &["C"]][i % 5]
}

/// The payload of node `i` in a graph of kind `kind`.
fn payload(kind: usize, i: usize) -> Option<Value> {
    let w = Value::from((i * 37 % 100) as i64);
    let s = Value::from(["x", "y", "z"][i % 3]);
    let fields = |fields: &[(&str, &Value)]| {
        let fields = fields.iter().map(|(name, v)| (*name, (*v).clone()));
        Some(Value::from(fields.collect::<Tuple>()))
    };
    let first = fields(&[("w", &w), ("s", &s)]);
    let second = fields(&[("s", &s), ("w", &w)]);
    match (kind, i % 10) {
        // An integer at one position in every payload
        (0, _) => second,
        // An integer in every payload, at different positions, twice, and after one of another case
        (1, 0) => second,
        (1, 3) => fields(&[("w", &w), ("w", &Value::from(1)), ("s", &s)]),
        (1, 5) => fields(&[("W", &Value::from(99)), ("w", &w), ("s", &s)]),
        // At one position under each name, but not the same for `w` and `"w"`
        (2, _) => fields(&[("W", &Value::from(i as i64)), ("w", &w), ("s", &s)]),
        // Only the nodes without the label `A` differ
        (3, 1 | 2) => fields(&[("w", &s)]),
        // Every kind of value
        (4, 0) => None,
        (4, 1) => fields(&[("s", &s)]),
        (4, 3) => fields(&[("w", &Value::Null), ("s", &s)]),
        (4, 5) => fields(&[("s", &s), ("w", &s)]),
        (4, 6) => fields(&[("w", &Value::from(Decimal::new(i as i64, 1))), ("s", &s)]),
        (4, 8) => Some(Value::from(7)),
        // Absent from one node that has the label `A`
        (5, 8) => fields(&[("s", &s)]),
        _ => first,
    }
}

fn graph(kind: usize) -> Value {
    let mut graph = GraphBuilder::new();
    for i in 0..NODES {
        graph = graph.node(format!("n{i}"), labels(i).iter().copied(), payload(kind, i));
    }
    for i in 0..NODES {
        graph = graph.edge(
            format!("e{i}"),
            format!("n{i}"),
            format!("n{}", (i * 7 + 1) % NODES),
            // A label of an edge that is a label of a node too
            [["E"], ["A"]][i % 2],
            None,
            EdgeDirection::Directed,
        );
    }
    Value::from(Graph::from(graph.build().expect("a graph")))
}

const WHERES: &[&str] = &[
    "",
    " WHERE t.w < 50",
    " WHERE 50 <= t.\"w\"",
    " WHERE t.W <> 37",
    " WHERE t.w < 80 AND t.s = 'x'",
    " WHERE NOT (t.s = 'y') OR t.w > 90",
    " WHERE t.w + 1 < 50",
    " WHERE t.w IS NULL",
];

#[test]
fn a_list_of_a_labels_nodes_gives_what_reading_every_node_gives() {
    for kind in 0..6 {
        let graph = graph(kind);
        for (label, nodes) in [
            ("A", NODES * 2 / 5),
            ("C", NODES / 5),
            ("E", 0),
            ("None", 0),
        ] {
            for condition in WHERES {
                for (rest, columns) in [
                    ("", "ELEMENT_ID(t) AS i, t.w AS w"),
                    ("", "1 AS k"),
                    (" -[e:E]-> (u:A)", "ELEMENT_ID(t) AS i, ELEMENT_ID(u) AS j"),
                ] {
                    let query = |label: &str, select: &str| {
                        format!(
                            "SELECT {select} FROM GRAPH_TABLE (g MATCH (t:{label}{condition}){rest} COLUMNS ({columns})) AS r"
                        )
                    };
                    for select in ["VALUE r", "COUNT(*) AS n"] {
                        let listed = query(label, select);
                        let scanned = query(&format!("{label}|{label}"), select);
                        for strict in [false, true] {
                            for run in [eval, vm] {
                                let (rows, used) = run(&graph, strict, usize::MAX, &listed);
                                let (expected, scan) = run(&graph, strict, usize::MAX, &scanned);
                                let what = format!("{listed} (kind {kind}, strict: {strict})");
                                assert_eq!(rows, expected, "{what}");
                                if rows.is_err() || select != "VALUE r" {
                                    continue;
                                }
                                // A label the graph does not have still reads every node.
                                let others = match label {
                                    "None" => 0,
                                    _ => NODES - nodes,
                                };
                                assert_eq!(used + others, scan, "{what}");
                                let short = run(&graph, strict, used.saturating_sub(1), &listed).0;
                                assert_eq!(short.is_err(), used > 0, "{what}");
                                assert_eq!(run(&graph, strict, used, &listed).0, rows, "{what}");
                            }
                        }
                    }
                }
            }
        }
    }
}

/// A node with two labels of a union comes once, and the nodes come in the graph's order.
#[test]
fn a_label_union_gives_each_node_once_in_order() {
    let graph = graph(0);
    let ids = |label: &str, has: &dyn Fn(&[&str]) -> bool| {
        let query = format!("SELECT VALUE r.i FROM GRAPH_TABLE (g MATCH (t:{label}) COLUMNS (ELEMENT_ID(t) AS i)) AS r");
        let expected: Vec<Value> = (0..NODES)
            .filter(|i| has(labels(*i)))
            .map(|i| Value::from(format!("n{i}")))
            .collect();
        for run in [eval, vm] {
            assert_eq!(
                run(&graph, true, usize::MAX, &query).0,
                Ok(expected.clone())
            );
        }
    };
    ids("A", &|l| l.contains(&"A"));
    ids("A|B", &|l| l.contains(&"A") || l.contains(&"B"));
    ids("A&B", &|l| l.contains(&"A") && l.contains(&"B"));
    ids("A&!B", &|l| l == ["A"]);
    ids("%", &|l| !l.is_empty());
}

/// A start node with a label and an equality finds its nodes in an index, and its label is tested
/// on those: rows, order, first error and work of the scan, at every limit.
#[test]
fn an_index_and_a_label_give_what_the_scan_gives() {
    let nodes = [
        "A", "C", "E", "None", "A|B", "A&B", "!A", "A&!B", "%", "!%", "!(A|C)",
    ];
    let wheres = [
        "t.w = 37",
        "t.s = 'x'",
        "t.w = 'x'",
        "t.s = 'x' AND NOT (t IS LABELED B)",
        "ELEMENT_ID(t) = 'n8'",
    ];
    for kind in 0..6 {
        let graph = graph(kind);
        for label in nodes {
            for condition in wheres {
                let query = |condition: &str| {
                    format!(
                        "SELECT VALUE r FROM GRAPH_TABLE (g MATCH (t:{label} WHERE {condition}) -[e:E]-> (u) COLUMNS (ELEMENT_ID(t) AS i, ELEMENT_ID(u) AS j)) AS r"
                    )
                };
                // `(...) = TRUE` keeps the WHERE from an index.
                let (seeded, scanned) = (query(condition), query(&format!("({condition}) = TRUE")));
                for strict in [false, true] {
                    for run in [eval, vm] {
                        let what = format!("{seeded} (kind {kind}, strict: {strict})");
                        let (expected, scan) = run(&graph, strict, usize::MAX, &scanned);
                        // partiql-eval reads the same graph value in each run: the first asks for
                        // the index, and the second builds it. The VM makes its own graph each time.
                        for _ in 0..2 {
                            let rows = run(&graph, strict, usize::MAX, &seeded).0;
                            assert_eq!(rows, expected, "{what}");
                        }
                        let (rows, used) = run(&graph, strict, usize::MAX, &seeded);
                        assert_eq!((&rows, used), (&expected, scan), "{what}");
                        for limit in [0, 1, scan / 2, scan.saturating_sub(1), scan] {
                            assert_eq!(
                                run(&graph, strict, limit, &seeded),
                                run(&graph, strict, limit, &scanned),
                                "{what} at {limit}"
                            );
                        }
                    }
                }
            }
        }
    }
}

/// Both engines use the index under a label. `MATCH` runs once for each row of `o` over one graph
/// value, so the second row builds the index, and the third only reads it.
#[test]
fn a_labeled_start_builds_one_index_on_each_engine() {
    for label in ["A", "A|B", "!A", "A&!B"] {
        let query = |condition: &str| {
            format!(
                "SELECT o.k AS k, r.i AS i FROM << {{'k': 1}}, {{'k': 2}}, {{'k': 3}} >> AS o, GRAPH_TABLE (g MATCH (t:{label} WHERE {condition}) COLUMNS (ELEMENT_ID(t) AS i)) AS r"
            )
        };
        for strict in [false, true] {
            for run in [eval, vm] {
                let graph = graph(0);
                let before = seed_index_builds();
                let scanned = run(&graph, strict, usize::MAX, &query("(t.s = 'x') = TRUE"));
                assert_eq!(seed_index_builds(), before, "{label} (strict: {strict})");
                let seeded = run(&graph, strict, usize::MAX, &query("t.s = 'x'"));
                assert_eq!(
                    seed_index_builds(),
                    before + 1,
                    "{label} (strict: {strict})"
                );
                assert_eq!(seeded, scanned, "{label} (strict: {strict})");
                assert!(seeded.0.is_ok_and(|rows| !rows.is_empty()), "{label}");
            }
        }
    }
}

//! Property tests of graph pattern quantifiers and path modes (SQL/PGQ §9.6, §9.7, §10.7):
//! on random small graphs, the engine's matches equal those of a test-only oracle that lists
//! every walk and applies the definitions of §9.6 GR 16 directly.

use partiql_catalog::catalog::PartiqlCatalog;
use partiql_catalog::context::SystemContext;
use partiql_eval::eval::BasicContext;
use partiql_eval::plan::EvaluationMode;
use partiql_value::{tuple, DateTime, EdgeDirection, Graph, GraphBuilder, List, Value};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use crate::common::{compile, lower, parse, CountingContext};

mod common;
mod vm_runner;

/// A random graph: its nodes `n0..`, and its edges `e0..`, each `(from, to, directed)`.
#[derive(Debug, Clone)]
struct Shape {
    nodes: usize,
    edges: Vec<(usize, usize, bool)>,
}

impl Shape {
    fn random(rng: &mut StdRng) -> Self {
        // Small, so that the oracle's walks stay few.
        let nodes = rng.random_range(1..=6);
        let count = rng.random_range(0..=10);
        let edges = (0..count)
            .map(|_| {
                (
                    rng.random_range(0..nodes),
                    rng.random_range(0..nodes),
                    rng.random_bool(0.7),
                )
            })
            .collect();
        Shape { nodes, edges }
    }

    fn value(&self) -> Value {
        let none = Vec::<String>::new;
        let id = |s: String| Some(Value::from(tuple![("id", s)]));
        let mut g = GraphBuilder::new();
        for n in 0..self.nodes {
            g = g.node(format!("n{n}"), none(), id(format!("n{n}")));
        }
        for (i, (from, to, directed)) in self.edges.iter().enumerate() {
            let direction = if *directed {
                EdgeDirection::Directed
            } else {
                EdgeDirection::Undirected
            };
            g = g.edge(
                format!("e{i}"),
                format!("n{from}"),
                format!("n{to}"),
                none(),
                id(format!("e{i}")),
                direction,
            );
        }
        Value::from(Graph::from(g.build().expect("graph")))
    }

    /// The steps from `node` along an edge pattern of `direction`: each edge and the node at its
    /// other end (§9.7 GR 3f iii 2 D). A directed self-loop is one step.
    fn steps(&self, node: usize, direction: &str) -> Vec<(usize, usize)> {
        let mut steps = vec![];
        for (i, (from, to, directed)) in self.edges.iter().enumerate() {
            let (right, left, undirected) = match direction {
                "->" => (true, false, false),
                "-" => (true, true, true),
                "~" => (false, false, true),
                _ => unreachable!("a direction this test uses"),
            };
            if *directed {
                if right && *from == node {
                    steps.push((i, *to));
                } else if left && *to == node {
                    steps.push((i, *from));
                }
            } else if undirected {
                if *from == node {
                    steps.push((i, *to));
                } else if *to == node {
                    steps.push((i, *from));
                }
            }
        }
        steps
    }

    /// Every walk of `length` edges along `direction`: its nodes, and its edges.
    fn walks(&self, length: usize, direction: &str) -> Vec<(Vec<usize>, Vec<usize>)> {
        let mut walks: Vec<(Vec<usize>, Vec<usize>)> =
            (0..self.nodes).map(|n| (vec![n], vec![])).collect();
        for _ in 0..length {
            let mut longer = vec![];
            for (nodes, edges) in &walks {
                for (edge, next) in self.steps(*nodes.last().expect("a node"), direction) {
                    let mut nodes = nodes.clone();
                    nodes.push(next);
                    let mut edges = edges.clone();
                    edges.push(edge);
                    longer.push((nodes, edges));
                }
            }
            walks = longer;
        }
        walks
    }
}

/// Whether a walk's `nodes` and `edges` keep path mode `mode` (§9.6 GR 16d).
fn keeps(mode: &str, nodes: &[usize], edges: &[usize]) -> bool {
    let distinct = |items: &[usize]| {
        let mut seen = items.to_vec();
        seen.sort_unstable();
        seen.dedup();
        seen.len() == items.len()
    };
    match mode {
        "WALK" => true,
        "TRAIL" => distinct(edges),
        "ACYCLIC" => distinct(nodes),
        "SIMPLE" => {
            distinct(&nodes[..nodes.len() - 1])
                && (distinct(&nodes[1..]) || nodes.first() == nodes.last())
        }
        _ => unreachable!("a path mode this test uses"),
    }
}

fn id(prefix: &str, i: usize) -> Value {
    Value::from(tuple![("id", format!("{prefix}{i}"))])
}

fn ids(prefix: &str, items: &[usize]) -> Value {
    Value::from(items.iter().map(|i| id(prefix, *i)).collect::<List>())
}

/// The elements of a bag in `Value`'s total order.
fn sorted(value: Value) -> Vec<Value> {
    match value {
        Value::Bag(bag) => {
            let mut rows: Vec<Value> = bag.into_iter().collect();
            rows.sort();
            rows
        }
        other => panic!("expected a bag, found {other}"),
    }
}

/// The rows of `query` over `graph`, with no limit on graph work, in `mode`.
fn rows(graph: &Value, query: &str, strict: bool) -> Vec<Value> {
    let mode = if strict {
        EvaluationMode::Strict
    } else {
        EvaluationMode::Permissive
    };
    let parsed = parse(query).expect("parse");
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let lowered = lower(&catalog, &parsed).expect("lower");
    let plan = compile(mode, &catalog, lowered).expect("compile");
    let sys = SystemContext {
        now: DateTime::from_system_now_utc(),
    };
    let ctx = BasicContext::new(tuple![("g", graph.clone())].into(), sys)
        .with_max_graph_bindings(usize::MAX);
    let result = vm_runner::checked(
        graph,
        strict,
        usize::MAX,
        query,
        || plan.execute(&ctx),
        |r| &r.result,
    )
    .unwrap_or_else(|e| panic!("`{query}`: {:?}", e.errors));
    sorted(result.result)
}

/// `{'a': ..., 'e': [...], 'b': ...}` for a walk, as the `(g MATCH ...)` form gives it.
fn walk_row(nodes: &[usize], edges: &[usize]) -> Value {
    Value::from(tuple![
        ("a", id("n", nodes[0])),
        ("b", id("n", *nodes.last().expect("a node"))),
        ("e", ids("e", edges)),
    ])
}

const GRAPHS: usize = 300;

fn shapes(seed: u64) -> impl Iterator<Item = Shape> {
    let mut rng = StdRng::seed_from_u64(seed);
    (0..GRAPHS).map(move |_| Shape::random(&mut rng))
}

#[test]
fn quantified_edges_match_the_oracle() {
    // §9.7 GR 3c: `M (a) -[e]->{0,3} (b)` is every walk of 0 to 3 edges that keeps M, as a bag of
    // `{a, e, b}`, with `e` the list of its edges in path order.
    for (i, shape) in shapes(5).enumerate() {
        let graph = shape.value();
        for mode in ["WALK", "TRAIL", "ACYCLIC", "SIMPLE"] {
            for direction in ["->", "-", "~"] {
                let edge = match direction {
                    "->" => "-[e]->",
                    "-" => "-[e]-",
                    _ => "~[e]~",
                };
                let query = format!("SELECT * FROM (g MATCH {mode} (a) {edge}{{0,3}} (b))");
                let mut expected: Vec<Value> = (0..=3)
                    .flat_map(|k| shape.walks(k, direction))
                    .filter(|(nodes, edges)| keeps(mode, nodes, edges))
                    .map(|(nodes, edges)| walk_row(&nodes, &edges))
                    .collect();
                expected.sort();
                expected.dedup();
                let strict = i % 2 == 0;
                assert_eq!(
                    rows(&graph, &query, strict),
                    expected,
                    "{shape:?} `{query}`"
                );
            }
        }
    }
}

#[test]
fn a_quantifier_is_the_union_of_its_repetitions() {
    // `M (a) -[e]->{1,3} (b)` equals the union of the fixed patterns of 1, 2 and 3 edges.
    for shape in shapes(7).take(100) {
        let graph = shape.value();
        for mode in ["WALK", "TRAIL", "ACYCLIC", "SIMPLE"] {
            let quantified = rows(
                &graph,
                &format!("SELECT * FROM (g MATCH {mode} (a) -[e]->{{1,3}} (b))"),
                false,
            );
            let mut union = vec![];
            for fixed in [
                "SELECT VALUE {'a': m.a, 'e': [m.e1], 'b': m.b} FROM (g MATCH {mode} (a) -[e1]-> (b)) AS m",
                "SELECT VALUE {'a': m.a, 'e': [m.e1, m.e2], 'b': m.b} FROM (g MATCH {mode} (a) -[e1]-> () -[e2]-> (b)) AS m",
                "SELECT VALUE {'a': m.a, 'e': [m.e1, m.e2, m.e3], 'b': m.b} FROM (g MATCH {mode} (a) -[e1]-> () -[e2]-> () -[e3]-> (b)) AS m",
            ] {
                let query = fixed.replace("{mode}", mode);
                union.extend(rows(&graph, &query, false));
            }
            union.sort();
            assert_eq!(quantified, union, "{shape:?} {mode}");
        }
    }
}

#[test]
fn unbounded_equals_bounded_at_the_cap() {
    // A restrictive mode bounds the length of a path: TRAIL by the edges, ACYCLIC by the nodes
    // less one, SIMPLE by the nodes. At that cap, `*` and `{0,cap}` are the same.
    for shape in shapes(11).take(60) {
        let graph = shape.value();
        let caps = [
            ("TRAIL", shape.edges.len()),
            ("ACYCLIC", shape.nodes - 1),
            ("SIMPLE", shape.nodes),
        ];
        for (mode, cap) in caps {
            let star = rows(
                &graph,
                &format!("SELECT * FROM (g MATCH {mode} (a) -[e]->* (b))"),
                false,
            );
            let bounded = rows(
                &graph,
                &format!(
                    "SELECT * FROM (g MATCH {mode} (a) -[e]->{{0,{}}} (b))",
                    cap.max(1)
                ),
                false,
            );
            assert_eq!(star, bounded, "{shape:?} {mode}");
        }
    }
}

#[test]
fn a_path_mode_on_a_repetition_matches_the_oracle() {
    // §9.6 GR 16d: `(M () -[e]-> () -[f]-> ()){1,3}` keeps M within each repetition of two
    // edges, not across them. Nested mixed modes: an outer TRAIL with an inner SIMPLE part.
    for shape in shapes(13).take(40) {
        let graph = shape.value();
        for mode in ["TRAIL", "SIMPLE", "ACYCLIC"] {
            let query = format!(
                "SELECT VALUE {{'a': m.a, 'e': m.e, 'f': m.f, 'b': m.b}} FROM (g MATCH (a) ({mode} () -[e]-> () -[f]-> ()){{1,3}} (b)) AS m"
            );
            let mut expected: Vec<Value> = [2, 4, 6]
                .iter()
                .flat_map(|k| shape.walks(*k, "->"))
                .filter(|(nodes, edges)| {
                    (0..edges.len() / 2)
                        .all(|r| keeps(mode, &nodes[2 * r..2 * r + 3], &edges[2 * r..2 * r + 2]))
                })
                .map(|(nodes, edges)| {
                    let e: Vec<usize> = edges.iter().step_by(2).copied().collect();
                    let f: Vec<usize> = edges.iter().skip(1).step_by(2).copied().collect();
                    Value::from(tuple![
                        ("a", id("n", nodes[0])),
                        ("e", ids("e", &e)),
                        ("f", ids("e", &f)),
                        ("b", id("n", *nodes.last().expect("a node"))),
                    ])
                })
                .collect();
            expected.sort();
            expected.dedup();
            assert_eq!(rows(&graph, &query, false), expected, "{shape:?} {mode}");
        }
        let query = "SELECT VALUE {'a': m.a, 'y': m.y, 'x': m.x, 'b': m.b} FROM (g MATCH TRAIL (a) -[y]-> (SIMPLE (c) -[x]->{1,3} (b))) AS m";
        let mut expected: Vec<Value> = [2, 3, 4]
            .iter()
            .flat_map(|k| shape.walks(*k, "->"))
            .filter(|(nodes, edges)| {
                keeps("TRAIL", nodes, edges) && keeps("SIMPLE", &nodes[1..], &edges[1..])
            })
            .map(|(nodes, edges)| {
                Value::from(tuple![
                    ("a", id("n", nodes[0])),
                    ("y", id("e", edges[0])),
                    ("x", ids("e", &edges[1..])),
                    ("b", id("n", *nodes.last().expect("a node"))),
                ])
            })
            .collect();
        expected.sort();
        expected.dedup();
        assert_eq!(rows(&graph, query, false), expected, "{shape:?} nested");
    }
}

#[test]
fn a_limited_search_succeeds_or_stops_with_the_limit() {
    // Under a random limit, a run gives its rows or the limit error, never a partial result.
    let mut rng = StdRng::seed_from_u64(17);
    for shape in shapes(19).take(100) {
        let graph = shape.value();
        let limit = rng.random_range(1..400);
        let query = "SELECT * FROM (g MATCH TRAIL (a) -[e]->* (b))";
        let parsed = parse(query).expect("parse");
        let catalog = PartiqlCatalog::default().to_shared_catalog();
        let lowered = lower(&catalog, &parsed).expect("lower");
        let plan = compile(EvaluationMode::Permissive, &catalog, lowered).expect("compile");
        let ctx = CountingContext::new(tuple![("g", graph.clone())].into(), limit);
        match plan.execute(&ctx) {
            Ok(r) => {
                assert_eq!(sorted(r.result), rows(&graph, query, false));
                assert!(ctx.used() <= limit, "{shape:?}");
            }
            Err(e) => {
                assert_eq!(
                    e.errors.iter().map(|e| e.to_string()).collect::<Vec<_>>(),
                    vec![format!("the query's graph matching passed its limit of {limit} units of work (max_graph_bindings) at path pattern 1 of 1")]
                );
                // It stops on the charge that passes the limit: no charge here is above 64
                // units, the size of a stored path of 10 edges and its names.
                assert!(
                    ctx.used() > limit && ctx.used() <= limit + 64,
                    "{shape:?} used {}",
                    ctx.used()
                );
            }
        }
    }
}

#[test]
fn path_length_matches_the_oracle() {
    // §6.10 GR 2: on every match of `p = M (a) -[e]->{0,3} (b)`, PATH_LENGTH(p) is the number of
    // edges of the path, which here is the length of the group `e`; and the (a, b, length)
    // triples are the oracle's.
    for (i, shape) in shapes(11).enumerate() {
        let graph = shape.value();
        for mode in ["WALK", "TRAIL", "ACYCLIC", "SIMPLE"] {
            for direction in ["->", "-"] {
                let edge = match direction {
                    "->" => "-[e]->",
                    _ => "-[e]-",
                };
                let query = format!(
                    "SELECT VALUE [r.a, r.b, r.n, r.c] FROM GRAPH_TABLE (g MATCH p = {mode} (a) {edge}{{0,3}} (b) COLUMNS (a.id AS a, b.id AS b, PATH_LENGTH(p) AS n, COUNT(e.id) AS c)) AS r"
                );
                let strict = i % 2 == 0;
                let mut actual = vec![];
                for row in rows(&graph, &query, strict) {
                    let Value::List(row) = row else {
                        panic!("`{query}`: {row}");
                    };
                    let row: Vec<Value> = row.into_iter().collect();
                    assert_eq!(row[2], row[3], "{shape:?} `{query}`");
                    actual.push((row[0].clone(), row[1].clone(), row[2].clone()));
                }
                actual.sort();
                actual.dedup();
                let mut expected: Vec<(Value, Value, Value)> = (0..=3)
                    .flat_map(|k| shape.walks(k, direction))
                    .filter(|(nodes, edges)| keeps(mode, nodes, edges))
                    .map(|(nodes, edges)| {
                        (
                            Value::from(format!("n{}", nodes[0])),
                            Value::from(format!("n{}", nodes.last().expect("a node"))),
                            Value::Integer(i64::try_from(edges.len()).expect("a short walk")),
                        )
                    })
                    .collect();
                expected.sort();
                expected.dedup();
                assert_eq!(actual, expected, "{shape:?} `{query}`");
            }
        }
    }
}

#[test]
fn path_length_adds_no_graph_work() {
    // PATH_LENGTH reads the length of a path the search already stored and charged, so a query
    // that returns it spends exactly the work of the same query without it.
    let cycle = Value::from(Graph::from(
        GraphBuilder::new()
            .node("n0", ["N"], Some(id("n", 0)))
            .node("n1", ["N"], Some(id("n", 1)))
            .edge("e0", "n0", "n1", ["E"], None, EdgeDirection::Directed)
            .edge("e1", "n1", "n0", ["E"], None, EdgeDirection::Directed)
            .build()
            .expect("graph"),
    ));
    let work = |query: &str| {
        let parsed = parse(query).expect("parse");
        let catalog = PartiqlCatalog::default().to_shared_catalog();
        let lowered = lower(&catalog, &parsed).expect("lower");
        let plan = compile(EvaluationMode::Permissive, &catalog, lowered).expect("compile");
        let ctx = CountingContext::new(tuple![("g", cycle.clone())].into(), usize::MAX);
        let result = plan.execute(&ctx).expect("execute");
        (sorted(result.result).len(), ctx.used())
    };
    let without = work(
        "SELECT VALUE r.a FROM GRAPH_TABLE (g MATCH (a) -[e]->{1,100} (b) COLUMNS (a.id AS a)) AS r",
    );
    let with = work(
        "SELECT VALUE r.a FROM GRAPH_TABLE (g MATCH p = (a) -[e]->{1,100} (b) COLUMNS (a.id AS a, PATH_LENGTH(p) AS n)) AS r",
    );
    assert_eq!(without.0, 200);
    assert!(without.1 > 0);
    assert_eq!(with, without);
}

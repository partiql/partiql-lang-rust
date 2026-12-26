//! The join of several path patterns. A later path pattern is matched from the nodes that the join
//! has bound, or before the join over the whole graph, which the search switch of
//! `partiql_graph::testing` forces. Both must give the same rows in the same order and the same
//! errors, and the first must not do more work.

use partiql_catalog::catalog::PartiqlCatalog;
use partiql_eval::plan::EvaluationMode;
use partiql_value::{tuple, EdgeDirection, Graph, GraphBuilder, Value};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use crate::common::{compile, lower, parse, CountingContext};
use partiql_graph::testing::{set_search_path, SearchPath};

mod common;
mod vm_runner;

const LARGE: usize = 50_000_000;

/// A graph of `nodes` nodes and `(from, to, label)` edges. Every third node is a `P`, the others
/// a `Q`, and node 0 is a `Rare` too.
fn graph(nodes: usize, edges: &[(usize, usize, &str)]) -> Value {
    let mut g = GraphBuilder::new();
    for n in 0..nodes {
        let mut labels = vec![if n % 3 == 0 { "P" } else { "Q" }];
        labels.extend((n == 0).then_some("Rare"));
        let payload = Value::from(tuple![("id", format!("n{n}"))]);
        g = g.node(format!("n{n}"), labels, Some(payload));
    }
    for (i, (from, to, label)) in edges.iter().enumerate() {
        g = g.edge(
            format!("e{i}"),
            format!("n{from}"),
            format!("n{to}"),
            [*label],
            Some(Value::from(tuple![("id", format!("e{i}"))])),
            EdgeDirection::Directed,
        );
    }
    Value::from(Graph::from(g.build().expect("graph")))
}

/// Random edges, half of them repeated so that there are parallel edges, and some into one node.
fn random_edges(rng: &mut StdRng, nodes: usize) -> Vec<(usize, usize, &'static str)> {
    let mut edges = vec![];
    for _ in 0..rng.random_range(0..3 * nodes) {
        let to = if rng.random_bool(0.3) {
            0
        } else {
            rng.random_range(0..nodes)
        };
        let label = ["X", "Y"][rng.random_range(0..2)];
        let edge = (rng.random_range(0..nodes), to, label);
        edges.push(edge);
        if rng.random_bool(0.5) {
            edges.push(edge);
        }
    }
    edges
}

/// The rows in the order each engine gives them, which must be one order, and the work used.
fn run(
    graph: &Value,
    query: &str,
    strict: bool,
    path: SearchPath,
    budget: usize,
) -> (Result<String, ()>, usize) {
    let _guard = set_search_path(path);
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let lowered = lower(&catalog, &parse(query).expect("parse")).expect("lower");
    let mode = match strict {
        true => EvaluationMode::Strict,
        false => EvaluationMode::Permissive,
    };
    let plan = compile(mode, &catalog, lowered).expect("compile");
    let ctx = CountingContext::new(tuple![("g", graph.clone())].into(), budget);
    let rows = plan.execute(&ctx).map(|r| r.result.to_string());
    let vm = vm_runner::run_vm(graph, strict, budget, query);
    let rows = rows.map_err(drop);
    assert_eq!(
        rows,
        vm.result.map(|v| v.to_string()).map_err(drop),
        "{query}"
    );
    assert_eq!(ctx.used(), vm.used, "{query}");
    (rows, vm.used)
}

/// Graph patterns, and whether each must cost less than matching every path pattern over the whole
/// graph on some of the random graphs.
const PATTERNS: [(&str, bool); 27] = [
    ("(a WHERE a.id = 'n1')-[k]->(b), (b)-[l]->(c)", true),
    ("(a)-[k:X]->(b), (a)-[l:Y]->(c), (b)-[m:Y]->(c)", true),
    ("(a)-[k:X]->(b), (b)-[l]->(c)-[m]->(a)", true),
    (
        "(a WHERE a.id = 'n2')-[k]->(b), (b:P)-[l]->(c:Q), (c)<-[m]-(d)",
        true,
    ),
    ("(a WHERE a.id = 'n0')<-[k]-(b), (b:P)", true),
    (
        "(a WHERE a.id = 'n0')<-[k]-(b), TRAIL (b)-[l]-(c)-[m]-(d)",
        true,
    ),
    (
        "(a WHERE a.id = 'n0')<-[k]-(b), ACYCLIC (b)-[l]->(c)-[m]->(d), (a)-[n]->(d)",
        true,
    ),
    (
        "DIFFERENT EDGES (a WHERE a.id = 'n0')<-[k]-(b), (b)-[l]->(c), (b)-[m]->(c)",
        true,
    ),
    ("(a WHERE a.id = 'n0')<-[k]-(b), (b)-[l]->(b)", true),
    (
        "(a WHERE a.id = 'none')-[k]->(b), (b)-[l]->(c), (c)-[m]->(d) WHERE a.id < d.id",
        true,
    ),
    // The rows bind more nodes than match the first node pattern.
    ("(a)-[k:X]->(b), (b:Rare)-[l]->(c)", true),
    // A WHERE on the first node pattern.
    (
        "(a WHERE a.id = 'n0')<-[k]-(b), (b WHERE b.id <> 'n1')-[l]->(c)",
        true,
    ),
    (
        "(a)-[k:X]->(b), (b:P WHERE b.id < 'n5')-[l]->(c)-[m]->(d)",
        true,
    ),
    // Quantified path patterns.
    ("(a WHERE a.id = 'n0')<-[k]-(b), (b)-[:X]->{1,3}(c)", true),
    (
        "(a WHERE a.id = 'n0')<-[k]-(b), TRAIL (b)-[:X]->*(c)-[m]->(d)",
        true,
    ),
    (
        "(a)-[k:X]->(b), (b:Rare)(()-[:Y]->()-[:X]->()){0,2}(c), (c)-[m]->(a)",
        true,
    ),
    (
        "(a)-[k:X]->(b), (b WHERE b.id < 'n4') (ACYCLIC ()-[:Y]->()-[:X]->()){1,3}(c)",
        true,
    ),
    // Selective ones, and path patterns that one starts from.
    (
        "(a WHERE a.id = 'n0')<-[k]-(b), ANY SHORTEST (b)-[:X]->*(c)",
        true,
    ),
    (
        "(a WHERE a.id = 'n0')<-[k]-(b), (b)-[l]->(c), ALL SHORTEST (c)-[:X]->*(d)",
        true,
    ),
    (
        "(a WHERE a.id = 'n0')<-[k]-(b), ANY SHORTEST (b)-[:X]->+(c), (c)-[m]->(d)",
        true,
    ),
    (
        "ANY SHORTEST (b)-[:X]->+(c), (a WHERE a.id = 'n0')<-[k]-(b), (c)-[m]->(d)",
        true,
    ),
    (
        "(a)-[k:X]->(b), ANY (b:Rare)-[:Y]->*(c), SHORTEST 2 GROUP (c)-[:X]->+(d)",
        true,
    ),
    // Any other WHERE may record an error at an element that the join does not reach.
    (
        "(a WHERE a.id = 'n0')<-[k]-(b), (b)-[l]->(c WHERE c.id <> 'n1')",
        false,
    ),
    (
        "(a WHERE a.id = 'n0')<-[k]-(b), (b)-[l WHERE l.id <> 'e1']->(c)",
        false,
    ),
    (
        "(a WHERE a.id = 'n0')<-[k]-(b), (b)(()-[x:X]->() WHERE x.id <> 'e1'){1,2}(c)",
        false,
    ),
    (
        "(a WHERE a.id = 'n0')<-[k]-(b), (b)-[l]->(c), ANY (c)-[:X]->*(d WHERE d.id <> 'n1')",
        false,
    ),
    // A match goes from its first node to its last.
    ("(a WHERE a.id = 'n0')<-[k]-(b), (c)-[l]->(b)", false),
];

fn query(pattern: &str) -> String {
    let columns: Vec<String> = ('a'..='n')
        .filter(|v| pattern.contains(&format!("({v}")) || pattern.contains(&format!("[{v}")))
        .map(|v| format!("{v}.id AS {v}"))
        .collect();
    let columns = columns.join(", ");
    format!("SELECT VALUE r FROM GRAPH_TABLE (g MATCH {pattern} COLUMNS ({columns})) AS r")
}

#[test]
fn deferring_gives_the_rows_of_the_whole_match_in_order() {
    let mut rng = StdRng::seed_from_u64(0x0E47_0E2D);
    // For each mode and form
    let mut cheaper = [[false; PATTERNS.len()]; 4];
    for i in 0..1_350 {
        let nodes = rng.random_range(1..=9);
        let edges = random_edges(&mut rng, nodes);
        let g = graph(nodes, &edges);
        let (at, case) = (i % PATTERNS.len(), i / PATTERNS.len() % 4);
        let (pattern, strict) = (PATTERNS[at].0, case % 2 == 0);
        let query = match case < 2 {
            true => query(pattern),
            false => format!("SELECT VALUE r FROM (g MATCH {pattern}) AS r"),
        };
        let (hashed, most) = run(&g, &query, strict, SearchPath::BeforeJoin, LARGE);
        let (rows, used) = run(&g, &query, strict, SearchPath::Auto, LARGE);
        assert!(hashed.is_ok(), "strict {strict}: {query}");
        assert_eq!(rows, hashed, "{edges:?}: {query}");
        assert!(used <= most, "{used} > {most}, {edges:?}: {query}");
        cheaper[case][at] |= used < most;
        // The query fits exactly the work it used.
        assert_eq!(run(&g, &query, strict, SearchPath::Auto, used).0, hashed);
        if used > 0 {
            assert!(run(&g, &query, strict, SearchPath::Auto, used - 1)
                .0
                .is_err());
        }
    }
    for (case, cheaper) in cheaper.iter().enumerate() {
        for ((pattern, expected), cheaper) in PATTERNS.iter().zip(cheaper) {
            assert_eq!(cheaper, expected, "{case}: {pattern}");
        }
    }
}

/// What each engine gives, with its error.
fn outcome(graph: &Value, query: &str, path: SearchPath) -> [String; 2] {
    let _guard = set_search_path(path);
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let lowered = lower(&catalog, &parse(query).expect("parse")).expect("lower");
    let plan = compile(EvaluationMode::Strict, &catalog, lowered).expect("compile");
    let ctx = CountingContext::new(tuple![("g", graph.clone())].into(), LARGE);
    let eval = plan.execute(&ctx).map(|r| r.result);
    let vm = vm_runner::run_vm(graph, true, LARGE, query);
    [format!("{eval:?}"), format!("{:?}", vm.result)]
}

/// In STRICT, a WHERE that reads a property that is not there records an error, even at an element
/// that no row of the join reaches, and the first one is in the first path pattern as written.
#[test]
fn deferring_keeps_the_errors() {
    let g = graph(4, &[(0, 1, "X"), (1, 2, "X"), (2, 3, "Y")]);
    let errors = [
        "(a WHERE a.id = 'n0')-[k]->(b), (b WHERE b.first_of = 1)-[l]->(c)",
        "(a WHERE a.id = 'n0')-[k]->(b), (b WHERE b.first_of = 1)-[l]->(c), (d WHERE d.other_of = 2)",
        "(c WHERE c.first_of = 1)-[l]->(d), (a WHERE a.other_of = 2)-[k]->(c)",
        "(a WHERE a.id = 'none')-[k]->(b), (b)-[l]->(c WHERE c.first_of = 1)",
        "(a WHERE a.id = 'none')-[k]->(b), (b)-[:X]->{1,2}(c), (c)-[l WHERE l.first_of = 1]->(d)",
        "(a WHERE a.id = 'n0')-[k]->(b), (b)-[l]->(c), ANY (c WHERE c.first_of = 1)-[:X]->*(d)",
    ];
    for pattern in errors {
        let query = query(pattern);
        let whole = outcome(&g, &query, SearchPath::BeforeJoin);
        assert_eq!(outcome(&g, &query, SearchPath::Auto), whole, "{pattern}");
        for result in whole {
            assert!(result.starts_with("Err"), "{pattern}: {result}");
        }
    }
}

#[test]
fn a_node_with_many_paths_is_joined_in_order() {
    // n0 -X-> n1 twice, and n0 -Y-> n1, n2, ..., n20 with parallel edges to n1: more paths from
    // n0 than are compared one by one.
    let mut edges = vec![(0, 1, "X"), (0, 1, "X"), (0, 2, "X")];
    for to in 1..=20 {
        edges.push((0, to, "Y"));
        edges.push((0, 1, "Y"));
    }
    let g = graph(21, &edges);
    let query = query("(a)-[k:X]->(b), (a)-[l:Y]->(b)");
    let (hashed, most) = run(&g, &query, true, SearchPath::BeforeJoin, LARGE);
    let (rows, used) = run(&g, &query, true, SearchPath::Auto, LARGE);
    assert_eq!(rows, hashed);
    assert!(used < most, "{used} of {most}");
}

#[test]
fn a_selective_first_pattern_keeps_the_rest_local() {
    // 2,000 separate chains of two edges. Only one of them is asked for.
    let mut edges = vec![];
    for c in 0..2_000 {
        edges.push((3 * c, 3 * c + 1, "X"));
        edges.push((3 * c + 1, 3 * c + 2, "Y"));
    }
    let g = graph(6_000, &edges);
    let query = query("(a WHERE a.id = 'n30')-[k]->(b), (b)-[l]->(c)");
    let (hashed, most) = run(&g, &query, true, SearchPath::BeforeJoin, LARGE);
    let (rows, used) = run(&g, &query, true, SearchPath::Auto, LARGE);
    assert_eq!(rows, hashed);
    // Only the first path pattern visits every node.
    assert!(used + 6_000 < most, "{used} of {most}");
}

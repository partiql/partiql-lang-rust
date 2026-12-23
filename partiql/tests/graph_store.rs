//! Graph matches over a graph that PartiQL does not own, a sharded store with wide keys: both
//! engines give what they give over the same graph in memory, with the same work.

use partiql_catalog::catalog::PartiqlCatalog;
use partiql_eval::plan::EvaluationMode;
use partiql_graph_store::testkit::{ShardedTestStore, TestValue};
use partiql_graph_store::GraphStoreHandle;
use partiql_value::{tuple, Bag, EdgeDirection, Graph, GraphBuilder, SimpleGraph, Tuple, Value};

use crate::common::{compile, lower, parse, CountingContext};

mod common;
mod vm_runner;

type Props<'a> = &'a [(&'a str, TestValue)];

fn text(s: &str) -> TestValue {
    TestValue::Str(s.to_string())
}

/// The nodes: id, labels, properties. A property named twice is a bag.
fn with_nodes(each: &mut dyn FnMut(&str, &[&str], Props<'_>)) {
    let int = TestValue::Int;
    each("a", &["Person"], &[("name", text("Ann")), ("age", int(30))]);
    each("b", &["Person"], &[("name", text("Bob")), ("age", int(25))]);
    each(
        "c",
        &["Person", "Admin"],
        &[("name", text("Cy")), ("age", TestValue::Null)],
    );
    each("d", &["Person"], &[("name", text("Di"))]);
    each("e", &[], &[]);
    each("f", &["City"], &[("tag", int(1)), ("tag", int(2))]);
}

const EDGES: &[(&str, &str, &str)] = &[
    ("a", "Knows", "b"),
    ("a", "Knows", "c"),
    ("b", "Knows", "c"),
    ("c", "Knows", "a"),
    ("c", "Knows", "d"),
    ("d", "Knows", "d"),
    ("a", "Inside", "f"),
    ("a", "Inside", "f"),
    ("b", "Inside", "f"),
    ("e", "Of", "a"),
];

fn store() -> ShardedTestStore {
    let mut nodes = vec![];
    with_nodes(&mut |id, labels, props| {
        nodes.push((
            id.to_string(),
            labels.iter().map(ToString::to_string).collect::<Vec<_>>(),
            props
                .iter()
                .map(|(n, v)| (n.to_string(), v.clone()))
                .collect::<Vec<_>>(),
        ));
    });
    let mut store = ShardedTestStore::new(3);
    for (id, labels, props) in &nodes {
        let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
        let props: Vec<(&str, TestValue)> =
            props.iter().map(|(n, v)| (n.as_str(), v.clone())).collect();
        store = store.node(id, &labels, &props);
    }
    for (from, label, to) in EDGES {
        store = store.edge(from, label, to);
    }
    store
}

fn in_memory() -> SimpleGraph {
    let value = |v: &TestValue| match v {
        TestValue::Int(i) => Value::from(*i),
        TestValue::Str(s) => Value::from(s.as_str()),
        _ => Value::Null,
    };
    let mut graph = Some(GraphBuilder::new());
    with_nodes(&mut |id, labels, props| {
        let mut payload = Tuple::new();
        for (name, _) in props {
            if payload.pairs().any(|(n, _)| n == name) {
                continue;
            }
            let values: Vec<Value> = props
                .iter()
                .filter(|(n, _)| n == name)
                .map(|(_, v)| value(v))
                .collect();
            let read = match values.as_slice() {
                [one] => one.clone(),
                _ => Value::from(Bag::from(values)),
            };
            payload.insert(name, read);
        }
        let payload = (!payload.is_empty()).then(|| Value::from(payload));
        graph = graph.take().map(|g| g.node(id, labels.to_vec(), payload));
    });
    let mut graph = graph.expect("a builder");
    for (i, (from, label, to)) in EDGES.iter().enumerate() {
        graph = graph.edge(
            format!("edge {i}"),
            *from,
            *to,
            [*label],
            None,
            EdgeDirection::Directed,
        );
    }
    graph.build().expect("a graph")
}

fn graph_value(graph: impl Into<Graph>) -> Value {
    Value::Graph(Box::new(graph.into()))
}

/// What one engine gave: its rows or its first error, and its graph work.
type Outcome = (Result<Value, String>, usize);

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
        .map(|r| r.result)
        .map_err(|e| e.errors[0].to_string());
    (result, ctx.used())
}

/// Runs `query` over `graph` on both engines and checks they agree.
#[track_caller]
fn both(graph: &Value, strict: bool, limit: usize, query: &str) -> Outcome {
    let (result, used) = eval(graph, strict, limit, query);
    let vm = vm_runner::run_vm(graph, strict, limit, query);
    match (&result, &vm.result) {
        (Ok(rows), Ok(vm_rows)) => {
            assert_eq!(rows, vm_rows, "rows of `{query}` (strict: {strict})");
            assert_eq!(used, vm.used, "work of `{query}` (strict: {strict})");
        }
        (Err(error), Err(vm_error)) => assert!(
            vm_error.ends_with(error.trim_start_matches("Illegal State: ")),
            "first error of `{query}` (strict: {strict}): {error} / {vm_error}"
        ),
        _ => panic!(
            "`{query}` (strict: {strict}): eval {result:?}, VM {:?}",
            vm.result
        ),
    }
    (result, used)
}

/// Each query reads no edge id, which the two graphs name differently, and has one answer
/// whatever order the elements come in.
const QUERIES: &[&str] = &[
    // Scans, labels and property reads
    "MATCH (x) COLUMNS (ELEMENT_ID(x) AS i, x.name AS n)",
    "MATCH (x:Person) COLUMNS (x.name AS n, x.\"age\" AS a)",
    "MATCH (x:Person&!Admin) COLUMNS (x.NAME AS n)",
    "MATCH (x:%) COLUMNS (ELEMENT_ID(x) AS i)",
    "MATCH (x:Nobody) COLUMNS (ELEMENT_ID(x) AS i)",
    "MATCH (x:City) COLUMNS (x.tag AS t)",
    "MATCH (x) COLUMNS (x.name IS MISSING AS m, x.age IS NULL AS u, PROPERTY_EXISTS(x, age) AS p)",
    "MATCH (x WHERE x.age > 26) COLUMNS (x.name AS n)",
    "MATCH (x WHERE x.age = 25) COLUMNS (x.name AS n)",
    "MATCH (x WHERE x.name = 'Ann') -[e]-> (y) COLUMNS (ELEMENT_ID(y) AS i)",
    // Steps, each direction, parallel edges and self-loops
    "MATCH (x) -[e:Knows]-> (y) COLUMNS (x.name AS n, y.name AS m)",
    "MATCH (x) <-[e:Inside]- (y) COLUMNS (ELEMENT_ID(x) AS i, y.name AS m)",
    "MATCH (x) -[e]- (y) COLUMNS (ELEMENT_ID(x) AS i, ELEMENT_ID(y) AS j, e.w AS w)",
    "MATCH (x) ~[e]~ (y) COLUMNS (ELEMENT_ID(x) AS i)",
    "MATCH (x) -[e:Knows|Inside]-> (y WHERE y.age IS NOT NULL) COLUMNS (x.name AS n, y.age AS a)",
    "MATCH (x) -[e]-> (y) WHERE x.age > y.age COLUMNS (x.name AS n, y.name AS m)",
    "MATCH (x) -[e]-> (y) COLUMNS (e IS LABELED Knows AS k, e IS DIRECTED AS d, x IS SOURCE OF e AS s, y IS DESTINATION OF e AS t)",
    "MATCH (x) -> (y) -> (z) COLUMNS (ELEMENT_ID(x) AS i, ELEMENT_ID(z) AS k)",
    "MATCH TRAIL (x) -> (y) -> (z) COLUMNS (ELEMENT_ID(x) AS i, ELEMENT_ID(z) AS k)",
    "MATCH (x) -> (x) COLUMNS (ELEMENT_ID(x) AS i)",
    // Joins
    "MATCH (x:Person) -[:Knows]-> (y), (y) -[:Inside]-> (z) COLUMNS (x.name AS n, y.name AS m)",
    "MATCH DIFFERENT EDGES (x) -[:Inside]-> (z), (y) -[:Inside]-> (z) COLUMNS (x.name AS n, y.name AS m)",
    // Quantifiers, groups and selectors
    "MATCH (x:Person) -[e:Knows]->{1,3} (y) COLUMNS (x.name AS n, y.name AS m, COUNT(e.w) AS c)",
    "MATCH TRAIL (x WHERE x.name = 'Ann') -[e:Knows]->* (y) COLUMNS (ELEMENT_ID(y) AS i)",
    "MATCH ACYCLIC (x) (-[e:Knows]-> (m WHERE m.name <> 'Bob')){1,3} (y) COLUMNS (ELEMENT_ID(y) AS i, COUNT(m.age) AS s)",
    "MATCH p = ANY SHORTEST (x) -[e]->* (y) COLUMNS (ELEMENT_ID(x) AS i, ELEMENT_ID(y) AS j, PATH_LENGTH(p) AS n)",
    "MATCH ALL SHORTEST (x WHERE x.name = 'Ann') -[e]->* (y) COLUMNS (ELEMENT_ID(y) AS j)",
    // An expression the reads are not known for reads whole elements
    "MATCH (x:Person WHERE x.name IN (SELECT VALUE n FROM <<'Ann', 'Di'>> AS n)) COLUMNS (x.name AS n, x.age AS a)",
    "MATCH (x:Person) COLUMNS (x['name'] AS n)",
];

/// The rows of `query`, a pattern and its columns, and the count of its matches.
fn queries(query: &str) -> [String; 2] {
    let pattern = &query[..query.rfind(" COLUMNS").expect("columns")];
    [
        format!("SELECT VALUE r FROM GRAPH_TABLE (g {query}) AS r"),
        format!("SELECT COUNT(*) AS n FROM GRAPH_TABLE (g {pattern} COLUMNS (1 AS k)) AS r"),
    ]
}

#[test]
fn a_store_gives_what_the_same_graph_in_memory_gives() {
    let store = graph_value(GraphStoreHandle::new(store()));
    let memory = graph_value(in_memory());
    let whole = "SELECT VALUE r FROM (g MATCH (x:Person) -[e]-> (y)) AS r".to_string();
    for query in QUERIES.iter().flat_map(|q| queries(q)).chain([whole]) {
        for strict in [false, true] {
            let (expected, work) = both(&memory, strict, usize::MAX, &query);
            let (rows, used) = both(&store, strict, usize::MAX, &query);
            match (&rows, &expected) {
                (Ok(rows), Ok(expected)) => {
                    assert_eq!(rows, expected, "`{query}` (strict: {strict})");
                    let none = query.contains("Nobody") || query.contains("~[e]~");
                    let empty = rows.sequence_iter().is_none_or(|mut r| r.next().is_none());
                    assert!(none || !empty, "`{query}` found nothing");
                    if !query.contains("COUNT(*)") {
                        assert_eq!(used, work, "work of `{query}` (strict: {strict})");
                    }
                }
                // The first error depends on the order of the elements.
                (Err(_), Err(_)) if strict => {}
                _ => panic!("`{query}` (strict: {strict}): {rows:?}, not {expected:?}"),
            }
        }
    }
}

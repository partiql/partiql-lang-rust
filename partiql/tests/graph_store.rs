//! Graph matches over a graph that PartiQL does not own, a sharded store with wide keys: both
//! engines give what they give over the same graph in memory, with the same work.

use partiql_catalog::catalog::PartiqlCatalog;
use partiql_eval::plan::EvaluationMode;
use partiql_graph::engine::GraphExpand;
use partiql_graph::evaluator::GraphEvaluator;
use partiql_graph::plan::{
    BindSpec, DirectionFilter, EdgeFilter, EdgeStep, GraphPlanConvert, LabelFilter, NodeFilter,
    NodeMatch, PathElement, PathGroup, PathMode, PathPatternMatch, SearchKind, SearchPrefix,
    TripleFilter, TripleStepFilter, TripleStepMatch, ValueFilter,
};
use partiql_graph::result::GraphElement;
use partiql_graph::store_engine::StoreEngine;
use partiql_graph::string_graph::StringGraphTypes;
use partiql_graph::testing::{set_search_path, SearchPath};
use partiql_graph::{FilterId, GraphError, GraphHost, GraphWork};
use partiql_graph_store::testkit::{check_store, ShardedTestStore, TestValue};
use partiql_graph_store::{
    Adjacent, EdgeEnds, Elem, ElemKey, ElemKind, GraphStore, GraphStoreHandle, NoNative, PropRead,
    ScalarRef, SeedKey, StoreError,
};
use partiql_value::{tuple, Bag, EdgeDirection, Graph, GraphBuilder, SimpleGraph, Tuple, Value};
use rust_decimal::Decimal;
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::HashMap;
use std::num::NonZeroU32;
use std::ops::ControlFlow;
use std::panic::{catch_unwind, AssertUnwindSafe};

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
    // A property that only one WHERE reads, wherever a pattern has one
    "MATCH ((x) -[e]-> (y) WHERE x.age > 26) COLUMNS (y.name AS n)",
    "MATCH ((x) -[e]-> (y) WHERE y.age > 26){1,2} (z) COLUMNS (z.name AS n)",
    "MATCH (x) -> (y) -> (z WHERE z.age > 26) COLUMNS (x.name AS n)",
    "MATCH (x) -> (y), (y) -> (z) WHERE z.age > x.age COLUMNS (y.name AS n)",
    "MATCH ANY SHORTEST (x WHERE x.age > 26) -[e]->+ (y WHERE y.age < 28) COLUMNS (y.name AS n)",
    // A subquery may read anything, so its match reads whole elements
    "MATCH (x:Person WHERE x.name IN (SELECT VALUE n FROM <<'Ann', 'Di'>> AS n)) COLUMNS (x.name AS n, x.age AS a)",
    "MATCH (x:Person) COLUMNS (x['name'] AS n)",
];

/// How many names the test store's `for_each_prop_name` gives: those of its labels too.
const NAMES: usize = 9;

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
    // A graph in memory lists the nodes of each label, so a store that does the same work does too.
    let counting = handle(store().with_label_lists().with_label_counts());
    // Graphs in memory count the edges of a node, which changes the work of a search.
    let store = handle(store().with_label_lists().with_kept_degrees());
    let memory = graph_value(in_memory());
    let whole = "SELECT VALUE r FROM (g MATCH (x:Person) -[e]-> (y)) AS r".to_string();
    for query in QUERIES.iter().flat_map(|q| queries(q)).chain([whole]) {
        for strict in [false, true] {
            let (expected, work) = both(&memory, strict, usize::MAX, &query);
            let (rows, used) = both(&store, strict, usize::MAX, &query);
            // Which counts a store keeps changes the work of a count, and nothing else.
            let counted = both(&counting, strict, usize::MAX, &query);
            assert_eq!(counted.0, rows, "`{query}` (strict: {strict})");
            match (&rows, &expected) {
                (Ok(rows), Ok(expected)) => {
                    assert_eq!(rows, expected, "`{query}` (strict: {strict})");
                    let none = query.contains("Nobody") || query.contains("~[e]~");
                    let empty = rows.sequence_iter().is_none_or(|mut r| r.next().is_none());
                    assert!(none || !empty, "`{query}` found nothing");
                    if !query.contains("COUNT(*)") {
                        // A match that reads an unquoted name also pays for the names it looks at.
                        assert!(
                            [work, work + NAMES].contains(&used),
                            "work of `{query}` (strict: {strict}): {used}, in memory {work}"
                        );
                    }
                }
                // Which element's error comes first depends on the order of the elements.
                (Err(a), Err(b)) if strict => assert!(
                    [a, b].iter().all(|e| e.contains("found no value")),
                    "`{query}`: {a}, not {b}"
                ),
                _ => panic!("`{query}` (strict: {strict}): {rows:?}, not {expected:?}"),
            }
        }
    }
}

/// Nothing is known of the properties of a store without a read of each, so an aggregate that must
/// know them gets a row per match there, for the same work as with a column that forces one.
#[test]
fn an_aggregate_over_a_store_reads_a_row_per_match() {
    let memory = graph_value(in_memory());
    let store = handle(store().with_label_lists().with_kept_degrees());
    let forced = ", ELEMENT_ID(x) || '' AS forced";
    for (label, aggregates, strict) in [
        (
            "Person",
            "SUM(r.a) AS s, AVG(r.a) AS a, COUNT(*) AS n",
            false,
        ),
        ("Person", "MIN(r.a) AS s, COUNT(r.a) AS n", false),
        ("Person", "MAX(r.i) AS s, COUNT(*) AS n", false),
        ("City", "SUM(r.a) AS s, COUNT(r.a) AS n", true),
    ] {
        let query = |more: &str| {
            format!(
                "SELECT x, {aggregates} FROM GRAPH_TABLE (g MATCH (x:{label}) -[]- (y) COLUMNS \
                 (ELEMENT_ID(x) AS i, x.age AS a{more})) AS r GROUP BY r.i AS x"
            )
        };
        let grouped = both(&store, strict, usize::MAX, &query(""));
        assert_eq!(grouped, both(&store, strict, usize::MAX, &query(forced)));
        let (rows, _) = both(&memory, strict, usize::MAX, &query(""));
        match rows {
            Ok(rows) => assert_eq!(grouped.0, Ok(rows)),
            Err(error) => {
                assert!(strict && error.contains("found no value"), "{error}");
                assert_eq!(grouped.0, Err(error));
            }
        }
    }
}

fn rows(columns: &str) -> String {
    format!("SELECT VALUE r FROM GRAPH_TABLE (g {columns}) AS r")
}

fn handle(store: ShardedTestStore) -> Value {
    graph_value(GraphStoreHandle::new(store))
}

#[test]
fn every_kind_of_graph_keeps_the_rules_of_a_store() {
    let labels = ["Person", "Admin", "City", "Knows", "Inside", "Of", "Nobody"];
    let keys = [SeedKey::Int(25), SeedKey::Int(1), SeedKey::Str("Ann")];
    check_store(&store(), &labels, &keys).expect("the store");
    check_store(&store().with_label_lists(), &labels, &keys).expect("the store with label lists");
    check_store(&store().with_seeds(), &labels, &keys).expect("the store with an index");
    check_store(&store().with_label_counts(), &labels, &keys).expect("the store with counts");
    check_store(&store().with_degrees(), &labels, &keys).expect("the store with degrees");
    check_store(&GraphStoreHandle::new(store().with_seeds()), &labels, &keys).expect("a handle");
    let broken = check_store(&backward_store(), &labels, &keys);
    assert!(broken.is_err(), "an index in the wrong order");

    let mut graph = in_memory();
    check_store(&graph, &labels, &keys).expect("a graph value");
    // Undirected edges, a self-loop among them, and edges with no label
    graph = GraphBuilder::new()
        .node("a", ["Person"], None)
        .node("b", Vec::<String>::new(), Some(Value::from(1)))
        .edge("u", "a", "b", ["Knows"], None, EdgeDirection::Undirected)
        .edge("v", "b", "a", ["Knows"], None, EdgeDirection::Undirected)
        .edge("w", "a", "a", ["Knows"], None, EdgeDirection::Undirected)
        .edge(
            "d",
            "b",
            "b",
            Vec::<String>::new(),
            None,
            EdgeDirection::Directed,
        )
        .build()
        .expect("a graph");
    check_store(&graph, &labels, &keys).expect("a graph with undirected edges");
    check_store(&**graph.topology(), &labels, &keys).expect("a topology");
}

/// A store that lists the nodes of a label gives the rows of one that does not, for one unit less
/// for each node without the label.
#[test]
fn a_label_list_of_the_store_saves_a_scan() {
    let scanned = handle(store());
    let listed = handle(store().with_label_lists());
    // A conjunction and a union are read by a scan in both.
    for (label, without) in [
        ("Person", 2),
        ("City", 5),
        ("Knows", 6),
        ("Person&Admin", 0),
        ("Person|City", 0),
    ] {
        let text = rows(&format!("MATCH (x:{label}) COLUMNS (ELEMENT_ID(x) AS i)"));
        for strict in [false, true] {
            let (expected, scan) = both(&scanned, strict, usize::MAX, &text);
            let (found, used) = both(&listed, strict, usize::MAX, &text);
            assert_eq!(found, expected, "{text}");
            assert_eq!(used + without, scan, "{text}");
        }
    }
}

/// Wherever the store fails, the query is an error on each engine and never a short answer.
#[test]
fn a_store_failure_is_an_error_at_every_call() {
    /// More calls than any of the queries makes.
    const ENOUGH: u64 = 10_000;
    let failures = [
        "the graph store failed while matching path pattern 1 of 1",
        "the graph store failed while matching path pattern 1 of 2",
        "the graph store failed while matching path pattern 2 of 2",
        "the graph store failed while reading a property",
        "the graph store failed",
    ];
    let texts = [
        rows("MATCH (x:Person WHERE x.age > 26) -[e:Knows]-> (y) COLUMNS (ELEMENT_ID(y) AS i, y.name AS n, e IS LABELED Of AS l)"),
        rows("MATCH (x WHERE x.age = 25) -[e]- (y) COLUMNS (y.name AS n)"),
        rows("MATCH ANY SHORTEST (x WHERE x.name = 'Ann') -[e:Knows]->* (y) COLUMNS (y.name AS n)"),
        rows("MATCH (x:Person) -[:Knows]-> (y), (y) -[:Inside]-> (z) COLUMNS (x.name AS n)"),
        rows("MATCH TRAIL (x WHERE x.name = 'Ann') -[e:Knows]->{1,2} (y) COLUMNS (COUNT(e.w) AS c)"),
        "SELECT COUNT(*) AS n FROM GRAPH_TABLE (g MATCH (x) -> (y) -> (z) COLUMNS (1 AS k)) AS r"
            .to_string(),
        "SELECT COUNT(*) AS n FROM (g MATCH (x:Person)) AS r".to_string(),
        "SELECT COUNT(*) AS n FROM (g MATCH (x) -[:Knows]-> (y)) AS r".to_string(),
        "SELECT VALUE r FROM (g MATCH (x:Person) -[e]-> (y)) AS r".to_string(),
        "SELECT i, COUNT(*) AS n FROM GRAPH_TABLE (g MATCH (x) -[:Knows]-> (y) COLUMNS (x.name AS i)) AS r GROUP BY r.i AS i"
            .to_string(),
        // This one counts its matches per element in strict mode too.
        "SELECT i, COUNT(*) AS n FROM GRAPH_TABLE (g MATCH (x) -[:Knows]-> (y) COLUMNS (ELEMENT_ID(x) AS i)) AS r GROUP BY r.i AS i"
            .to_string(),
        // This one counts its last step as soon as a path reaches it.
        "SELECT i, COUNT(*) AS n FROM GRAPH_TABLE (g MATCH (x) -[:Knows]-> (y) -[:Knows]-> (z) COLUMNS (ELEMENT_ID(x) AS i)) AS r GROUP BY r.i AS i"
            .to_string(),
        "SELECT VALUE r FROM (g MATCH ANY SHORTEST (x WHERE x.name = 'Ann') -[e]->+ (y WHERE y.name = 'Cy')) AS r".to_string(),
    ];
    // A store that keeps no counts or lists by label has its nodes read instead, and one with no
    // degrees has its edges listed.
    let stores = [
        || store().with_seeds(),
        || {
            store()
                .with_seeds()
                .with_label_lists()
                .with_label_counts()
                .with_degrees()
        },
    ];
    for (text, stored) in texts
        .iter()
        .flat_map(|t| stores.iter().map(move |s| (t, s)))
    {
        for strict in [false, true] {
            let expected = both(&handle(stored()), strict, usize::MAX, text).0;
            for vm in [false, true] {
                let run = |calls| {
                    let graph = handle(stored().failing_after(calls));
                    match vm {
                        false => eval(&graph, strict, usize::MAX, text).0,
                        true => vm_runner::run_vm(&graph, strict, usize::MAX, text).result,
                    }
                };
                let at = |calls| format!("`{text}` (strict: {strict}, VM: {vm}), call {calls}");
                let mut failed = 0;
                for calls in 0..ENOUGH {
                    match run(calls) {
                        Err(e) if failures.iter().any(|f| e.ends_with(f)) => failed += 1,
                        done => {
                            assert_eq!(done.is_ok(), expected.is_ok(), "{}: {done:?}", at(calls));
                            if let (Ok(rows), Ok(expected)) = (done, &expected) {
                                assert_eq!(&rows, expected, "{}", at(calls));
                                break;
                            }
                        }
                    }
                }
                assert!(failed > 0, "{} does not fail", at(0));
            }
        }
    }
}

/// Checks that `text` stops with the budget error at `limit`.
#[track_caller]
fn over_budget(store: ShardedTestStore, limit: usize, text: &str) {
    let error = both(&handle(store), false, limit, text)
        .0
        .expect_err("a budget error");
    assert!(error.contains("passed its limit"), "{text}: {error}");
}

/// A count that asks the store for degrees gives what listing the edges gives. It charges each
/// edge that the store reads for a degree, and one unit per degree when the store reads none.
#[test]
fn a_degree_is_charged_for_the_edges_it_reads() {
    /// The edges from the hub, which is one path of the first step per node that leads to it.
    const SPOKES: usize = 30;
    const INTO: usize = 3;
    let hub = || {
        let mut store = store().node("hub", &["Hub"], &[]);
        for i in 0..SPOKES {
            store = store.node(&format!("s{i}"), &[], &[]);
            store = store.edge("hub", "Spoke", &format!("s{i}"));
        }
        for i in 0..INTO {
            store = store.node(&format!("i{i}"), &["Source"], &[]);
            store = store.edge(&format!("i{i}"), "Feeds", "hub");
        }
        store
    };
    for text in [
        "SELECT COUNT(*) AS n FROM GRAPH_TABLE (g MATCH (a:Source) -[:Feeds]-> (h) -[:Spoke]-> (s) COLUMNS (1 AS k)) AS r",
        "SELECT i, COUNT(*) AS n FROM GRAPH_TABLE (g MATCH (a:Source) -[:Feeds]-> (h) -[:Spoke]-> (s) COLUMNS (ELEMENT_ID(h) AS i)) AS r GROUP BY r.i AS i",
    ] {
        let run = |store| both(&handle(store), false, usize::MAX, text);
        let (listed, listing) = run(hub());
        let (kept, one_each) = run(hub().with_kept_degrees());
        let (read, each_edge) = run(hub().with_degrees());
        assert!(listed.is_ok(), "{text}: {listed:?}");
        assert_eq!(kept, listed, "{text}");
        assert_eq!(read, listed, "{text}");
        assert_eq!(each_edge - one_each, INTO * (SPOKES - 1), "{text}");
        // Listing also keeps each path it counts.
        assert!(each_edge < listing, "{text}: {each_edge}, listing {listing}");
        over_budget(hub().with_degrees(), each_edge - 1, text);
    }
    // A search for a path from both ends asks for the degrees of the nodes it reaches.
    let text = "SELECT VALUE r FROM (g MATCH ANY SHORTEST (x WHERE x.name = 'Ann') -[e]->+ (y WHERE y.name = 'Cy')) AS r";
    let run = |store| both(&handle(store), false, usize::MAX, text);
    let (kept, one_each) = run(store().with_kept_degrees());
    let (read, each_edge) = run(store().with_degrees());
    assert!(kept.is_ok(), "{kept:?}");
    assert_eq!(read, kept);
    assert!(each_edge > one_each, "{each_edge} and {one_each}");
    over_budget(store().with_degrees(), each_edge - 1, text);
}

/// A grouped count of two steps charges the last step of a path before it reads the edges of the
/// next path. So a query whose budget is too small and whose store fails may stop for either
/// reason, but it never gives rows.
#[test]
fn a_counted_last_step_stops_for_the_first_reason_it_meets() {
    /// The edges that the store reads for the degree of the hub, more than all other work.
    const SPOKES: usize = 100;
    const TEXT: &str = "SELECT i, COUNT(*) AS n FROM GRAPH_TABLE (g MATCH (a:Source) -[:Feeds]-> (h) -[:Spoke]-> (s) COLUMNS (ELEMENT_ID(a) AS i)) AS r GROUP BY r.i AS i";
    let hub = || {
        let mut store = ShardedTestStore::new(3).node("hub", &[], &[]);
        for i in 0..SPOKES {
            store = store.node(&format!("s{i}"), &[], &[]);
            store = store.edge("hub", "Spoke", &format!("s{i}"));
        }
        for source in ["i0", "i1"] {
            store = store.node(source, &["Source"], &[]);
            store = store.edge(source, "Feeds", "hub");
        }
        store.with_label_lists().with_degrees()
    };
    let (rows, work) = both(&handle(hub()), true, usize::MAX, TEXT);
    assert!(rows.is_ok(), "{rows:?}");
    for vm in [false, true] {
        let run = |calls, limit| {
            let graph = handle(hub().failing_after(calls));
            if vm {
                let run = vm_runner::run_vm(&graph, true, limit, TEXT);
                return (run.result, run.used);
            }
            eval(&graph, true, limit, TEXT)
        };
        // The work before each call that can fail.
        let before: Vec<usize> = (0..)
            .map(|calls| run(calls, usize::MAX))
            .take_while(|(result, _)| result.is_err())
            .map(|(_, used)| used)
            .collect();
        // Between the two degrees, the store reads the edges of the second source. Were both
        // sources extended first, the second degree would be the only call there.
        let between = SPOKES..2 * SPOKES;
        let between = before.iter().filter(|used| between.contains(used)).count();
        assert!(between > 1, "VM {vm}: {before:?}");
        for (calls, before) in (0..).zip(&before) {
            for limit in [0, 1, SPOKES / 2, SPOKES, SPOKES + 50, work - 1, work] {
                let error = run(calls, limit).0.expect_err("an error");
                let reason = if *before > limit {
                    "passed its limit"
                } else {
                    "the graph store failed"
                };
                let at = format!("VM {vm}, {calls} calls, limit {limit}");
                assert!(error.contains(reason), "{at}: {error}");
            }
        }
    }
}

/// A graph with `parallel` edges from each of `nodes` nodes to each, itself too, which computes its
/// edges.
struct Complete {
    nodes: u64,
    parallel: u64,
    /// Whether it says that node 0 has 5 steps and each other node 1, which breaks a rule.
    wrong_degrees: bool,
    degree_reads_edges: bool,
    /// The edges read, for a list or for a degree.
    read: Cell<u64>,
}

/// PartiQL may call it from a callback, so a two-step count may ask it for degrees in a scan.
impl GraphStore for Complete {
    type Node = u64;
    type Edge = u64;
    type Label = u32;
    type Prop = u32;
    type Native = NoNative;

    const REENTRANT: bool = true;

    fn node_count(&self) -> u64 {
        self.nodes
    }

    fn label(&self, _: &str, _: ElemKind) -> Result<Option<u32>, StoreError> {
        Ok(None)
    }

    fn prop(&self, _: &str) -> Result<Option<u32>, StoreError> {
        Ok(None)
    }

    fn for_each_prop_name<F>(&self, _: F) -> Result<(), StoreError>
    where
        F: FnMut(&str, u32) -> ControlFlow<()>,
    {
        Ok(())
    }

    fn has_label(&self, _: ElemKey, _: u32) -> Result<bool, StoreError> {
        Ok(false)
    }

    fn has_any_label(&self, _: ElemKey) -> Result<bool, StoreError> {
        Ok(false)
    }

    fn ends(&self, edge: u64) -> Result<EdgeEnds<u64>, StoreError> {
        Ok(EdgeEnds {
            from: edge / self.nodes % self.nodes,
            to: edge % self.nodes,
            direction: EdgeDirection::Directed,
        })
    }

    fn for_each_node<F>(&self, f: F) -> Result<(), StoreError>
    where
        F: FnMut(u64) -> ControlFlow<()>,
    {
        let _ = (0..self.nodes).try_for_each(f);
        Ok(())
    }

    fn for_each_neighbor<F>(
        &self,
        node: u64,
        dir: Adjacent,
        _: Option<u32>,
        mut f: F,
    ) -> Result<(), StoreError>
    where
        F: FnMut(u64, u64) -> ControlFlow<()>,
    {
        let _ = (0..self.nodes * self.parallel).try_for_each(|step| {
            self.read.set(self.read.get() + 1);
            let other = step % self.nodes;
            let first = (step - other) * self.nodes;
            match dir {
                Adjacent::Out => f(first + node * self.nodes + other, other),
                Adjacent::In => f(first + other * self.nodes + node, other),
                Adjacent::Undirected => ControlFlow::Break(()),
            }
        });
        Ok(())
    }

    fn degree(&self, node: u64, _: Adjacent, _: Option<u32>) -> Option<Result<u64, StoreError>> {
        let steps = self.nodes * self.parallel;
        if self.degree_reads_edges {
            self.read.set(self.read.get() + steps);
        }
        Some(Ok(match (self.wrong_degrees, node) {
            (false, _) => steps,
            (true, 0) => 5,
            (true, _) => 1,
        }))
    }

    fn degree_reads_edges(&self) -> bool {
        self.degree_reads_edges
    }

    fn read(&self, _: ElemKey, _: u32) -> Result<PropRead<'_, NoNative>, StoreError> {
        Ok(PropRead::Missing)
    }

    fn for_each_prop<F>(&self, _: ElemKey, _: F) -> Result<(), StoreError>
    where
        F: FnMut(&str, PropRead<'_, NoNative>) -> ControlFlow<()>,
    {
        Ok(())
    }

    fn element_id(&self, elem: ElemKey) -> Result<Cow<'_, str>, StoreError> {
        Ok(Cow::Owned(format!("{elem:?}")))
    }
}

/// `(a) -[e]-> (b)`, with the names of the three.
fn out_step(names: [&str; 3]) -> TripleStepMatch<StringGraphTypes> {
    let node = || NodeFilter {
        label: LabelFilter::Always,
        filter: ValueFilter::Always,
    };
    let [a, e, b] = names.map(|name| BindSpec(name.to_string()));
    TripleStepMatch {
        binders: (a, e, b),
        spec: TripleStepFilter {
            dir: DirectionFilter::R,
            triple: TripleFilter {
                lhs: node(),
                e: EdgeFilter {
                    label: LabelFilter::Always,
                    filter: ValueFilter::Always,
                },
                rhs: node(),
            },
        },
        filter: ValueFilter::Always,
        path_mode: PathMode::Walk,
    }
}

/// `(a) -> (b) -> (c)` is counted from the degrees of each `b` when they cost no edge. That count
/// is charged at its end, so a store that reads edges for a degree is not asked for it: it would
/// read the whole graph whatever the budget is.
#[test]
fn a_two_step_count_reads_no_more_edges_than_the_budget_and_one_node_has() {
    const NODES: u64 = 20;
    let pattern = PathPatternMatch::Concat(
        vec![
            PathPatternMatch::Match(out_step(["a", "_e", "b"])),
            PathPatternMatch::Match(out_step(["b", "_f", "c"])),
        ],
        ValueFilter::Always,
        PathMode::Walk,
    );
    let count = |degree_reads_edges, limit| {
        let store = Complete {
            nodes: NODES,
            parallel: 1,
            wrong_degrees: false,
            degree_reads_edges,
            read: Cell::new(0),
        };
        let host = Ends {
            ends: [0, 0],
            limit,
        };
        let evaluator = GraphEvaluator::new(StoreEngine::new(&store, &host));
        let rows = evaluator.count_rows(&pattern);
        let error = evaluator.engine().stop_error();
        (rows.filter(|_| error.is_none()), error, store.read.get())
    };
    let paths = usize::try_from(NODES.pow(3)).ok();
    assert_eq!(count(false, usize::MAX), (paths, None, 0));
    let (rows, error, _) = count(true, usize::MAX);
    assert_eq!((rows, error), (paths, None));
    for limit in [0, 1, 10, 100] {
        let (_, error, read) = count(true, limit);
        assert!(
            matches!(error, Some(GraphError::LimitExceeded { .. })),
            "{limit}: {error:?}"
        );
        assert!(read <= limit as u64 + NODES, "{limit}: {read} edges");
    }
}

/// The step back to a bound node reads the edges of one end, and those of the other for their order.
/// Each read stops at the budget, even where the store has more edges than it says.
#[test]
fn a_step_to_a_bound_node_stops_at_the_budget_when_the_degrees_are_wrong() {
    let (nodes, parallel) = (20, 50);
    let edges = nodes * parallel;
    for (limit, done) in [(edges + 10, false), (3 * edges, true)] {
        let store = Complete {
            nodes,
            parallel,
            wrong_degrees: true,
            degree_reads_edges: false,
            read: Cell::new(0),
        };
        let host = Ends {
            ends: [0, 0],
            limit: limit as usize,
        };
        let evaluator = GraphEvaluator::new(StoreEngine::new(&store, &host));
        let engine = evaluator.engine();
        let step = engine.convert_path_match(&out_step(["a", "_e", "b"]));
        let mut steps = vec![];
        let found = engine.expand_to(&0, &step, &1, true, &mut steps);
        assert_eq!(found.is_ok(), done, "{limit}");
        assert_eq!(engine.stop_error().is_none(), done, "{limit}");
        assert!(
            done || store.read.get() <= limit + 5,
            "{} edges",
            store.read.get()
        );
        assert!(!done || steps.len() as u64 == parallel);
    }
}

/// A count of the rows of `(g MATCH ...)` reads no payload, so it does not fail on one that the
/// store cannot read.
#[test]
fn a_count_reads_no_payload() {
    let run = |select: &str, calls| {
        let graph = handle(store().with_label_counts().failing_after(calls));
        let text = format!("SELECT {select} FROM (g MATCH (x:Person)) AS r");
        let eval = eval(&graph, false, usize::MAX, &text).0;
        [
            eval,
            vm_runner::run_vm(&graph, false, usize::MAX, &text).result,
        ]
    };
    // The calls that a count makes, and no more.
    let calls = (0..100)
        .find(|calls| run("COUNT(*) AS n", *calls).iter().all(Result::is_ok))
        .expect("a count");
    assert!(run("VALUE r", calls).iter().all(Result::is_err));
    assert_eq!(run("COUNT(*) AS n", calls), run("COUNT(*) AS n", u64::MAX));
}

/// An index of the store gives the rows of a scan, for less work, and its budget errors are the
/// same on both engines.
#[test]
fn an_index_of_the_store_seeds_the_head() {
    let scanned = handle(store());
    let seeded = handle(store().with_seeds());
    for columns in [
        "MATCH (x WHERE x.age = 25) COLUMNS (x.name AS n)",
        "MATCH (x:Person WHERE x.name = 'Ann') -[e]-> (y) COLUMNS (ELEMENT_ID(y) AS i)",
    ] {
        let text = rows(columns);
        let (expected, scan) = both(&scanned, false, usize::MAX, &text);
        let (found, seed) = both(&seeded, false, usize::MAX, &text);
        assert_eq!(found, expected, "{text}");
        assert!(seed < scan, "{text}: {seed} units, a scan {scan}");
        for limit in 0..=seed {
            let limited = both(&seeded, false, limit, &text).0;
            assert_eq!(
                limited.is_ok(),
                limit == seed,
                "{text} at {limit}: {limited:?}"
            );
        }
        // A strict read of a property that a node does not have is an error, which a scan finds.
        let strict = both(&seeded, true, usize::MAX, &text);
        assert_eq!(strict, both(&scanned, true, usize::MAX, &text), "{text}");
    }
    // No node has a property that the store does not know, so nothing is scanned.
    let unknown = rows("MATCH (x WHERE x.\"nothing\" = 1) COLUMNS (x.\"name\" AS n)");
    assert_eq!(both(&scanned, false, 0, &unknown).1, 0);
}

/// Looking an unquoted name up reads every property name of the store, once per run of the match.
#[test]
fn looking_a_name_up_is_charged() {
    let graph = handle(store());
    let quoted = "GRAPH_TABLE (g MATCH (x:Nobody) COLUMNS (x.\"name\" AS n)) AS r";
    let unquoted = quoted.replace('"', "");
    let query = |table: &str| format!("SELECT VALUE r FROM <<1, 2>> AS t, {table}");
    let all = both(&graph, false, usize::MAX, &query(quoted)).1 + 2 * NAMES;
    let (rows, used) = both(&graph, false, all, &query(&unquoted));
    assert!(rows.is_ok(), "{rows:?}");
    assert_eq!(used, all);
    for limit in 0..all {
        let error = both(&graph, false, limit, &query(&unquoted))
            .0
            .expect_err("an error");
        assert!(
            error.contains("passed its limit") && error.ends_with("path pattern 1 of 1"),
            "{error}"
        );
    }
}

/// A caller that catches a store's panic gets no more rows from the query. `run_vm` checks it.
#[test]
#[cfg_attr(not(panic = "unwind"), ignore = "a panic ends the process")]
fn a_query_ends_when_its_store_panics() {
    let query = "SELECT VALUE r FROM <<1, 2, 3>> AS t, GRAPH_TABLE (g MATCH (x WHERE x.age > 26) -[e:Knows]-> (y) COLUMNS (y.name AS n)) AS r";
    let mut panics = 0;
    loop {
        let graph = handle(store().panicking_at(panics));
        let run = catch_unwind(AssertUnwindSafe(|| {
            vm_runner::run_vm(&graph, false, usize::MAX, query)
        }));
        match run {
            Ok(done) => {
                assert!(done.result.is_ok(), "{:?}", done.result);
                break;
            }
            Err(panic) => {
                let text = panic.downcast_ref::<String>().expect("a message");
                assert!(text.contains("the store panics"), "call {panics}: {text}");
            }
        }
        panics += 1;
    }
    assert!(panics > 0, "no call panics");
}

/// A store with several nodes of one name, which its index gives in the wrong order.
fn backward_store() -> ShardedTestStore {
    (0..5).fold(store().with_backward_seeds(), |store, i| {
        store.node(&format!("twin {i}"), &[], &[("name", text("Ann"))])
    })
}

#[test]
fn an_index_in_the_wrong_order_is_an_error() {
    let store = backward_store();
    let query = rows("MATCH (x WHERE x.name = 'Ann') COLUMNS (ELEMENT_ID(x) AS i)");
    let error = both(&handle(store), false, usize::MAX, &query).0;
    let error = error.expect_err("an error");
    assert!(
        error.ends_with("the graph store broke its contract while matching path pattern 1 of 1: a seed list was not in node order"),
        "{error}"
    );
}

/// An unquoted property name reads the first property of the element that matches ignoring case, and
/// a quoted one is exact, wherever the graph is kept and in every way to read it.
#[test]
fn an_unquoted_name_reads_the_first_property_that_matches() {
    let nodes: [(&str, &[(&str, &str)]); 5] = [
        ("both", &[("name", "low"), ("Name", "up")]),
        ("turned", &[("Name", "up"), ("name", "low")]),
        ("upper", &[("Name", "up")]),
        ("lower", &[("name", "low")]),
        ("neither", &[("other", "x")]),
    ];
    let graphs = |nodes: &[(&str, &[(&str, &str)])]| {
        let mut store = ShardedTestStore::new(2);
        let mut memory = GraphBuilder::new();
        for (id, props) in nodes {
            let values: Vec<_> = props.iter().map(|(n, v)| (*n, text(v))).collect();
            store = store.node(id, &["N"], &values);
            let payload: Tuple = props.iter().map(|(n, v)| (*n, Value::from(*v))).collect();
            memory = memory.node(*id, ["N"], Some(Value::from(payload)));
        }
        let memory = Value::from(Graph::from(memory.build().expect("graph")));
        (memory, store)
    };
    // What `x.name`, `x."name"` and `x."Name"` read of each node.
    let reads = |id: &str| match id {
        "both" => [Some("low"), Some("low"), Some("up")],
        "turned" => [Some("up"), Some("low"), Some("up")],
        "upper" => [Some("up"), None, Some("up")],
        "lower" => [Some("low"), Some("low"), None],
        _ => [None; 3],
    };
    // One node at a time, then all in one graph, where the spellings are also on different nodes
    let sets = nodes.iter().map(std::slice::from_ref).chain([&nodes[..]]);
    for set in sets {
        let (memory, store) = graphs(set);
        let (_, seeded) = graphs(set);
        let kept = [memory, handle(store), handle(seeded.with_seeds())];
        for (at, name) in ["name", "\"name\"", "\"Name\""].into_iter().enumerate() {
            let read: Vec<_> = set.iter().map(|(id, _)| (*id, reads(id)[at])).collect();
            let absent = read.iter().any(|(_, v)| v.is_none());
            let mut values: Vec<_> = read.iter().filter_map(|(_, v)| *v).collect();
            values.sort_unstable();
            let ups: Vec<_> = values.iter().filter(|v| **v == "up").copied().collect();
            for (query, expected) in [
                (format!("SELECT VALUE r.n FROM GRAPH_TABLE (g MATCH (x) COLUMNS (x.{name} AS n)) AS r"), &values),
                (format!("SELECT VALUE r.x.{name} FROM (g MATCH (x)) AS r"), &values),
                (format!("SELECT VALUE r.n FROM GRAPH_TABLE (g MATCH (x WHERE x.{name} = 'up') COLUMNS (x.{name} AS n)) AS r"), &ups),
                (format!("SELECT VALUE r.n FROM GRAPH_TABLE (g MATCH (x WHERE 'up' = x.{name} AND 1 = 1) COLUMNS (x.{name} AS n)) AS r"), &ups),
                (format!("SELECT VALUE r.x.{name} FROM (g MATCH (x WHERE x.{name} = 'up')) AS r"), &ups),
                (format!("SELECT VALUE r.x.{name} FROM (g MATCH (x) WHERE EXISTS(SELECT 1 FROM <<1>> AS t WHERE x.{name} = 'up')) AS r"), &ups),
            ] {
                for graph in &kept {
                    for strict in [false, true] {
                        let found = both(graph, strict, usize::MAX, &query).0;
                        if strict && absent {
                            assert!(found.is_err(), "`{query}` of {set:?}");
                            continue;
                        }
                        let mut found: Vec<_> = found
                            .expect(&query)
                            .into_iter()
                            .filter(|v| *v != Value::Missing)
                            .collect();
                        found.sort();
                        let expected: Vec<_> = expected.iter().map(|v| Value::from(*v)).collect();
                        assert_eq!(found, expected, "`{query}` of {set:?}, strict: {strict}");
                    }
                }
            }
        }
    }
}

/// The value of property `v`, or the error of reading it.
fn read(scalar: ScalarRef<'static>) -> Result<Value, String> {
    let store = ShardedTestStore::new(1).node("a", &[], &[("v", TestValue::Scalar(scalar))]);
    let graph = handle(store);
    let whole = "SELECT VALUE r.x.v FROM (g MATCH (x)) AS r";
    let one = both(
        &graph,
        false,
        usize::MAX,
        "SELECT VALUE r.v FROM GRAPH_TABLE (g MATCH (x) COLUMNS (x.v AS v)) AS r",
    )
    .0;
    assert_eq!(one, both(&graph, false, usize::MAX, whole).0);
    one.map(|rows| rows.into_iter().next().expect("a row"))
}

#[test]
fn a_value_out_of_range_is_an_error() {
    assert_eq!(read(ScalarRef::Bool(true)), Ok(Value::from(true)));
    assert_eq!(read(ScalarRef::UInt(7)), Ok(Value::from(7)));
    assert_eq!(read(ScalarRef::Float(1.5)), Ok(Value::from(1.5)));
    assert_eq!(read(ScalarRef::Str("Ann".into())), Ok(Value::from("Ann")));
    assert_eq!(
        read(ScalarRef::UInt(u64::MAX)),
        Ok(Value::from(Decimal::from(u64::MAX)))
    );
    let decimal = |mantissa, scale| read(ScalarRef::Decimal { mantissa, scale });
    assert_eq!(decimal(-1234, 2), Ok(Value::from(Decimal::new(-1234, 2))));
    let time = |nanos, offset_minutes| {
        read(ScalarRef::Timestamp {
            nanos,
            offset_minutes,
        })
    };
    assert!(time(1_500_000_000, None).is_ok());
    assert!(time(1_500_000_000, Some(-90)).is_ok());
    let past = |what| {
        Err(format!(
            "a property in this graph has a {what} that PartiQL cannot hold"
        ))
    };
    let end = |r: Result<Value, String>| {
        r.map_err(|e| e.trim_start_matches("Illegal State: ").to_string())
    };
    assert_eq!(end(decimal(i128::MAX, 0)), past("decimal"));
    assert_eq!(end(decimal(1, 200)), past("decimal"));
    assert_eq!(end(time(i128::MAX, None)), past("timestamp"));
    assert_eq!(end(time(0, Some(i16::MAX))), past("timestamp"));
}

/// A store equals only itself, however many handles it has.
#[test]
fn a_store_is_one_value() {
    let one = GraphStoreHandle::new(store());
    let graphs = |h: &GraphStoreHandle| graph_value(h.clone());
    let list = vec![graphs(&one), graphs(&one), handle(store())];
    assert_eq!(list[0], list[1]);
    assert_ne!(list[0], list[2]);
    let distinct = "SELECT COUNT(*) AS n FROM (SELECT DISTINCT VALUE x FROM g AS x) AS y";
    let count = both(&Value::from(Bag::from(list)), false, usize::MAX, distinct).0;
    assert_eq!(
        count,
        Ok(Value::from(Bag::from(vec![Value::from(tuple![("n", 2)])])))
    );
}

/// A host whose WHERE `i` is true for the node `ends[i]`.
struct Ends {
    ends: [u64; 2],
    limit: usize,
}

impl GraphHost for Ends {
    fn declared_variables(&self) -> usize {
        3
    }

    fn max_graph_bindings(&self) -> usize {
        self.limit
    }

    fn graph_work(&self) -> Option<&GraphWork> {
        None
    }

    fn filter(
        &self,
        filters: &[FilterId],
        singles: &[(&str, ElemKey)],
        _: &[(&str, &[ElemKey])],
    ) -> bool {
        let is = |f: &FilterId| singles[0].1 == ElemKey::Node(self.ends[f.0 as usize]);
        filters.iter().all(is)
    }
}

/// `(a WHERE <0>) (() -[e]-> ())+ (b WHERE <1>)`, or with the edge the other way.
fn pair(dir: DirectionFilter, kind: SearchKind) -> PathPatternMatch<StringGraphTypes> {
    let node = |name: &str, filter| {
        PathElement::Node(NodeMatch {
            binder: BindSpec(name.to_string()),
            spec: NodeFilter {
                label: LabelFilter::Always,
                filter,
            },
        })
    };
    let is = |i| ValueFilter::Filter(Box::new([FilterId(i)]));
    let edge = PathElement::Edge(EdgeStep {
        binder: BindSpec("e".to_string()),
        dir,
        edge: EdgeFilter {
            label: LabelFilter::Always,
            filter: ValueFilter::Always,
        },
    });
    let group = |elements, quantifier| PathGroup {
        elements,
        mode: PathMode::Walk,
        filter: ValueFilter::Always,
        quantifier,
        outside: vec![],
    };
    let any = || ValueFilter::Always;
    let body = group(
        vec![node("_x", any()), edge, node("_y", any())],
        Some((1, None)),
    );
    let whole = vec![
        node("a", is(0)),
        PathElement::Group(Box::new(body)),
        node("b", is(1)),
    ];
    PathPatternMatch::Selective(SearchPrefix::new(kind, NonZeroU32::MIN), group(whole, None))
}

/// The keys of the edges of each path from `ends[0]` to `ends[1]`, in order, and the work.
fn edges_on(
    store: &ShardedTestStore,
    ends: [u64; 2],
    pattern: &PathPatternMatch<StringGraphTypes>,
    path: SearchPath,
) -> (Vec<Value>, usize) {
    let _guard = set_search_path(path);
    let host = Ends {
        ends,
        limit: usize::MAX,
    };
    let evaluator = GraphEvaluator::new(StoreEngine::new(store, &host));
    let rows = evaluator.eval(pattern, |elem| match elem {
        GraphElement::Edge(edge) => Some(Cow::Owned(Value::from(edge.to_string()))),
        _ => None,
    });
    assert!(evaluator.engine().stop_error().is_none());
    let Value::Bag(rows) = rows else {
        panic!("a bag, not {rows:?}")
    };
    (rows.into_iter().collect(), evaluator.engine().work_done())
}

#[test]
fn a_search_from_both_ends_returns_the_path_of_one_from_the_source() {
    // 4 layers of 3 nodes, with 3 parallel edges from each node to each node of the next
    // layer. The store gives the edges that end at a node in another order than those that
    // start there, so among parallel edges the path must take the one the source gives first.
    let tied = || {
        let name = |layer: usize, at: usize| format!("n{layer}{at}");
        let mut store = ShardedTestStore::new(3);
        for (layer, at) in (0..4).flat_map(|l| (0..3).map(move |a| (l, a))) {
            store = store.node(&name(layer, at), &[], &[]);
        }
        for (layer, from) in (0..3).flat_map(|l| (0..3).map(move |a| (l, a))) {
            for to in [0, 1, 2, 2, 0, 1, 1, 2, 0] {
                store = store.edge(&name(layer, from), "To", &name(layer + 1, to));
            }
        }
        store
    };
    let (store, uncounted) = (tied().with_degrees(), tied());
    let mut ids = HashMap::new();
    let mut nodes = vec![];
    let read = store.for_each_node(|node| {
        nodes.push(node);
        ControlFlow::Continue(())
    });
    read.expect("nodes");
    for node in nodes {
        ids.insert(store.element_id(Elem::Node(node)).expect("an id"), node);
    }
    let (any, all) = (SearchKind::ShortestPaths, SearchKind::ShortestGroups);
    for (kind, to, paths) in [
        (any, "n10", 1),
        (any, "n21", 1),
        (any, "n32", 1),
        (any, "n01", 0),
        (all, "n10", 3),
        (all, "n21", 27),
        (all, "n32", 243),
    ] {
        let (from, to) = (ids["n00"], ids[to]);
        for (ends, dir) in [
            ([from, to], DirectionFilter::R),
            ([to, from], DirectionFilter::L),
        ] {
            let pattern = pair(dir, kind);
            let on = |store, path| edges_on(store, ends, &pattern, path);
            let expected = on(&store, SearchPath::FromSources);
            assert_eq!(expected.0.len(), paths);
            let both = on(&store, SearchPath::Auto);
            assert_eq!(both.0, expected.0);
            // It did search from both ends, which reads less when the path is long enough.
            if ends.contains(&ids["n32"]) {
                assert!(both.1 < expected.1, "{} and {}", both.1, expected.1);
            }
            // A store that cannot count a node's edges gets the search from the source.
            assert_eq!(on(&uncounted, SearchPath::Auto), expected);
        }
    }
}

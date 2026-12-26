//! A WHERE inside a pattern that reads variables declared outside it (SQL/PGQ features G041 and
//! G051). Each pattern must give the rows of the same pattern with its repetitions written out and
//! its conditions in the WHERE after the whole pattern, where every variable is bound. Both engines
//! and both forms of a graph match run it, over graphs in memory and in a store.

use partiql_catalog::catalog::PartiqlCatalog;
use partiql_eval::plan::EvaluationMode;
use partiql_graph_store::testkit::{ShardedTestStore, TestValue};
use partiql_graph_store::GraphStoreHandle;
use partiql_value::{tuple, EdgeDirection, Graph, GraphBuilder, Value};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use crate::common::{compile, lower, parse, CountingContext};

mod common;
mod vm_runner;

const LARGE: usize = 50_000_000;

/// The value `v` of each node, if it has one, and the edges: their ends and their value `w`.
struct Shape {
    nodes: Vec<Option<i64>>,
    edges: Vec<(usize, usize, i64)>,
}

impl Shape {
    fn random(rng: &mut StdRng, all_have_v: bool) -> Self {
        let count = rng.random_range(1..=5);
        let nodes = (0..count)
            .map(|_| (all_have_v || rng.random_bool(0.8)).then(|| rng.random_range(0..4)))
            .collect();
        let edges = (0..rng.random_range(0..=8))
            .map(|_| {
                let end = rng.random_range(0..count);
                (rng.random_range(0..count), end, rng.random_range(0..5))
            })
            .collect();
        Shape { nodes, edges }
    }

    fn in_memory(&self) -> Value {
        let mut g = GraphBuilder::new();
        for (i, v) in self.nodes.iter().enumerate() {
            let mut payload = tuple![("id", i as i64)];
            payload.extend(v.map(|v| ("v".to_string(), Value::from(v))));
            g = g.node(format!("n{i}"), ["N"], Some(Value::from(payload)));
        }
        for (i, (from, to, w)) in self.edges.iter().enumerate() {
            let ends = (format!("n{from}"), format!("n{to}"));
            let payload = Value::from(tuple![("w", *w)]);
            let directed = EdgeDirection::Directed;
            g = g.edge(
                format!("e{i}"),
                ends.0,
                ends.1,
                ["E"],
                Some(payload),
                directed,
            );
        }
        Value::from(Graph::from(g.build().expect("graph")))
    }

    /// The graph in the test store, whose edges have no properties.
    fn in_store(&self) -> Value {
        let mut store = ShardedTestStore::new(2);
        for (i, v) in self.nodes.iter().enumerate() {
            let mut fields = vec![("id", TestValue::Int(i as i64))];
            fields.extend(v.map(|v| ("v", TestValue::Int(v))));
            store = store.node(&format!("n{i}"), &["N"], &fields);
        }
        for (from, to, _) in &self.edges {
            store = store.edge(&format!("n{from}"), "E", &format!("n{to}"));
        }
        Value::Graph(Box::new(Graph::from(GraphStoreHandle::new(store))))
    }
}

/// The rows of `query` as sorted text, or nothing when it is an error, which must be the same on
/// both engines, as must the work.
fn run(
    graph: &Value,
    query: &str,
    strict: bool,
    budget: usize,
) -> (Result<Vec<String>, ()>, usize) {
    let mode = match strict {
        true => EvaluationMode::Strict,
        false => EvaluationMode::Permissive,
    };
    let sorted = |value: Value| {
        let mut rows: Vec<String> = value.into_iter().map(|v| v.to_string()).collect();
        rows.sort();
        rows
    };
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let lowered = lower(&catalog, &parse(query).expect("parse")).expect(query);
    let plan = compile(mode, &catalog, lowered).expect("compile");
    let ctx = CountingContext::new(tuple![("g", graph.clone())].into(), budget);
    let rows = plan.execute(&ctx).map(|r| sorted(r.result)).map_err(drop);
    let vm = vm_runner::run_vm(graph, strict, budget, query);
    assert_eq!(rows, vm.result.map(sorted).map_err(drop), "{query}");
    // The engines may stop at different points past a budget.
    assert!(rows.is_err() || ctx.used() == vm.used, "{query}");
    (rows, vm.used)
}

/// The query that gives the ids of `a`, `b` and `c` for each match of `pattern`, in either form.
fn ids(form: &str, pattern: &str, columns: [&str; 3]) -> String {
    let [a, b, c] = columns;
    match form {
        "GRAPH_TABLE" => format!(
            "SELECT * FROM GRAPH_TABLE (g MATCH {pattern} COLUMNS ({a}.id AS a, {b}.id AS b, {c}.id AS c)) AS r"
        ),
        _ => format!("SELECT r.{a}.id AS a, r.{b}.id AS b, r.{c}.id AS c FROM (g MATCH {pattern}) AS r"),
    }
}

/// A pattern to test, and what it equals: patterns whose rows it has together, each with the
/// variables that stand for `a`, `b` and `c`.
struct Case {
    pattern: &'static str,
    equals: Vec<(String, [&'static str; 3])>,
    /// Whether it has an aggregate, which only a `GRAPH_TABLE` has.
    aggregates: bool,
}

/// The path `(a) -[k1]-> (n1) -[k2]-> ... (b)` of `edges` edges, after `before`, where every `k`
/// meets `each`, which writes `K` for the edge, `X` for the node before it and `Y` for the one after.
fn chain(prefix: &str, edges: usize, each: &str) -> String {
    let node = |i: usize| match i {
        0 => "a".to_string(),
        i if i == edges => "b".to_string(),
        i => format!("n{i}"),
    };
    let mut path = format!("{prefix}(a)");
    let mut all = vec![];
    for i in 1..=edges {
        path += &format!("-[k{i}]->({})", node(i));
        let each = each.replace('K', &format!("k{i}"));
        all.push(each.replace('X', &node(i - 1)).replace('Y', &node(i)));
    }
    format!("{path} WHERE {}", all.join(" AND "))
}

fn one(pattern: &'static str, equal: &str) -> Case {
    Case {
        pattern,
        equals: vec![(equal.to_string(), ["a", "b", "b"])],
        aggregates: false,
    }
}

fn cases() -> Vec<Case> {
    let abb = ["a", "b", "b"];
    let abc = ["a", "b", "c"];
    let lengths = |pattern, prefix: &str, most: usize, each: &str, columns| Case {
        pattern,
        equals: (1..=most)
            .map(|n| (chain(prefix, n, each), columns))
            .collect(),
        aggregates: false,
    };
    let with_zero = |mut case: Case, zero: (&str, [&'static str; 3])| {
        case.equals.push((zero.0.to_string(), zero.1));
        case
    };
    let with_c = |case: Case| Case {
        equals: case.equals.into_iter().map(|(p, _)| (p, abc)).collect(),
        ..case
    };
    // Two repetitions of one or two edges each, with the node where the second one starts.
    let nested = |pattern, tests: [&str; 6], aggregates| {
        let paths = [1, 2, 2, 3, 3, 4].map(|n| chain("", n, "true"));
        Case {
            pattern,
            equals: paths
                .into_iter()
                .zip(tests)
                .map(|(path, test)| (format!("{path} AND {test}"), abb))
                .collect(),
            aggregates,
        }
    };
    vec![
        // No quantifier: one path pattern
        one("(a) -[k WHERE k.w > a.v]-> (b)", "(a) -[k]-> (b) WHERE k.w > a.v"),
        one("(a WHERE a.v < b.v) -[k]-> (b)", "(a) -[k]-> (b) WHERE a.v < b.v"),
        one("(a) -[k WHERE k.w > b.v]-> (b WHERE b.v > a.v)", "(a) -[k]-> (b) WHERE k.w > b.v AND b.v > a.v"),
        one("((a) -[k]-> (m) WHERE k.w > b.v) -> (b)", "(a) -[k]-> (m) -> (b) WHERE k.w > b.v"),
        one("ANY SHORTEST (a WHERE a.v < b.v) -[k]-> (b)", "ANY SHORTEST ((a) -[k]-> (b) WHERE a.v < b.v)"),
        // Several path patterns
        with_c(one("(c), (a) -[k WHERE k.w > c.v]-> (b)", "(c), (a) -[k]-> (b) WHERE k.w > c.v")),
        with_c(one("(a WHERE a.v <= b.v) -> (c), (b WHERE b.v <= c.v)", "(a) -> (c), (b) WHERE a.v <= b.v AND b.v <= c.v")),
        one("(a) -> (b), (b) -[k WHERE k.w > a.v]-> (d)", "(a) -> (b), (b) -[k]-> (d) WHERE k.w > a.v"),
        // Declared before the repetition, after it, and both
        lengths("(a) -[k WHERE k.w > a.v]->{1,3} (b)", "", 3, "K.w > a.v", abb),
        lengths("(a) -[k WHERE k.w > b.v]->{1,3} (b)", "", 3, "K.w > b.v", abb),
        lengths("(a) ((x) -> (y WHERE y.v <= b.v AND y.v >= x.v)){1,3} (b)", "", 3, "Y.v <= b.v AND Y.v >= X.v", abb),
        lengths("TRAIL (a) ((x) -[k]-> (y) WHERE k.w > b.v AND y.v >= a.v){1,3} (b)", "TRAIL ", 3, "K.w > b.v AND Y.v >= a.v", abb),
        with_zero(
            lengths("(a) -[k WHERE k.w > b.v]->{0,2} (b)", "", 2, "K.w > b.v", abb),
            ("(a)", ["a", "a", "a"]),
        ),
        // The repeated part reads nothing of its own
        with_zero(
            lengths("(a) -[WHERE b.v > 1]->{0,2} (b)", "", 2, "b.v > 1", abb),
            ("(a)", ["a", "a", "a"]),
        ),
        // Declared in another path pattern, or in both
        lengths("(c), (a) -[k WHERE k.w > c.v]->{1,3} (b)", "(c), ", 3, "K.w > c.v", abc),
        lengths("(a) -[k WHERE k.w > c.v]->{1,2} (b), (c)", "(c), ", 2, "K.w > c.v", abc),
        lengths("(c), (a) ((x) -[k WHERE k.w > c.v AND k.w > b.v]-> (y WHERE y.v >= x.v)){1,2} (b)", "(c), ", 2, "K.w > c.v AND K.w > b.v AND Y.v >= X.v", abc),
        lengths("(b) -> (c), (a) -[k WHERE k.w > b.v]->{1,2} (b)", "(b) -> (c), ", 2, "K.w > b.v", abc),
        with_zero(
            lengths("(c), (a) -[WHERE c.v > 1]->{0,2} (b)", "(c), ", 2, "c.v > 1", abc),
            ("(c), (a)", ["a", "a", "c"]),
        ),
        // One edge is matched by either part, so its path passes whatever `c` is.
        Case {
            pattern: "(c), (a) -[WHERE c.v > 1]->{0,1} () ->{0,1} (b)",
            equals: vec![
                ("(c), (a)".into(), ["a", "a", "c"]),
                ("(c), (a) -> (b)".into(), abc),
                ("(c), (a) -> () -> (b) WHERE c.v > 1".into(), abc),
            ],
            aggregates: false,
        },
        Case {
            pattern: "(c), (a) ->{0,1} () -[WHERE c.v > 1]->{0,1} (b)",
            equals: vec![
                ("(c), (a)".into(), ["a", "a", "c"]),
                ("(c), (a) -> (b)".into(), abc),
                ("(c), (a) -> () -> (b) WHERE c.v > 1".into(), abc),
            ],
            aggregates: false,
        },
        // Nested repetitions: variables of the outer repetition, before and after the inner one
        nested(
            "(a) ((x) -[k WHERE k.w > x.v AND k.w > b.v]->{1,2} (y)){1,2} (b)",
            [
                "k1.w > a.v AND k1.w > b.v",
                "k1.w > a.v AND k2.w > a.v AND k1.w > b.v AND k2.w > b.v",
                "k1.w > a.v AND k2.w > n1.v AND k1.w > b.v AND k2.w > b.v",
                "k1.w > a.v AND k2.w > n1.v AND k3.w > n1.v AND k1.w > b.v AND k2.w > b.v AND k3.w > b.v",
                "k1.w > a.v AND k2.w > a.v AND k3.w > n2.v AND k1.w > b.v AND k2.w > b.v AND k3.w > b.v",
                "k1.w > a.v AND k2.w > a.v AND k3.w > n2.v AND k4.w > n2.v AND k1.w > b.v AND k2.w > b.v AND k3.w > b.v AND k4.w > b.v",
            ],
            false,
        ),
        nested(
            "(a) ((x) -[k WHERE k.w > y.v]->{1,2} (y)){1,2} (b)",
            [
                "k1.w > b.v",
                "k1.w > b.v AND k2.w > b.v",
                "k1.w > n1.v AND k2.w > b.v",
                "k1.w > n1.v AND k2.w > b.v AND k3.w > b.v",
                "k1.w > n2.v AND k2.w > n2.v AND k3.w > b.v",
                "k1.w > n2.v AND k2.w > n2.v AND k3.w > b.v AND k4.w > b.v",
            ],
            false,
        ),
        // A list of the repetition itself, against a variable from outside
        nested(
            "(a) ((x) -[k]->{1,2} (y) WHERE SUM(k.w) > b.v + a.v){1,2} (b)",
            [
                "k1.w > b.v + a.v",
                "k1.w + k2.w > b.v + a.v",
                "k1.w > b.v + a.v AND k2.w > b.v + a.v",
                "k1.w > b.v + a.v AND k2.w + k3.w > b.v + a.v",
                "k1.w + k2.w > b.v + a.v AND k3.w > b.v + a.v",
                "k1.w + k2.w > b.v + a.v AND k3.w + k4.w > b.v + a.v",
            ],
            true,
        ),
    ]
}

#[test]
fn a_where_reads_variables_from_outside() {
    let mut rng = StdRng::seed_from_u64(41);
    let mut found = vec![0; cases().len()];
    for round in 0..30 {
        let complete = round % 2 == 0;
        let shape = Shape::random(&mut rng, complete);
        for graph in [shape.in_memory(), shape.in_store()] {
            for (i, case) in cases().iter().enumerate() {
                for form in ["GRAPH_TABLE", "MATCH"] {
                    if case.aggregates && form == "MATCH" {
                        continue;
                    }
                    let names = match case.pattern.contains("(c)") {
                        true => ["a", "b", "c"],
                        false => ["a", "b", "b"],
                    };
                    let query = ids(form, case.pattern, names);
                    let mut expected = vec![];
                    for (pattern, columns) in &case.equals {
                        let query = ids("GRAPH_TABLE", pattern, *columns);
                        expected.extend(run(&graph, &query, false, LARGE).0.expect("rows"));
                    }
                    expected.sort();
                    let (rows, used) = run(&graph, &query, false, LARGE);
                    assert_eq!(
                        rows,
                        Ok(expected.clone()),
                        "{query}\n{:?} {:?}",
                        shape.nodes,
                        shape.edges
                    );
                    found[i] += expected.len();
                    // Strict mode gives an error for an absent property, on both engines.
                    let in_store =
                        matches!(&graph, Value::Graph(g) if matches!(**g, Graph::Store(_)));
                    let strict = run(&graph, &query, true, LARGE).0;
                    if complete && !in_store {
                        assert_eq!(strict, Ok(expected), "{query}");
                    }
                    // Every budget below the work used is an error.
                    let budget = rng.random_range(0..used.max(1));
                    assert!(
                        used == 0 || run(&graph, &query, false, budget).0.is_err(),
                        "{query}"
                    );
                }
            }
        }
    }
    for (case, found) in cases().iter().zip(found) {
        assert!(found > 10, "{} gave {found} rows", case.pattern);
    }
}

/// An unbounded repetition under a search prefix ends on a cycle, and finds the pairs that some path
/// of at most as many edges as the graph has nodes joins.
#[test]
fn a_search_prefix_with_a_where_that_reads_from_outside() {
    let mut rng = StdRng::seed_from_u64(43);
    let mut found = 0;
    for _ in 0..60 {
        let graph = Shape::random(&mut rng, false).in_memory();
        for test in [
            "k.w > b.v",
            "k.w > a.v",
            "k.w > b.v AND k.w > a.v",
            "b.v > 1",
        ] {
            for form in ["GRAPH_TABLE", "MATCH"] {
                let abb = ["a", "b", "b"];
                let any = ids(
                    form,
                    &format!("ANY SHORTEST (a) -[k WHERE {test}]->+ (b)"),
                    abb,
                );
                let every = ids(form, &format!("(a) -[k WHERE {test}]->{{1,5}} (b)"), abb);
                let every = every.replacen("SELECT", "SELECT DISTINCT", 1);
                let rows = run(&graph, &any, false, LARGE).0;
                found += rows.as_ref().map_or(0, Vec::len);
                assert_eq!(rows, run(&graph, &every, false, LARGE).0, "{any}");
            }
        }
    }
    assert!(found > 100);
}

/// The error of planning `query`.
fn error(query: &str) -> String {
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    format!(
        "{:?}",
        lower(&catalog, &parse(query).expect("parse")).expect_err(query)
    )
}

#[test]
fn a_where_cannot_read_a_list_or_another_selective_path_from_outside() {
    for form in ["GRAPH_TABLE", "MATCH"] {
        let e = error(&ids(
            form,
            "(a) -[k]->{1,2} () -[l WHERE l.w > k.w]-> (b)",
            ["a", "b", "b"],
        ));
        assert!(
            e.contains("variable `k` is declared under a quantifier outside this WHERE"),
            "{e}"
        );
        let e = error(&ids(
            form,
            "(c), ANY SHORTEST (a) -[k WHERE k.w > c.v]->+ (b)",
            ["a", "b", "c"],
        ));
        assert!(e.contains("can reference only its own variables"), "{e}");
    }
}

/// The node `n0` to `n3` in a row, with their number as `id` and `v`, and edges with `w` from 0.
fn row() -> Value {
    let nodes = (0..4).map(Some).collect();
    let edges = (0..3).map(|i| (i, i + 1, i as i64)).collect();
    Shape { nodes, edges }.in_memory()
}

/// A subquery in a WHERE after the pattern reads a list too. One in a WHERE of an element may not,
/// but it may use the name for something else.
#[test]
fn a_subquery_reads_a_list_only_after_the_pattern() {
    let refused = "variable `k` is declared under a quantifier outside this WHERE";
    // The lengths of the lists `k` that pass, of the three paths of two or three edges
    for (test, expected) in [
        ("EXISTS(SELECT 1 FROM k AS x)", vec!["1", "1", "2"]),
        ("EXISTS(SELECT 1 FROM k AS x WHERE x.w = 0)", vec!["1", "2"]),
        (
            "EXISTS(SELECT 1 FROM <<0>> AS y, k AS x WHERE x.w = y)",
            vec!["1", "2"],
        ),
        (
            "EXISTS(SELECT 1 FROM <<1>> AS y WHERE EXISTS(SELECT 1 FROM k AS x WHERE x.w = y))",
            vec!["1", "2"],
        ),
        (
            "EXISTS(SELECT 1 FROM <<1>> AS y WHERE k IS MISSING)",
            vec![],
        ),
    ] {
        let after = format!("SELECT VALUE CARDINALITY(m.k) FROM (g MATCH (a) -[k]->{{1,2}} () -[l]-> (b) WHERE {test}) AS m");
        for strict in [false, true] {
            let rows = run(&row(), &after, strict, LARGE).0;
            assert_eq!(
                rows,
                Ok(expected.iter().map(|n| n.to_string()).collect()),
                "{after}"
            );
        }
        for pattern in [
            "(a) -[k]->{1,2} () -[l WHERE {}]-> (b)",
            "(a) -[k]->{1,2} () (() -[l]-> (b) WHERE {}){1,2}",
        ] {
            let e = error(&format!(
                "SELECT * FROM (g MATCH {}) AS m",
                pattern.replace("{}", test)
            ));
            assert!(e.contains(refused), "{test}: {e}");
        }
    }
    for (pattern, count) in [
        (
            "(a) -[k]->{1,2} () -[l WHERE EXISTS(SELECT 1 FROM <<1>> AS k WHERE k = 1)]-> (b)",
            "3",
        ),
        (
            "(a) -[k]->{1,2} () -[l WHERE EXISTS(SELECT 1 FROM <<1>> AS k WHERE k = 2)]-> (b)",
            "0",
        ),
        // `c` is of another path pattern, which this one may not read
        (
            "(c), ANY (a) -[l WHERE EXISTS(SELECT 1 FROM <<1>> AS c WHERE c = 1)]->+ (b)",
            "24",
        ),
    ] {
        let query = format!("SELECT VALUE COUNT(*) FROM (g MATCH {pattern}) AS m");
        assert_eq!(
            run(&row(), &query, false, LARGE).0,
            Ok(vec![count.to_string()]),
            "{query}"
        );
    }
    let e = error("SELECT * FROM (g MATCH (c), ANY (a) -[l WHERE EXISTS(SELECT 1 FROM <<1>> AS t WHERE c.v = t)]->+ (b)) AS m");
    assert!(e.contains("can reference only its own variables"), "{e}");
}

/// A variable of the pattern without a payload is MISSING in a subquery, not an outer variable with
/// its name.
#[test]
fn a_subquery_reads_no_outer_variable_for_one_without_a_payload() {
    let graph = GraphBuilder::new().node("n0", ["N"], None).build();
    let graph = Value::from(Graph::from(graph.expect("graph")));
    for (test, count) in [("a.v = 9", "0"), ("a IS MISSING", "1")] {
        let query = format!("SELECT VALUE (SELECT VALUE COUNT(*) FROM (g MATCH (a) WHERE EXISTS(SELECT 1 FROM <<1>> AS t WHERE {test})) AS m) FROM <<{{'v': 9}}>> AS a");
        assert_eq!(
            run(&graph, &query, false, LARGE).0,
            Ok(vec![format!("<< {count} >>")]),
            "{query}"
        );
    }
}

/// A graph match inside a clause of another one, with or without a subquery around it, reads its own
/// variables before outer ones with the same name.
#[test]
fn a_graph_match_inside_another_reads_its_own_variables() {
    for (query, expected) in [
        (
            "SELECT VALUE COUNT(*) FROM (g MATCH (a) -[e]->{1,2} () -[f WHERE EXISTS((g MATCH (e WHERE e.v = {})))]-> (b)) AS m",
            "3",
        ),
        (
            "SELECT VALUE COUNT(*) FROM (g MATCH (a) -[e]->{1,2} () -[f WHERE EXISTS(SELECT 1 FROM (g MATCH (e WHERE e.v = {})) AS t)]-> (b)) AS m",
            "3",
        ),
        (
            "SELECT VALUE COUNT(*) FROM (g MATCH (c), ANY (a) -[e WHERE EXISTS((g MATCH (c WHERE c.v = {})))]->+ (b)) AS m",
            "24",
        ),
        (
            "SELECT VALUE COUNT(*) FROM (g MATCH (a) WHERE EXISTS(SELECT 1 FROM GRAPH_TABLE (g MATCH (a) -[e]->{1,2} (b WHERE b.v = {}) COLUMNS (ELEMENT_ID(b) AS i, COUNT(e.w) AS n)) AS t)) AS m",
            "4",
        ),
        (
            "SELECT VALUE COUNT(*) FROM GRAPH_TABLE (g MATCH (a) -[e]->{1,2} (b) WHERE EXISTS((g MATCH (e WHERE e.v = {}))) COLUMNS (a.id AS i)) AS t",
            "5",
        ),
        (
            "SELECT VALUE COUNT(*) FROM GRAPH_TABLE (g MATCH (a) -[e]-> (b) WHERE EXISTS(SELECT 1 FROM GRAPH_TABLE (g MATCH (e WHERE e.v = {}) COLUMNS (ELEMENT_ID(e) AS i)) AS t) COLUMNS (a.id AS i)) AS t",
            "3",
        ),
    ] {
        // The row has a node whose `v` is 1, and none whose `v` is 9.
        for (v, expected) in [("1", expected), ("9", "0")] {
            let query = query.replace("{}", v);
            for strict in [false, true] {
                let rows = run(&row(), &query, strict, LARGE).0;
                assert_eq!(rows, Ok(vec![expected.to_string()]), "{query}");
            }
        }
    }
    // The graph before MATCH does not see the variables, and `e` is a list out there.
    for test in [
        "EXISTS((g MATCH (c WHERE CARDINALITY(e) = c.v)))",
        "EXISTS((e MATCH (e)))",
    ] {
        let e = error(&format!(
            "SELECT * FROM (g MATCH (a) -[e]->{{1,2}} () -[f WHERE {test}]-> (b)) AS m"
        ));
        assert!(e.contains("`e` is declared under a quantifier"), "{e}");
    }
}

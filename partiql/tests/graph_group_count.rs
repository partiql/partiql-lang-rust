//! A `GROUP BY` over a graph match that reads one element of each row. The matcher groups
//! the matches by that element while it matches, and the `GROUP BY` then groups one row per
//! element. These tests check, over random graphs, that each engine gives what it gives when it
//! builds a row per match, and that both engines do the same work.
//!
//! The reference has the column `ELEMENT_ID(a) || ''`, which raises no error but which the
//! planner does not prove cannot fail, or joins the match with one row, so its rows are built.

use partiql_catalog::catalog::PartiqlCatalog;
use partiql_eval::plan::EvaluationMode;
use partiql_graph::kernel::passes;
use partiql_graph::lower::{distinct_graph_match, grouped_graph_match};
use partiql_logical::{BindingsOp, Filter, ValueExpr};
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

/// Whether the match in the `EXISTS` of `SELECT 1 FROM t WHERE EXISTS (query)` gives a row per element.
fn is_distinct(query: &str, strict: bool) -> bool {
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let query = format!("SELECT 1 FROM t WHERE EXISTS ({query})");
    let plan = lower(&catalog, &parse(&query).expect("parse")).expect("lower");
    let call = plan.operators().iter().find_map(|op| match op {
        BindingsOp::Filter(Filter {
            expr: ValueExpr::Call(call),
        }) => Some(call),
        _ => None,
    });
    let [ValueExpr::SubQueryExpr(subquery)] = &call.expect("an EXISTS").arguments[..] else {
        panic!("no subquery in `{query}`");
    };
    let (mut scan, mut exprs) = (None, vec![]);
    for op in subquery.plan.operators() {
        match op {
            BindingsOp::Scan(_) => scan = Some(op),
            BindingsOp::Filter(filter) => exprs.push(&filter.expr),
            BindingsOp::Project(project) => exprs.extend(project.exprs.iter().map(|(_, e)| e)),
            _ => {}
        }
    }
    distinct_graph_match(scan.expect("a scan"), exprs, strict).is_some()
}

/// The match gives a row per element only when the subquery reads nothing else that differs from match
/// to match, and nothing it leaves out may fail.
#[test]
fn an_exists_that_reads_one_element_gets_a_row_per_element() {
    let query = |select, columns, condition| {
        format!(
            "SELECT {select} FROM GRAPH_TABLE (g MATCH (x)-[e]->(y) COLUMNS ({columns})) AS r \
             WHERE {condition}"
        )
    };
    for (select, columns, condition, permissive, strict) in [
        ("1", "y.k AS k", "r.k = t.k", true, true),
        (
            "r.k",
            "y.k AS k, y.j AS j",
            "t.k = r.k AND NOT (r.j < t.j)",
            true,
            true,
        ),
        // A column that is not read may fail in strict mode
        ("1", "y.k AS k, x.k AS j", "r.k = t.k", true, false),
        ("1", "y.k AS k, ELEMENT_ID(x) AS j", "r.k = t.k", true, true),
        (
            "1",
            "y.k AS k, x.k AS j",
            "r.k = t.k AND r.j = 1",
            false,
            false,
        ),
        ("r.j", "y.k AS k, x.k AS j", "r.k = t.k", false, false),
        ("1", "y.k + 1 AS k", "r.k = t.k", false, false),
        (
            "1",
            "y.k AS k",
            "r.k = t.k AND CHAR_LENGTH(t.s) = 1",
            false,
            false,
        ),
        ("1", "y.k AS k", "t.k = 1", false, false),
    ] {
        let query = query(select, columns, condition);
        assert_eq!(is_distinct(&query, false), permissive, "{query}");
        assert_eq!(is_distinct(&query, true), strict, "{query}");
    }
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
/// up to two labels on each element. Each node's payload is what `payload` gives for its labels.
fn random_graph(
    rng: &mut StdRng,
    node_payload: &mut dyn FnMut(&mut StdRng, &[&str]) -> Option<Value>,
) -> Value {
    fn some<'l>(rng: &mut StdRng, labels: [&'l str; 2]) -> Vec<&'l str> {
        labels
            .into_iter()
            .filter(|_| rng.random_bool(0.6))
            .collect()
    }
    let mut g = GraphBuilder::new();
    let nodes = rng.random_range(1..=6);
    for i in 0..nodes {
        let labels = some(rng, ["A", "B"]);
        let payload = node_payload(rng, &labels);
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
    for _ in 0..24 {
        let graph = random_graph(&mut rng, &mut |rng, _| payload(rng));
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
                // In strict mode, a key is grouped first when it cannot fail, or is a property of
                // a node that every node may have.
                let fails = ["e.k", ".w AS unread"].iter().any(|c| columns.contains(c));
                if fails || keys.contains(".z") || keys.contains("[0]") {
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
                let (grouped, reference) = (query(""), query(", <<1>> AS u"));
                check(&graph, false, &grouped, &reference);
                match keys {
                    "m.a.k AS x" => check(&graph, true, &grouped, &reference),
                    _ => assert!(!is_grouped(&grouped, true), "{grouped}"),
                }
            }
        }
    }
}

/// What a property holds at the nodes with one label.
#[derive(Debug, Clone, Copy)]
enum Kind {
    Int,
    /// Integers whose totals do not fit an INTEGER.
    Large,
    Str,
    Decimal,
    Float,
    /// Any of the above, NULL, or no property.
    Mixed,
}

const KINDS: [Kind; 6] = [
    Kind::Int,
    Kind::Large,
    Kind::Str,
    Kind::Decimal,
    Kind::Float,
    Kind::Mixed,
];

impl Kind {
    fn value(self, rng: &mut StdRng) -> Option<Value> {
        let at = rng.random_range(0..4);
        Some(match self {
            Kind::Int => Value::from([-3, 0, 1, 7][at]),
            Kind::Large => Value::from([i64::MAX, i64::MAX - 1, i64::MIN, 5][at]),
            Kind::Str => Value::from(["", "a", "b", "10"][at]),
            // Zero, which a sum may drop with its scale, and other scales.
            Kind::Decimal => Value::from(
                [(0, 2), (5, 0), (125, 2), (-10, 1)].map(|(n, scale)| Decimal::new(n, scale))[at],
            ),
            Kind::Float => Value::from([0.1, 0.7, 1e300, -2.0][at]),
            Kind::Mixed => match rng.random_range(0..=KINDS.len()) {
                0 => return None,
                1 => Value::Null,
                i => return KINDS[i - 2].value(rng),
            },
        })
    }
}

/// Every aggregate gives the value, of the same type and scale, and the error that it gives over a
/// row per match, whatever the property holds, and whether or not every node has the same kind.
#[test]
fn aggregates_of_an_element_first_give_the_same_values() {
    let mut rng = StdRng::seed_from_u64(0xA66);
    let mut kinds = vec![];
    for a in KINDS {
        kinds.extend(KINDS.map(|b| (a, b)));
    }
    for (i, (a, b)) in kinds.into_iter().enumerate() {
        let graph = random_graph(&mut rng, &mut |rng, labels| {
            let kind = match labels.contains(&"A") {
                true => a,
                false => b,
            };
            let mut payload = Tuple::from([("k", Value::from(rng.random_range(0..2)))]);
            if let Some(v) = kind.value(rng) {
                payload.insert("v", v);
            }
            Some(Value::from(payload))
        });
        let patterns = [
            "(a) -[e]-> (b)",
            "(a:A) -[e]- (b)",
            "(a:A|B) -[]-> (b:B) -[]- (c)",
            "(a) -[]- (b:A) -[]-> (c:B)",
            "(b WHERE b.v > 1) -[]- (a)",
            "TRAIL (a) -[]- (b) -[]- (c)",
        ];
        for pattern in [patterns[i % 6], patterns[(i + 1 + i / 6) % 6]] {
            for aggregates in [
                "SUM(#) AS s, AVG(#) AS a, COUNT(*) AS n",
                "MIN(#) AS s, MAX(#) AS a, COUNT(#) AS n",
                "COUNT(#) AS n, SUM(#) AS s, MAX(#) AS m",
            ] {
                for node in ["a", "b"] {
                    for (key, by) in [("x", " GROUP BY # AS x"), ("1 AS x", "")] {
                        let query = |from: &str, k: &str, v: &str| {
                            let aggregates = aggregates.replace('#', v);
                            let by = by.replace('#', k);
                            format!("SELECT {key}, {aggregates} FROM {from}{by}")
                        };
                        let table = |more: &str| {
                            let from = format!(
                                "GRAPH_TABLE (g MATCH {pattern} COLUMNS ({node}.v AS v, \
                                 {node}.k AS k{more})) AS r"
                            );
                            query(&from, "r.k", "r.v")
                        };
                        let whole = |more: &str| {
                            let from = format!("(g MATCH {pattern}) AS m{more}");
                            query(&from, &format!("m.{node}.k"), &format!("m.{node}.v"))
                        };
                        let (table, whole) = (
                            [table(""), table(", ELEMENT_ID(a) || '' AS reference")],
                            [whole(""), whole(", <<1>> AS u")],
                        );
                        for strict in [false, true] {
                            for [grouped, reference] in [&table, &whole] {
                                // A key that no aggregate reads must not fail in strict mode.
                                if strict && by.is_empty() && grouped.contains("COLUMNS") {
                                    assert!(!is_grouped(grouped, strict), "{grouped}");
                                    continue;
                                }
                                check(&graph, strict, grouped, reference);
                            }
                        }
                    }
                }
            }
        }
    }
}

/// The matches are grouped only over a graph where the property is what the aggregate needs at every
/// node that the variable may bind. A row per match is at least one unit of work each.
#[test]
fn a_graph_decides_whether_its_matches_are_grouped() {
    const PARALLEL: usize = 100;
    let graph = |a: Value, b: Value| {
        let node = |v| Some(Value::from(tuple![("k", 1), ("v", v)]));
        let mut g = GraphBuilder::new()
            .node("a", ["A"], node(a))
            .node("b", ["B"], node(b))
            .node("c", ["C"], None);
        for i in 0..PARALLEL {
            let id = format!("e{i}");
            g = g.edge(id, "a", "c", ["E"], None, EdgeDirection::Directed);
        }
        Value::from(Graph::from(g.build().expect("a graph")))
    };
    let (int, large, string) = (Value::from(2), Value::from(i64::MAX), Value::from("s"));
    let (zero, float) = (Value::from(Decimal::new(0, 2)), Value::from(0.1));
    let decimal = |n: i128| Value::from(Decimal::from_i128_with_scale(n, 0));
    let n = PARALLEL as i64;
    let max = i128::from(i64::MAX);
    for (label, aggregate, a, b, grouped, expected) in [
        ("A", "SUM", &int, &string, true, Value::from(2 * n)),
        ("A", "AVG", &int, &string, true, decimal(2)),
        ("A", "SUM", &large, &int, true, decimal(max * i128::from(n))),
        ("A", "AVG", &large, &int, true, decimal(max)),
        ("A", "MIN", &string, &int, true, string.clone()),
        ("A", "MAX", &int, &string, true, int.clone()),
        ("A", "COUNT", &string, &int, true, Value::from(n)),
        ("A|B", "SUM", &int, &large, true, Value::from(2 * n)),
        ("A|B", "SUM", &int, &string, false, Value::from(2 * n)),
        ("A|B", "MIN", &int, &string, false, int.clone()),
        ("!C", "SUM", &int, &string, false, Value::from(2 * n)),
        ("A", "SUM", &zero, &int, false, zero.clone()),
        ("A", "MAX", &float, &int, false, float.clone()),
    ] {
        let query = format!(
            "SELECT x, {aggregate}(r.v) AS v FROM GRAPH_TABLE (g MATCH (a:{label}) -[:E]-> (c) \
             COLUMNS (a.k AS k, a.v AS v)) AS r GROUP BY r.k AS x"
        );
        let graph = graph(a.clone(), b.clone());
        let row = Value::from(tuple![("x", 1), ("v", expected)]);
        for strict in [false, true] {
            assert!(is_grouped(&query, strict), "{query}");
            for (engine, run) in [("eval", eval as fn(&_, _, _, &_) -> _), ("VM", vm)] {
                let (rows, used): Outcome = run(&graph, strict, usize::MAX, &query);
                let at = format!("{engine}, strict {strict}, {a:?}, {b:?}: {query}");
                let expected: Result<_, String> = Ok(Value::from(Bag::from(vec![row.clone()])));
                assert_eq!(format!("{rows:?}"), format!("{expected:?}"), "{at}");
                assert_eq!(used < PARALLEL, grouped, "{at}: {used} units");
            }
        }
    }
}

/// A graph value keeps what is known of its properties, and a query that needs none of it reads no
/// property to learn it.
#[test]
fn a_graph_is_checked_once_and_only_for_a_query_that_asks() {
    let node = |v: i64| Some(Value::from(tuple![("k", 1), ("v", v)]));
    for engine in [eval as fn(&_, _, _, &_) -> Outcome, vm] {
        let graph = GraphBuilder::new()
            .node("a", ["A"], node(1))
            .node("b", ["A"], node(2))
            .edge("e", "a", "b", ["E"], None, EdgeDirection::Directed);
        let graph = Value::from(Graph::from(graph.build().expect("a graph")));
        let run = |aggregate: &str| {
            let query = format!(
                "SELECT x, {aggregate} AS v FROM (g MATCH (a:A) -[]-> (b)) AS m GROUP BY m.a.k AS x"
            );
            assert!(is_grouped(&query, false), "{query}");
            engine(&graph, false, usize::MAX, &query).0.expect("rows");
            passes()
        };
        let before = passes();
        assert_eq!(run("COUNT(*)"), before);
        assert_eq!(run("COUNT(m.a.v)"), before);
        assert_eq!(run("SUM(m.a.v)"), before + 1);
        assert_eq!(run("MAX(m.a.v)"), before + 1);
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

/// The rows of the grouped match are enough for the VM's GROUP BY to aggregate them as it reads them, and then to stop.
/// Each counts as often as its node has matches.
#[test]
fn many_rows_of_a_grouped_match_keep_their_counts() {
    let (repeated, unique) = (10_000, 20_000);
    let mut graph = GraphBuilder::new().node("b", ["B"], None);
    for i in 0..repeated + unique {
        let k = match i < repeated {
            true => i % 100,
            false => i,
        };
        let id = format!("a{i}");
        graph = graph.node(&*id, ["A"], Some(Value::from(tuple![("k", k), ("v", i)])));
        for j in 0..1 + i % 3 {
            let edge = format!("e{i}x{j}");
            graph = graph.edge(edge, &*id, "b", ["E"], None, EdgeDirection::Directed);
        }
    }
    let graph = Value::from(Graph::from(graph.build().expect("a graph")));
    let query = |more: &str| {
        format!(
            "SELECT x, COUNT(*) AS n, SUM(r.v) AS s, AVG(r.v) AS a FROM GRAPH_TABLE (g MATCH \
             (a:A) -[:E]-> (b) COLUMNS (a.k AS k, a.v AS v{more})) AS r GROUP BY r.k AS x"
        )
    };
    let (grouped, reference) = (query(""), query(", ELEMENT_ID(a) || '' AS reference"));
    assert!(is_grouped(&grouped, false) && !is_grouped(&reference, false));
    let expected = eval(&graph, false, usize::MAX, &reference).0;
    assert!(expected.is_ok());
    for (engine, run) in [("eval", eval as fn(&_, _, _, &_) -> Outcome), ("VM", vm)] {
        // Not `assert_eq`, which would print every group
        assert!(
            run(&graph, false, usize::MAX, &grouped).0 == expected,
            "{engine}"
        );
    }
}

/// A value that is no graph is scanned as one row, whose count is 1.
#[test]
fn a_value_that_is_not_a_graph_is_one_group() {
    let query = |columns: &str| {
        format!(
            "SELECT x, COUNT(*) AS n, SUM(r.y) AS s, MIN(r.y) AS m FROM GRAPH_TABLE (g MATCH \
             (a) -[e]-> (b) COLUMNS ({columns})) AS r GROUP BY r.x AS x"
        )
    };
    let grouped = query("ELEMENT_ID(a) AS x, a.y AS y");
    let reference = query("ELEMENT_ID(a) AS x, a.y AS y, ELEMENT_ID(a) || '' AS reference");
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
        format!("SELECT x, SUM(r.x + 1) AS n FROM {two} GROUP BY r.x AS x"),
        format!("SELECT x, SUM(DISTINCT r.x) AS n FROM {two} GROUP BY r.x AS x"),
        format!("SELECT x, EVERY(r.x) AS n FROM {two} GROUP BY r.x AS x"),
        format!("SELECT x, COUNT(NULL) AS n FROM {two} GROUP BY r.x AS x"),
        format!("SELECT x, SUM(r.x) AS n FROM {} GROUP BY r.x AS x", from("e.k AS x")),
        format!("SELECT x, MIN(r.x) AS n FROM {} GROUP BY r.x AS x", from("7 AS x, a.k AS y")),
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

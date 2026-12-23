//! Path search prefixes (SQL/PGQ §9.8, §10.5): `ANY`, `ANY k`, `ANY SHORTEST`, `ALL SHORTEST`,
//! `SHORTEST k`, `SHORTEST k GROUP` and `KEEP`. Each case runs in both modes.

use partiql_catalog::catalog::PartiqlCatalog;
use partiql_catalog::context::SystemContext;
use partiql_eval::eval::BasicContext;
use partiql_eval::plan::EvaluationMode;
use partiql_value::{tuple, DateTime, EdgeDirection, Graph, GraphBuilder, Value};

use crate::common::{compile, lower, parse, CountingContext};

mod common;
mod vm_runner;

/// A graph of nodes with an `id` each, and edges `(id, from, to, directed, w)`, whose payload
/// has `id` and, when given, `w`.
fn graph(nodes: &[&str], edges: &[(&str, &str, &str, bool, Option<i64>)]) -> Value {
    let none = Vec::<String>::new;
    let mut g = GraphBuilder::new();
    for n in nodes {
        g = g.node(n.to_string(), none(), Some(Value::from(tuple![("id", *n)])));
    }
    for (id, from, to, directed, w) in edges {
        let payload = match w {
            Some(w) => tuple![("id", *id), ("w", *w)],
            None => tuple![("id", *id)],
        };
        let direction = if *directed {
            EdgeDirection::Directed
        } else {
            EdgeDirection::Undirected
        };
        g = g.edge(
            id.to_string(),
            from.to_string(),
            to.to_string(),
            none(),
            Some(Value::from(payload)),
            direction,
        );
    }
    Value::from(Graph::from(g.build().expect("graph")))
}

fn mode(strict: bool) -> EvaluationMode {
    if strict {
        EvaluationMode::Strict
    } else {
        EvaluationMode::Permissive
    }
}

/// The rows of `query` over `g`, each written as text, sorted, or the errors.
fn try_rows(
    g: &Value,
    query: &str,
    strict: bool,
    limit: usize,
) -> Result<Vec<String>, Vec<String>> {
    let parsed = parse(query).expect("parse");
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let lowered = lower(&catalog, &parsed).expect("lower");
    let plan = compile(mode(strict), &catalog, lowered)
        .map_err(|e| e.errors.iter().map(|e| e.to_string()).collect::<Vec<_>>())?;
    let sys = SystemContext {
        now: DateTime::from_system_now_utc(),
    };
    let ctx =
        BasicContext::new(tuple![("g", g.clone())].into(), sys).with_max_graph_bindings(limit);
    let result = vm_runner::checked(
        g,
        strict,
        limit,
        query,
        || {
            plan.execute(&ctx)
                .map_err(|e| e.errors.iter().map(|e| e.to_string()).collect::<Vec<_>>())
        },
        |r| &r.result,
    )?;
    let Value::Bag(bag) = result.result else {
        panic!("`{query}` gave {:?}", result.result);
    };
    let mut rows: Vec<String> = bag
        .into_iter()
        .map(|v| v.to_string().replace("{ ", "{").replace(" }", "}"))
        .collect();
    rows.sort();
    Ok(rows)
}

/// The rows of `query` over `g` in both modes, which agree, under the default budget.
#[track_caller]
fn rows(g: &Value, query: &str) -> Vec<String> {
    let permissive =
        try_rows(g, query, false, 1_000_000).unwrap_or_else(|e| panic!("`{query}`: {e:?}"));
    let strict = try_rows(g, query, true, 1_000_000).unwrap_or_else(|e| panic!("`{query}`: {e:?}"));
    assert_eq!(permissive, strict, "`{query}` in the two modes");
    permissive
}

#[track_caller]
fn check(g: &Value, query: &str, expected: &[&str]) {
    let mut expected: Vec<String> = expected.iter().map(|s| s.to_string()).collect();
    expected.sort();
    assert_eq!(rows(g, query), expected, "`{query}`");
}

/// `a` reaches `d` by two paths of 2 edges, through `b` or `c`, and one of 3, through `x` and
/// `y`. `d` goes on to `z`.
fn diamond() -> Value {
    graph(
        &["a", "b", "c", "d", "x", "y", "z"],
        &[
            ("ab", "a", "b", true, Some(1)),
            ("ac", "a", "c", true, Some(5)),
            ("bd", "b", "d", true, Some(1)),
            ("cd", "c", "d", true, Some(5)),
            ("ax", "a", "x", true, Some(1)),
            ("xy", "x", "y", true, Some(1)),
            ("yd", "y", "d", true, Some(1)),
            ("dz", "d", "z", true, Some(1)),
        ],
    )
}

fn from_a(prefix: &str, columns: &str) -> String {
    format!(
        "SELECT VALUE r FROM GRAPH_TABLE (g MATCH {prefix} (s WHERE s.id = 'a') -[e]->* (t WHERE t.id = 'd') COLUMNS ({columns})) AS r"
    )
}

#[test]
fn a_shortest_path_per_partition() {
    // §9.8 GR 12 and 13: ANY SHORTEST keeps one shortest path of each partition, one first
    // vertex and one last vertex.
    let g = diamond();
    let q = "SELECT VALUE r FROM GRAPH_TABLE (g MATCH p = ANY SHORTEST (s WHERE s.id = 'a') -[e]->* (t) COLUMNS (t.id AS t, PATH_LENGTH(p) AS n)) AS r";
    check(
        &g,
        q,
        &[
            "{'t': 'a', 'n': 0}",
            "{'t': 'b', 'n': 1}",
            "{'t': 'c', 'n': 1}",
            "{'t': 'd', 'n': 2}",
            "{'t': 'x', 'n': 1}",
            "{'t': 'y', 'n': 2}",
            "{'t': 'z', 'n': 3}",
        ],
    );
    // The first path reached wins a tie: `ab` comes before `ac` in adjacency order.
    check(
        &g,
        &from_a("ANY SHORTEST", "MIN(e.id) AS lo, MAX(e.id) AS hi"),
        &["{'lo': 'ab', 'hi': 'bd'}"],
    );
    for prefix in ["ANY", "ANY 1", "SHORTEST 1"] {
        check(&g, &from_a(prefix, "COUNT(e.id) AS n"), &["{'n': 2}"]);
    }
}

#[test]
fn counted_paths_and_groups() {
    let g = diamond();
    // ALL SHORTEST is every path of the shortest length.
    check(
        &g,
        &from_a("ALL SHORTEST", "MAX(e.id) AS hi, COUNT(e.id) AS n"),
        &["{'hi': 'bd', 'n': 2}", "{'hi': 'cd', 'n': 2}"],
    );
    check(
        &g,
        &from_a("SHORTEST GROUP", "MAX(e.id) AS hi, COUNT(e.id) AS n"),
        &["{'hi': 'bd', 'n': 2}", "{'hi': 'cd', 'n': 2}"],
    );
    // §9.8 GR 13: SHORTEST 2 GROUP keeps every path of the 2 smallest lengths, 2 and 3.
    check(
        &g,
        &from_a("SHORTEST 2 GROUP", "MAX(e.id) AS hi, COUNT(e.id) AS n"),
        &[
            "{'hi': 'bd', 'n': 2}",
            "{'hi': 'cd', 'n': 2}",
            "{'hi': 'yd', 'n': 3}",
        ],
    );
    // SHORTEST 3 and ANY 3 are the 3 shortest; ANY 5 finds every path there is.
    for prefix in ["SHORTEST 3", "ANY 3", "ANY 5", "SHORTEST 3 GROUPS"] {
        check(
            &g,
            &from_a(prefix, "MAX(e.id) AS hi, COUNT(e.id) AS n"),
            &[
                "{'hi': 'bd', 'n': 2}",
                "{'hi': 'cd', 'n': 2}",
                "{'hi': 'yd', 'n': 3}",
            ],
        );
    }
    check(
        &g,
        &from_a("SHORTEST 2", "MAX(e.id) AS hi, COUNT(e.id) AS n"),
        &["{'hi': 'bd', 'n': 2}", "{'hi': 'cd', 'n': 2}"],
    );
}

#[test]
fn selection_runs_before_the_graph_pattern_where() {
    let g = diamond();
    // §4.7.6: the graph pattern WHERE runs after selection, so it can empty a partition.
    check(
        &g,
        "SELECT VALUE r FROM GRAPH_TABLE (g MATCH ANY SHORTEST (s WHERE s.id = 'a') -[e]->* (t WHERE t.id = 'd') WHERE COUNT(e.id) = 3 COLUMNS (COUNT(e.id) AS n)) AS r",
        &[],
    );
    // §9.8 GR 9: a WHERE inside the pattern runs before selection, so the next shortest wins.
    check(
        &g,
        "SELECT VALUE r FROM GRAPH_TABLE (g MATCH ANY SHORTEST ((s WHERE s.id = 'a') -[e]->{1,5} (t WHERE t.id = 'd') WHERE COUNT(e.id) = 3) COLUMNS (COUNT(e.id) AS n)) AS r",
        &["{'n': 3}"],
    );
    // The shortest walk fails the sum; the cheaper 3-edge one passes.
    check(
        &g,
        "SELECT VALUE r FROM GRAPH_TABLE (g MATCH ANY SHORTEST ((s WHERE s.id = 'a') -[e]->{1,5} (t WHERE t.id = 'd') WHERE SUM(e.w) < 3) COLUMNS (COUNT(e.id) AS n, SUM(e.w) AS w)) AS r",
        &["{'n': 2, 'w': 2}"],
    );
    check(
        &g,
        "SELECT VALUE r FROM GRAPH_TABLE (g MATCH ANY SHORTEST ((s WHERE s.id = 'a') -[e WHERE e.id <> 'ab']->{1,5} (t WHERE t.id = 'd') WHERE SUM(e.w) < 10) COLUMNS (COUNT(e.id) AS n, SUM(e.w) AS w)) AS r",
        &["{'n': 3, 'w': 3}"],
    );
}

#[test]
fn an_absent_property_rejects_an_edge() {
    // In PERMISSIVE mode, `e.w` of an edge with no `w` is MISSING, so `e.w > 0` is not TRUE
    // and the edge is not taken. In STRICT mode it is an error. `ab` has no `w`, so the shortest path goes through `c`.
    let g = graph(
        &["a", "b", "c", "d"],
        &[
            ("ab", "a", "b", true, None),
            ("bd", "b", "d", true, Some(1)),
            ("ac", "a", "c", true, Some(1)),
            ("cd", "c", "d", true, Some(1)),
        ],
    );
    let q = "SELECT VALUE r FROM GRAPH_TABLE (g MATCH ANY SHORTEST (s WHERE s.id = 'a') -[e WHERE e.w > 0]->* (t WHERE t.id = 'd') COLUMNS (MAX(e.id) AS hi)) AS r";
    assert_eq!(
        try_rows(&g, q, false, 1_000_000),
        Ok(vec!["{'hi': 'cd'}".to_string()])
    );
    // In STRICT mode, the absent path step is an error, as for any PartiQL path.
    let errors = try_rows(&g, q, true, 1_000_000).expect_err("a path step error");
    assert!(
        errors
            .iter()
            .any(|e| e.starts_with("Illegal State: path step ")),
        "{errors:?}"
    );
}

#[test]
fn quantifier_bounds_under_a_prefix() {
    // `a` has an edge to `b`, and `b` and `c` form a 2-cycle.
    let g = graph(
        &["a", "b", "c"],
        &[
            ("ab", "a", "b", true, None),
            ("bc", "b", "c", true, None),
            ("cb", "c", "b", true, None),
        ],
    );
    let q = |quant: &str, target: &str| {
        format!("SELECT VALUE r FROM GRAPH_TABLE (g MATCH p = ANY SHORTEST (s WHERE s.id = 'a') -[]->{quant} (t WHERE t.id = '{target}') COLUMNS (PATH_LENGTH(p) AS n)) AS r")
    };
    // Zero iterations: the path of no edges from `a` to itself.
    check(&g, &q("{0,3}", "a"), &["{'n': 0}"]);
    check(&g, &q("*", "b"), &["{'n': 1}"]);
    // A lower bound skips the 1-edge path, and walks the cycle to reach it.
    check(&g, &q("{2,5}", "b"), &["{'n': 3}"]);
    check(&g, &q("{3,}", "b"), &["{'n': 3}"]);
    check(&g, &q("{2,}", "c"), &["{'n': 2}"]);
    check(&g, &q("{3,}", "c"), &["{'n': 4}"]);
    check(&g, &q("+", "a"), &[]);
    // From `b`, back to itself around the cycle.
    check(
        &g,
        "SELECT VALUE r FROM GRAPH_TABLE (g MATCH p = ANY SHORTEST (s WHERE s.id = 'b') -[]->+ (s) COLUMNS (PATH_LENGTH(p) AS n)) AS r",
        &["{'n': 2}"],
    );
    check(
        &g,
        "SELECT VALUE r FROM GRAPH_TABLE (g MATCH p = ANY SHORTEST TRAIL (s WHERE s.id = 'b') -[]->+ (t WHERE t.id = 'b') COLUMNS (PATH_LENGTH(p) AS n)) AS r",
        &["{'n': 2}"],
    );
    check(
        &g,
        "SELECT VALUE r FROM GRAPH_TABLE (g MATCH p = ANY SHORTEST ACYCLIC (s WHERE s.id = 'b') -[]->+ (t WHERE t.id = 'b') COLUMNS (PATH_LENGTH(p) AS n)) AS r",
        &[],
    );
}

#[test]
fn path_modes_and_different_edges() {
    // `a` and `b` have two edges between them, both ways, and `b` an edge to `c`.
    let g = graph(
        &["a", "b", "c"],
        &[
            ("ab", "a", "b", true, None),
            ("ba", "b", "a", true, None),
            ("bc", "b", "c", true, None),
        ],
    );
    // NOTE 121: under DIFFERENT EDGES, one edge cannot bind twice in one path.
    check(
        &g,
        "SELECT VALUE r FROM GRAPH_TABLE (g MATCH DIFFERENT EDGES ANY SHORTEST () -[e]-> () -[e]-> () COLUMNS (e.id AS e)) AS r",
        &[],
    );
    // Without it, `e` joins only a self-loop, which this graph has none of.
    check(
        &g,
        "SELECT VALUE r FROM GRAPH_TABLE (g MATCH ANY SHORTEST () -[e]-> () -[e]-> () COLUMNS (e.id AS e)) AS r",
        &[],
    );
    // Shortest trails from `a` to every node, `a` itself by going round.
    let q = |prefix: &str| {
        format!("SELECT VALUE r FROM GRAPH_TABLE (g MATCH {prefix} (s WHERE s.id = 'a') -[e]->+ (t) COLUMNS (t.id AS t, COUNT(e.id) AS n)) AS r")
    };
    let expected = [
        "{'t': 'a', 'n': 2}",
        "{'t': 'b', 'n': 1}",
        "{'t': 'c', 'n': 2}",
    ];
    check(&g, &q("ANY SHORTEST TRAIL"), &expected);
    check(&g, &q("ANY SHORTEST SIMPLE"), &expected);
    check(&g, &q("DIFFERENT EDGES ANY SHORTEST"), &expected);
    check(&g, &q("ANY SHORTEST ACYCLIC"), &expected[1..]);
    // ANY 2 under DIFFERENT EDGES: the walks a, b, a, b and so on repeat an edge.
    check(&g, &q("DIFFERENT EDGES ANY 2"), &expected);
    check(
        &g,
        &q("ANY 2"),
        &[
            "{'t': 'a', 'n': 2}",
            "{'t': 'a', 'n': 4}",
            "{'t': 'b', 'n': 1}",
            "{'t': 'b', 'n': 3}",
            "{'t': 'c', 'n': 2}",
            "{'t': 'c', 'n': 4}",
        ],
    );
}

#[test]
fn undirected_and_either_direction() {
    let g = graph(
        &["a", "b", "c", "d"],
        &[
            ("ab", "a", "b", false, None),
            ("cb", "c", "b", true, None),
            ("cd", "c", "d", true, None),
        ],
    );
    let q = |edge: &str| {
        format!("SELECT VALUE r FROM GRAPH_TABLE (g MATCH p = ANY SHORTEST (s WHERE s.id = 'a') {edge} (t WHERE t.id = 'd') COLUMNS (PATH_LENGTH(p) AS n)) AS r")
    };
    check(&g, &q("-[]-*"), &["{'n': 3}"]);
    check(&g, &q("~[]~*"), &[]);
    check(&g, &q("<-[]->*"), &[]);
    check(
        &g,
        "SELECT VALUE r FROM GRAPH_TABLE (g MATCH p = ANY SHORTEST (s WHERE s.id = 'b') <-[]->* (t WHERE t.id = 'd') COLUMNS (PATH_LENGTH(p) AS n)) AS r",
        &["{'n': 2}"],
    );
}

#[test]
fn a_selective_pattern_joins_on_its_boundary() {
    // The selective pattern starts from the vertices the first pattern binds to `s` (seeded),
    // and gives the rows the same query gives with the join outside the GRAPH_TABLE.
    let g = diamond();
    let joined = rows(
        &g,
        "SELECT VALUE r FROM GRAPH_TABLE (g MATCH (x WHERE x.id = 'a') -[]-> (s), ANY SHORTEST (s) -[e]->* (t) COLUMNS (s.id AS s, t.id AS t, COUNT(e.id) AS n)) AS r",
    );
    let outside = rows(
        &g,
        "SELECT l.s AS s, r.t AS t, r.n AS n FROM GRAPH_TABLE (g MATCH (x WHERE x.id = 'a') -[]-> (s) COLUMNS (s.id AS s)) AS l, GRAPH_TABLE (g MATCH ANY SHORTEST (s) -[e]->* (t) COLUMNS (s.id AS s, t.id AS t, COUNT(e.id) AS n)) AS r WHERE l.s = r.s",
    );
    assert_eq!(joined, outside);
    assert_eq!(joined.len(), 10);
    // A seed that fails the selective pattern's own first node pattern is not a source.
    let joined = rows(
        &g,
        "SELECT VALUE r FROM GRAPH_TABLE (g MATCH (x WHERE x.id = 'a') -[]-> (s), ANY SHORTEST (s WHERE s.id = 'b') -[e]->* (t) COLUMNS (s.id AS s, t.id AS t)) AS r",
    );
    let outside = rows(
        &g,
        "SELECT VALUE {'s': l.s, 't': r.t} FROM GRAPH_TABLE (g MATCH (x WHERE x.id = 'a') -[]-> (s) COLUMNS (s.id AS s)) AS l, GRAPH_TABLE (g MATCH ANY SHORTEST (s WHERE s.id = 'b') -[e]->* (t) COLUMNS (s.id AS s, t.id AS t)) AS r WHERE l.s = r.s",
    );
    assert_eq!(joined, outside);
    assert_eq!(joined.len(), 3);
    // Two selective patterns joined on their boundary variables (NOTE 127).
    check(
        &g,
        "SELECT VALUE r FROM GRAPH_TABLE (g MATCH ANY SHORTEST (s WHERE s.id = 'a') -[e]->* (m WHERE m.id = 'd'), ANY SHORTEST (m) -[f]->+ (t) COLUMNS (COUNT(e.id) AS n, t.id AS t)) AS r",
        &["{'n': 2, 't': 'z'}"],
    );
}

#[test]
fn keep_applies_a_prefix_to_every_path_pattern() {
    let g = diamond();
    check(
        &g,
        "SELECT VALUE r FROM GRAPH_TABLE (g MATCH (s WHERE s.id = 'a') -[e]->* (m WHERE m.id = 'd'), (m) -[f]->* (t WHERE t.id = 'z') KEEP ANY SHORTEST COLUMNS (COUNT(e.id) AS n, COUNT(f.id) AS k)) AS r",
        &["{'n': 2, 'k': 1}"],
    );
    check(
        &g,
        &from_a("", "COUNT(e.id) AS n").replace("COLUMNS", "KEEP ALL SHORTEST COLUMNS"),
        &["{'n': 2}", "{'n': 2}"],
    );
}

#[test]
fn the_search_stops_without_the_budget() {
    // On a complete directed graph of 6 nodes, every walk is a match, but under WALK the keys
    // keep the search finite.
    let names = ["n0", "n1", "n2", "n3", "n4", "n5"];
    let mut edges = vec![];
    for (i, from) in names.iter().enumerate() {
        for (j, to) in names.iter().enumerate() {
            if i != j {
                edges.push((format!("e{i}{j}"), *from, *to));
            }
        }
    }
    let edges: Vec<(&str, &str, &str, bool, Option<i64>)> = edges
        .iter()
        .map(|(id, f, t)| (id.as_str(), *f, *t, true, None))
        .collect();
    let g = graph(&names, &edges);
    for prefix in ["ANY SHORTEST", "SHORTEST 2 GROUP", "ANY 3", "SHORTEST 4"] {
        let q = format!("SELECT VALUE r FROM GRAPH_TABLE (g MATCH p = {prefix} (s) -[e]->* (t) COLUMNS (PATH_LENGTH(p) AS n)) AS r");
        let count = rows(&g, &q).len();
        let expected = match prefix {
            // One path per pair, the 6 empty ones included.
            "ANY SHORTEST" => 36,
            // Lengths 1 and 2 between distinct nodes: 1 + 4 paths; lengths 0 and 2 to
            // itself: 1 + 5.
            "SHORTEST 2 GROUP" => 30 * 5 + 6 * 6,
            _ => {
                36 * prefix[prefix.len() - 1..]
                    .parse::<usize>()
                    .expect("a count")
            }
        };
        assert_eq!(count, expected, "`{q}`");
    }
    // A 3-cycle from a fixed source ends, too.
    let g = graph(
        &["a", "b", "c"],
        &[
            ("ab", "a", "b", true, None),
            ("bc", "b", "c", true, None),
            ("ca", "c", "a", true, None),
        ],
    );
    check(
        &g,
        "SELECT VALUE r FROM GRAPH_TABLE (g MATCH p = ANY SHORTEST (s WHERE s.id = 'a') -[e]->* (t) COLUMNS (t.id AS t, PATH_LENGTH(p) AS n)) AS r",
        &["{'t': 'a', 'n': 0}", "{'t': 'b', 'n': 1}", "{'t': 'c', 'n': 2}"],
    );
    // A WHERE around an unbounded WALK quantifier reads only its singles, so the keys stay
    // finite with no limit: with a match, and with none.
    for (target, expected) in [("c", vec!["{'n': 2}"]), ("z", vec![])] {
        let q = format!("SELECT VALUE r FROM GRAPH_TABLE (g MATCH p = ANY SHORTEST ((s WHERE s.id = 'a') -[e]->* (t) WHERE t.id = '{target}') COLUMNS (PATH_LENGTH(p) AS n)) AS r");
        for strict in [false, true] {
            assert_eq!(
                try_rows(&g, &q, strict, usize::MAX),
                Ok(expected.iter().map(|s| s.to_string()).collect::<Vec<_>>()),
                "`{q}`"
            );
        }
    }
}

#[test]
fn a_restrictive_mode_keeps_group_variables_in_the_key() {
    // Under ACYCLIC, two partial paths over parallel edges reach the same vertices, but their
    // `e` lists differ, and the WHERE reads them: the `w = 10` edge must not be pruned.
    let g = graph(
        &["a", "x", "y"],
        &[
            ("ax1", "a", "x", true, Some(1)),
            ("ax2", "a", "x", true, Some(10)),
            ("xy", "x", "y", true, Some(0)),
        ],
    );
    check(
        &g,
        "SELECT VALUE r FROM GRAPH_TABLE (g MATCH ANY SHORTEST (ACYCLIC (s WHERE s.id = 'a') -[e]->* (t WHERE t.id = 'y') WHERE SUM(e.w) > 5) COLUMNS (SUM(e.w) AS w)) AS r",
        &["{'w': 10}"],
    );
    // Under TRAIL, the used edges do not say which group variable took them.
    let g = graph(
        &["a", "b", "c"],
        &[("ab", "a", "b", true, None), ("bc", "b", "c", true, None)],
    );
    check(
        &g,
        "SELECT VALUE r FROM GRAPH_TABLE (g MATCH ANY SHORTEST TRAIL ((x WHERE x.id = 'a') -[f]->* (y) -[e]->* (b WHERE b.id = 'c') WHERE COUNT(e.id) = 1) COLUMNS (COUNT(f.id) AS nf, COUNT(e.id) AS ne)) AS r",
        &["{'nf': 1, 'ne': 1}"],
    );
}

/// The most units one charge of a search spends: a stored path or a key of these small
/// graphs, its elements and names, as in `graph_quantifiers.rs`.
const LARGEST_CHARGE: usize = 64;

#[test]
fn the_search_spends_the_budget() {
    // Under any limit, a search either succeeds with the same rows or fails with E18, and stops
    // on the charge that passes the limit.
    let g = diamond();
    let q = from_a("SHORTEST 2 GROUP", "COUNT(e.id) AS n");
    let parsed = parse(&q).expect("parse");
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let run = |limit: usize| {
        let lowered = lower(&catalog, &parsed).expect("lower");
        let plan = compile(mode(false), &catalog, lowered).expect("compile");
        let ctx = CountingContext::new(tuple![("g", g.clone())].into(), limit);
        let ok = plan.execute(&ctx).is_ok();
        (ok, ctx.used())
    };
    let (ok, all) = run(usize::MAX);
    assert!(ok);
    for limit in [0, 1, all / 3, all / 2, all - 1] {
        let (ok, used) = run(limit);
        assert!(!ok, "{limit} of {all}");
        assert!(used <= limit + LARGEST_CHARGE, "used {used} of {limit}");
    }
    assert!(run(all).0);
}

/// The graph of `docs/graph-queries.md`, as `graph_people.rs` has it.
fn people() -> Value {
    use EdgeDirection::{Directed, Undirected};
    let props = |t| Some(Value::from(t));
    let graph = GraphBuilder::new()
        .node(
            "alice",
            ["Person"],
            props(tuple![("name", "Alice"), ("age", 34)]),
        )
        .node(
            "bob",
            ["Person"],
            props(tuple![("name", "Bob"), ("age", 29)]),
        )
        .node(
            "carol",
            ["Person", "Admin"],
            props(tuple![("name", "Carol")]),
        )
        .node("sea", ["City"], props(tuple![("name", "Seattle")]))
        .edge(
            "k1",
            "alice",
            "bob",
            ["Knows"],
            props(tuple![("since", 2019)]),
            Directed,
        )
        .edge(
            "k2",
            "bob",
            "carol",
            ["Knows"],
            props(tuple![("since", 2021)]),
            Directed,
        )
        .edge("f1", "alice", "carol", ["Friend"], None, Undirected)
        .edge("l1", "alice", "sea", ["LivesIn"], None, Directed)
        .edge("l2", "carol", "sea", ["LivesIn"], None, Directed)
        .edge("v1", "bob", "sea", Vec::<String>::new(), None, Directed)
        .build()
        .expect("a valid graph");
    Value::from(Graph::from(graph))
}

#[test]
fn the_docs_examples() {
    // docs/graph-queries.md, "Search prefixes".
    let g = people();
    check(
        &g,
        "SELECT * FROM GRAPH_TABLE (g MATCH p = ANY SHORTEST (a WHERE a.name = 'Alice') -[:Knows]->* (b) COLUMNS (b.name AS b, PATH_LENGTH(p) AS hops)) AS r",
        &[
            "{'b': 'Alice', 'hops': 0}",
            "{'b': 'Bob', 'hops': 1}",
            "{'b': 'Carol', 'hops': 2}",
        ],
    );
    check(
        &g,
        "SELECT * FROM GRAPH_TABLE (g MATCH p = SHORTEST 2 (a WHERE a.name = 'Alice') -[:Knows|Friend]-+ (b WHERE b.name = 'Carol') COLUMNS (PATH_LENGTH(p) AS hops)) AS r",
        &["{'hops': 1}", "{'hops': 2}"],
    );
}

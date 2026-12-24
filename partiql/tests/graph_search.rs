//! Property tests of path search prefixes (SQL/PGQ §9.8): on random small graphs, the lengths
//! of the paths each prefix selects per partition equal those of a test-only oracle.
//!
//! For WALK, the oracle counts the walks of each length between each pair of nodes with a
//! dynamic program, since each walk of `(a) -[e]->{l,u} (b)` is one binding. For TRAIL, ACYCLIC
//! and SIMPLE, it lists every path that keeps the mode. Then it applies §9.8 GR 13: `ANY k` and
//! `SHORTEST k` keep the k shortest (the `ANY k` of this crate is shortest-first), and `SHORTEST k GROUP`
//! every path of the k smallest lengths.

use std::collections::{BTreeMap, BTreeSet};

use partiql_catalog::catalog::PartiqlCatalog;
use partiql_catalog::context::SystemContext;
use partiql_eval::eval::BasicContext;
use partiql_eval::plan::EvaluationMode;
use partiql_value::{tuple, DateTime, EdgeDirection, Graph, GraphBuilder, Value};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use crate::common::{compile, lower, parse, CountingContext};
use partiql_graph::testing::{set_search_path, SearchPath};

mod common;
mod vm_runner;

/// A random graph of up to 8 nodes, with directed, undirected, parallel and self-loop edges.
#[derive(Debug, Clone)]
struct Shape {
    nodes: usize,
    edges: Vec<(usize, usize, bool)>,
}

impl Shape {
    fn random(rng: &mut StdRng) -> Self {
        let nodes = rng.random_range(1..=8);
        let count = rng.random_range(0..=12);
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

    /// The steps from `node` along an edge pattern of `direction`: each edge and the node at
    /// its other end. A self-loop is one step.
    fn steps(&self, node: usize, direction: &str) -> Vec<(usize, usize)> {
        let mut steps = vec![];
        for (i, (from, to, directed)) in self.edges.iter().enumerate() {
            let (right, left, undirected) = match direction {
                "->" => (true, false, false),
                "<-" => (false, true, false),
                "-" => (true, true, true),
                "~" => (false, false, true),
                "<->" => (true, true, false),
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
}

/// Whether a path keeps `mode` (§9.6 GR 16d).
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

/// The number of paths of each length, by partition `(a, b)`, of `(a) -[e]->{lower,upper} (b)`
/// under `mode`, up to `cap` edges.
fn lengths(
    shape: &Shape,
    mode: &str,
    direction: &str,
    lower: usize,
    upper: Option<usize>,
    cap: usize,
) -> BTreeMap<(usize, usize), BTreeMap<usize, u128>> {
    let top = upper.unwrap_or(cap).min(cap);
    let mut out: BTreeMap<(usize, usize), BTreeMap<usize, u128>> = BTreeMap::new();
    if mode == "WALK" {
        for a in 0..shape.nodes {
            // walks[n]: the number of walks from `a` to `n` of the current length.
            let mut walks = vec![0u128; shape.nodes];
            walks[a] = 1;
            for length in 0..=top {
                if length >= lower {
                    for (b, count) in walks.iter().enumerate() {
                        if *count > 0 {
                            *out.entry((a, b)).or_default().entry(length).or_default() += count;
                        }
                    }
                }
                let mut next = vec![0u128; shape.nodes];
                for (n, count) in walks.iter().enumerate() {
                    if *count == 0 {
                        continue;
                    }
                    for (_, m) in shape.steps(n, direction) {
                        next[m] = next[m].saturating_add(*count);
                    }
                }
                walks = next;
            }
        }
        return out;
    }
    // Every path that keeps the mode, depth first.
    let mut stack: Vec<(Vec<usize>, Vec<usize>)> =
        (0..shape.nodes).map(|n| (vec![n], vec![])).collect();
    while let Some((nodes, edges)) = stack.pop() {
        if !keeps(mode, &nodes, &edges) {
            continue;
        }
        let length = edges.len();
        if length >= lower {
            let key = (nodes[0], *nodes.last().expect("a node"));
            *out.entry(key).or_default().entry(length).or_default() += 1;
        }
        if length < top {
            for (e, m) in shape.steps(*nodes.last().expect("a node"), direction) {
                let mut nodes = nodes.clone();
                nodes.push(m);
                let mut edges = edges.clone();
                edges.push(e);
                stack.push((nodes, edges));
            }
        }
    }
    out
}

/// The lengths a prefix selects from one partition's counts per length, in order.
fn select(kind: &str, k: usize, counts: &BTreeMap<usize, u128>) -> Vec<usize> {
    // More than this many paths fails the size check of the caller anyway.
    const MOST: u128 = 10_000;
    let mut selected = vec![];
    let nonzero = counts.iter().filter(|(_, c)| **c > 0);
    if kind == "GROUP" {
        for (length, count) in nonzero.take(k) {
            for _ in 0..(*count).min(MOST) {
                selected.push(*length);
            }
        }
        return selected;
    }
    for (length, count) in nonzero {
        for _ in 0..(*count).min(k as u128) {
            if selected.len() < k {
                selected.push(*length);
            }
        }
    }
    selected
}

/// The lengths of the selected paths, by partition, from the engine.
fn run(graph: &Value, query: &str, strict: bool) -> BTreeMap<(usize, usize), Vec<usize>> {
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
        .with_max_graph_bindings(50_000_000);
    let result = vm_runner::checked(
        graph,
        strict,
        50_000_000,
        query,
        || plan.execute(&ctx),
        |r| &r.result,
    )
    .unwrap_or_else(|e| panic!("`{query}`: {:?}", e.errors));
    let Value::Bag(bag) = result.result else {
        panic!("`{query}`: not a bag");
    };
    let node = |v: &Value| -> usize {
        let Value::String(s) = v else {
            panic!("`{query}`: an id {v}");
        };
        s[1..].parse().expect("a node id")
    };
    let mut out: BTreeMap<(usize, usize), Vec<usize>> = BTreeMap::new();
    for row in bag.into_iter() {
        let Value::List(row) = row else {
            panic!("`{query}`: {row}");
        };
        let row: Vec<Value> = row.into_iter().collect();
        let Value::Integer(n) = row[2] else {
            panic!("`{query}`: a length {}", row[2]);
        };
        out.entry((node(&row[0]), node(&row[1])))
            .or_default()
            .push(usize::try_from(n).expect("a length"));
    }
    for lengths in out.values_mut() {
        lengths.sort_unstable();
    }
    out
}

#[test]
fn prefixes_match_the_oracle() {
    let mut rng = StdRng::seed_from_u64(0x5EA4C4);
    let prefixes = [
        ("ANY {M}", "PATHS", 1),
        ("ANY 2 {M}", "PATHS", 2),
        ("ANY SHORTEST {M}", "PATHS", 1),
        ("SHORTEST 3 {M}", "PATHS", 3),
        ("ALL SHORTEST {M}", "GROUP", 1),
        ("SHORTEST 2 {M} GROUP", "GROUP", 2),
    ];
    let quantifiers: [(&str, usize, Option<usize>); 5] = [
        ("*", 0, None),
        ("+", 1, None),
        ("{2,}", 2, None),
        ("{0,3}", 0, Some(3)),
        ("{2,4}", 2, Some(4)),
    ];
    let mut checked = 0;
    for i in 0..300 {
        let mut shape = Shape::random(&mut rng);
        let (prefix, kind, k) = prefixes[rng.random_range(0..prefixes.len())];
        let (quant, lower, upper) = quantifiers[rng.random_range(0..quantifiers.len())];
        let mode = ["WALK", "WALK", "TRAIL", "ACYCLIC", "SIMPLE"][rng.random_range(0..5)];
        // A restrictive search lists the restricted paths, which grow fast with the edges.
        if mode != "WALK" {
            shape.edges.truncate(8);
        }
        let graph = shape.value();
        let direction = ["->", "-", "~", "<->", "<-"][rng.random_range(0..5)];
        let edge = match direction {
            "->" => "-[e]->",
            "<-" => "<-[e]-",
            "-" => "-[e]-",
            "~" => "~[e]~",
            _ => "<-[e]->",
        };
        // Long enough for k paths or k lengths of every partition that has them: past the
        // lower bound, a partition with paths of unbounded length has one within each
        // stretch of `nodes` lengths.
        let cap = lower + (k + 2) * shape.nodes.max(1) * 2;
        let oracle = lengths(&shape, mode, direction, lower, upper, cap);
        let mut expected: BTreeMap<(usize, usize), Vec<usize>> = BTreeMap::new();
        let mut total = 0usize;
        for (pair, counts) in &oracle {
            let selected = select(kind, k, counts);
            total += selected.len();
            if !selected.is_empty() {
                expected.insert(*pair, selected);
            }
        }
        // ALL SHORTEST can select very many walks of one length; keep the cases small.
        if total > 2_000 {
            continue;
        }
        let prefix = prefix.replace("{M}", mode);
        let query = format!(
            "SELECT VALUE [r.a, r.b, r.n] FROM GRAPH_TABLE (g MATCH p = {prefix} (a) {edge}{quant} (b) COLUMNS (a.id AS a, b.id AS b, PATH_LENGTH(p) AS n)) AS r"
        );
        assert_eq!(
            run(&graph, &query, i % 2 == 0),
            expected,
            "{shape:?} `{query}`"
        );
        checked += 1;
    }
    assert!(checked > 250, "{checked} cases checked");
}

/// The rows of `query` on `path`, sorted, as text.
fn rows_on(graph: &Value, query: &str, path: SearchPath) -> Vec<String> {
    let _guard = set_search_path(path);
    let parsed = parse(query).expect("parse");
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let lowered = lower(&catalog, &parsed).expect("lower");
    let plan = compile(EvaluationMode::Permissive, &catalog, lowered).expect("compile");
    let sys = SystemContext {
        now: DateTime::from_system_now_utc(),
    };
    let ctx = BasicContext::new(tuple![("g", graph.clone())].into(), sys)
        .with_max_graph_bindings(50_000_000);
    let result = plan.execute(&ctx);
    let result = result.unwrap_or_else(|e| panic!("`{query}`: {:?}", e.errors));
    let Value::Bag(bag) = result.result else {
        panic!("`{query}`: not a bag");
    };
    let mut rows: Vec<String> = bag.into_iter().map(|v| v.to_string()).collect();
    rows.sort();
    rows
}

#[test]
fn both_search_paths_agree() {
    // Every query runs on the general path and on the path a query picks. Per partition, the
    // lengths and counts agree, and ALL SHORTEST, which keeps every tied path, gives the same
    // rows. ANY SHORTEST may break a tie another way, so its rows give only lengths.
    let mut rng = StdRng::seed_from_u64(0xD1FF);
    let patterns = [
        "ANY SHORTEST (a) -[e]->* (b)",
        "ANY SHORTEST (a) -[e]-+ (b)",
        "ANY (a) <-[e]->{2,} (b)",
        "ALL SHORTEST (a) -[e]->* (b)",
        "ALL SHORTEST (a) ~[e]~{1,4} (b)",
        "ANY SHORTEST (a) (() -[e]-> () -[f]-> ())+ (b)",
        "ANY SHORTEST TRAIL (a) -[e]->+ (b)",
        "ALL SHORTEST ACYCLIC (a) -[e]-* (b)",
        "ANY SHORTEST SIMPLE (a) -[e]->+ (b)",
        "ANY SHORTEST (a) -[e]->* (b WHERE b.id = 'n0')",
        "ALL SHORTEST TRAIL (a) <-[e]-+ (b)",
        "DIFFERENT EDGES ANY SHORTEST (a) -[e]->+ (b)",
        "ANY SHORTEST ACYCLIC (a) ~[e]~+ (b)",
        "ALL SHORTEST SIMPLE (a) -[e]->{1,3} (b)",
        "ANY SHORTEST TRAIL (a) -[e]-+ (b)",
        "ANY SHORTEST TRAIL (a) <~[e]~+ (b)",
        "ALL SHORTEST SIMPLE (a) ~[e]~> {1,3} (b)",
    ];
    for _ in 0..400 {
        let mut shape = Shape::random(&mut rng);
        shape.edges.truncate(9);
        let graph = shape.value();
        let pattern = patterns[rng.random_range(0..patterns.len())];
        let all = pattern.starts_with("ALL");
        let columns = if all {
            "a.id AS a, b.id AS b, PATH_LENGTH(p) AS n, MAX(e.id) AS hi, MIN(e.id) AS lo, COUNT(e.id) AS c"
        } else {
            "a.id AS a, b.id AS b, PATH_LENGTH(p) AS n"
        };
        let (mode, pattern) = match pattern.strip_prefix("DIFFERENT EDGES ") {
            Some(rest) => ("DIFFERENT EDGES ", rest),
            None => ("", pattern),
        };
        let query = format!(
            "SELECT VALUE r FROM GRAPH_TABLE (g MATCH {mode}p = {pattern} COLUMNS ({columns})) AS r"
        );
        assert_eq!(
            rows_on(&graph, &query, SearchPath::General),
            rows_on(&graph, &query, SearchPath::Auto),
            "{shape:?} `{query}`"
        );
    }
}

/// The work `query` uses over `graph` on `path`.
fn used_on(graph: &Value, query: &str, path: SearchPath) -> usize {
    let _guard = set_search_path(path);
    let parsed = parse(query).expect("parse");
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let lowered = lower(&catalog, &parsed).expect("lower");
    let plan = compile(EvaluationMode::Permissive, &catalog, lowered).expect("compile");
    let ctx = CountingContext::new(tuple![("g", graph.clone())].into(), usize::MAX);
    let ok = plan.execute(&ctx).is_ok();
    assert!(ok, "`{query}`");
    ctx.used()
}

#[test]
fn the_fast_path_spends_less() {
    // On a chain of 40 nodes, the general search walks the chain again for each depth, and
    // the multi-source search once, for every source together.
    let shape = Shape {
        nodes: 40,
        edges: (0..39).map(|i| (i, i + 1, true)).collect(),
    };
    let graph = shape.value();
    let query = "SELECT VALUE r FROM GRAPH_TABLE (g MATCH ANY SHORTEST (a) -[e]->* (b) COLUMNS (a.id AS a)) AS r";
    let general = used_on(&graph, query, SearchPath::General);
    let fast = used_on(&graph, query, SearchPath::Auto);
    assert!(fast < general, "{fast} and {general}");
}

#[test]
fn a_where_that_is_never_true_ends() {
    // A parenthesized WHERE around an unbounded WALK quantifier, never true on a node with a
    // self-loop: the search ends with no rows and no limit.
    let shape = Shape {
        nodes: 1,
        edges: vec![(0, 0, true)],
    };
    let query = "SELECT VALUE r FROM GRAPH_TABLE (g MATCH ANY SHORTEST ((s) -[e]->* (t) WHERE s.id <> t.id) COLUMNS (s.id AS s)) AS r";
    assert!(rows_on(&shape.value(), query, SearchPath::Auto).is_empty());
}

/// 600 nodes: a chain, and an edge from each node to the one 7 times its index, so that
/// sources have many shortest paths and more than one batch of 512 runs.
fn wide_shape() -> Shape {
    let nodes = 600;
    let mut edges: Vec<(usize, usize, bool)> = (0..nodes - 1).map(|i| (i, i + 1, true)).collect();
    edges.extend((0..nodes).map(|i| (i, (i * 7) % nodes, true)));
    Shape { nodes, edges }
}

#[test]
fn more_than_one_batch_agrees_with_the_general_search() {
    // 600 sources run as a full batch of 512 lanes and a partial one of 88.
    let graph = wide_shape().value();
    for query in [
        "SELECT VALUE r FROM GRAPH_TABLE (g MATCH p = ALL SHORTEST (a) -[e]->* (b WHERE b.id = 'n5') COLUMNS (a.id AS a, PATH_LENGTH(p) AS n, MIN(e.id) AS lo, MAX(e.id) AS hi)) AS r",
        "SELECT VALUE r FROM GRAPH_TABLE (g MATCH p = ANY SHORTEST (a) -[e]->* (b WHERE b.id = 'n5') COLUMNS (a.id AS a, PATH_LENGTH(p) AS n)) AS r",
    ] {
        let fast = rows_on(&graph, query, SearchPath::Auto);
        assert!(fast.len() >= 500, "{}", fast.len());
        assert_eq!(fast, rows_on(&graph, query, SearchPath::General), "`{query}`");
    }
}

#[test]
fn a_source_does_not_depend_on_its_batch() {
    // A source alone and in a batch with 599 others: the same tied path, and work charged per
    // source, so two runs cost what one run of both costs plus one run of none.
    let graph = wide_shape().value();
    let q = |sources: &str| {
        format!("SELECT VALUE r FROM GRAPH_TABLE (g MATCH ANY SHORTEST (a WHERE a.id IN [{sources}]) -[e]->* (b WHERE b.id = 'n5') COLUMNS (a.id AS a, MIN(e.id) AS lo, MAX(e.id) AS hi)) AS r")
    };
    let alone = rows_on(&graph, &q("'n100'"), SearchPath::Auto);
    let all: Vec<String> = (0..600).map(|i| format!("'n{i}'")).collect();
    let together = rows_on(&graph, &q(&all.join(", ")), SearchPath::Auto);
    assert_eq!(alone.len(), 1);
    assert!(together.contains(&alone[0]), "{alone:?}");
    // One source and one target search from both ends, unless told not to.
    let used = |s: &str| used_on(&graph, &q(s), SearchPath::FromSources);
    assert_eq!(
        used("'n100'") + used("'n300'"),
        used("'n100', 'n300'") + used("'none'")
    );
}

#[test]
fn rebuilding_a_long_path_is_linear() {
    // One path of N edges costs work in proportion to N, the rebuild included, so doubling
    // the chain at most a little more than doubles the work.
    let used = |n: usize| {
        let shape = Shape {
            nodes: n,
            edges: (0..n - 1).map(|i| (i, i + 1, true)).collect(),
        };
        let query = format!("SELECT VALUE r FROM GRAPH_TABLE (g MATCH ALL SHORTEST (a WHERE a.id = 'n0') -[e]->* (b WHERE b.id = 'n{}') COLUMNS (COUNT(e.id) AS c)) AS r", n - 1);
        used_on(&shape.value(), &query, SearchPath::Auto)
    };
    let (short, long) = (used(200), used(400));
    assert!(long < short * 5 / 2, "{short} and {long}");
}

#[test]
fn the_chain_rule_takes_the_fast_path() {
    // On a 40-node chain, a shortest trail over directed steps takes the multi-source search,
    // and over undirected-capable steps it stays on the general search.
    let shape = Shape {
        nodes: 40,
        edges: (0..39).map(|i| (i, i + 1, true)).collect(),
    };
    let graph = shape.value();
    let q = |edge: &str| {
        format!("SELECT VALUE r FROM GRAPH_TABLE (g MATCH ANY SHORTEST TRAIL (a) {edge}+ (b) COLUMNS (a.id AS a)) AS r")
    };
    let directed = q("-[e]->");
    assert!(
        used_on(&graph, &directed, SearchPath::Auto)
            < used_on(&graph, &directed, SearchPath::General)
    );
    for edge in ["-[e]-", "<~[e]~"] {
        let query = q(edge);
        assert_eq!(
            used_on(&graph, &query, SearchPath::Auto),
            used_on(&graph, &query, SearchPath::General),
            "`{query}`"
        );
    }
}

/// A random graph with many shortest paths of one length: up to 5 layers of up to 3 nodes, with
/// up to 3 parallel edges between nodes of neighboring layers, in any direction, and a few edges
/// between any two nodes. Nodes come in random order, and some have no label `L`. Returns the
/// number of nodes and of edges, and the graph.
fn tied_graph(rng: &mut StdRng) -> (usize, usize, Value) {
    let layers: Vec<usize> = (0..rng.random_range(1..=5))
        .map(|_| rng.random_range(1..=3))
        .collect();
    let nodes: usize = layers.iter().sum();
    let mut names: Vec<usize> = (0..nodes).collect();
    for i in 0..nodes {
        names.swap(i, rng.random_range(0..nodes));
    }
    let mut ends = vec![];
    let mut start = 0;
    for pair in layers.windows(2) {
        for from in start..start + pair[0] {
            for to in start + pair[0]..start + pair[0] + pair[1] {
                for _ in 0..rng.random_range(0..=3) {
                    ends.push((from, to));
                }
            }
        }
        start += pair[0];
    }
    for _ in 0..rng.random_range(0..=3) {
        ends.push((rng.random_range(0..nodes), rng.random_range(0..nodes)));
    }
    let edges = ends.len();
    let mut g = GraphBuilder::new();
    let id = |s: &str| Some(Value::from(tuple![("id", s)]));
    for _ in 0..nodes {
        let name = format!("n{}", names.pop().expect("a name"));
        let labels = if rng.random_bool(0.9) {
            vec!["L"]
        } else {
            vec![]
        };
        g = g.node(name.as_str(), labels, id(&name));
    }
    let backward = rng.random_bool(0.2);
    let mixed = rng.random_bool(0.4);
    for i in 0..edges {
        let (from, to) = ends.swap_remove(rng.random_range(0..ends.len()));
        let (from, to) = if backward || (mixed && rng.random_bool(0.3)) {
            (to, from)
        } else {
            (from, to)
        };
        let direction = if mixed && rng.random_bool(0.3) {
            EdgeDirection::Undirected
        } else {
            EdgeDirection::Directed
        };
        let name = format!("e{i}");
        let label = if rng.random_bool(0.8) { "X" } else { "Y" };
        g = g.edge(
            name.as_str(),
            format!("n{from}"),
            format!("n{to}"),
            vec![label],
            id(&name),
            direction,
        );
    }
    let graph = Value::from(Graph::from(g.build().expect("graph")));
    (nodes, edges, graph)
}

/// Both engines' rows of `query` on `path`, in order, and the work it used.
fn ordered_on(graph: &Value, query: &str, path: SearchPath) -> (Vec<String>, usize) {
    let _guard = set_search_path(path);
    let parsed = parse(query).expect("parse");
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let lowered = lower(&catalog, &parsed).expect("lower");
    let plan = compile(EvaluationMode::Permissive, &catalog, lowered).expect("compile");
    let ctx = CountingContext::new(tuple![("g", graph.clone())].into(), usize::MAX);
    let result = vm_runner::checked(
        graph,
        false,
        usize::MAX,
        query,
        || plan.execute(&ctx),
        |r| &r.result,
    );
    let result = result.unwrap_or_else(|e| panic!("`{query}`: {:?}", e.errors));
    let Value::Bag(bag) = result.result else {
        panic!("`{query}`: not a bag");
    };
    let rows = bag.into_iter().map(|v| v.to_string()).collect();
    (rows, ctx.used())
}

#[test]
fn searching_from_both_ends_returns_the_same_paths() {
    // Each row holds every node and edge of its path in order, so equal rows are equal paths,
    // on graphs where a pair of nodes has many shortest ones.
    let mut rng = StdRng::seed_from_u64(0x0B07_4E4D);
    let edges = [
        "-[e]->", "<-[e]-", "-[e]-", "~[e]~", "<-[e]->", "<~[e]~", "~[e]~>",
    ];
    let quantifiers = [
        "+", "*", "{1,}", "{0,}", "{1,1}", "{1,2}", "{0,3}", "{1,4}", "{2,}", "{2,4}",
    ];
    let (mut found, mut tied, mut shorter) = (0, 0, 0);
    for _ in 0..3_000 {
        let (nodes, count, graph) = tied_graph(&mut rng);
        // The general search lists walks and trails one by one, too many on a dense graph.
        let small = count <= 8;
        // The end nodes may be one node.
        let (a, b) = (rng.random_range(0..nodes), rng.random_range(0..nodes));
        let mode = ["", "WALK", "TRAIL", "ACYCLIC", "SIMPLE"][rng.random_range(0..5)];
        let any = small || !matches!(mode, "TRAIL" | "SIMPLE");
        let edge = edges[rng.random_range(0..if any { edges.len() } else { 2 })];
        let edge = match rng.random_range(0..4) {
            0 => edge.replace("[e]", "[e:X]"),
            1 => edge.replace("[e]", "[e WHERE e.id <> 'e1']"),
            _ => edge.to_string(),
        };
        let (x, y) = [
            ("(x)", "(y)"),
            ("(x:L)", "(y)"),
            ("(x)", "(y:L)"),
            ("(x:L)", "(y:L)"),
        ][rng.random_range(0..4)];
        let quantifier = quantifiers[rng.random_range(0..quantifiers.len())];
        let query = |prefix: &str| {
            format!("SELECT VALUE m FROM (g MATCH {prefix} {mode} (a WHERE a.id = 'n{a}') ({x} {edge} {y}){quantifier} (b WHERE b.id = 'n{b}')) AS m")
        };
        let mut lengths = vec![];
        for prefix in ["ANY", "ANY SHORTEST", "ALL SHORTEST"] {
            let query = query(prefix);
            let (rows, used) = ordered_on(&graph, &query, SearchPath::Auto);
            let (expected, from_source) = ordered_on(&graph, &query, SearchPath::FromSources);
            assert_eq!(rows, expected, "`{query}` over {graph}");
            // The same query again does the same work.
            assert_eq!(ordered_on(&graph, &query, SearchPath::Auto).1, used);
            shorter += usize::from(used < from_source);
            lengths.push(rows.len());
        }
        // The general search agrees on which paths are shortest.
        if small {
            let query = query("ALL SHORTEST");
            assert_eq!(
                rows_on(&graph, &query, SearchPath::Auto),
                rows_on(&graph, &query, SearchPath::General),
                "`{query}` over {graph}"
            );
        }
        assert_eq!(lengths[0], lengths[1]);
        found += usize::from(lengths[2] > 0);
        tied += usize::from(lengths[2] > 1);
    }
    assert!(
        found > 500 && tied > 200 && shorter > 500,
        "{found}, {tied}, {shorter}"
    );
}

/// What the search for a shortest path from `s` to `t` over the directed edges `ends` charges,
/// from both ends and from `s` alone. It leaves out the units that finding `s` and `t` costs.
/// Nodes whose name starts with `_` have no label.
fn search_work(step: &str, ends: &[(String, String)]) -> (usize, usize) {
    let id = |s: &str| Some(Value::from(tuple![("id", s)]));
    let names: BTreeSet<&String> = ends.iter().flat_map(|(from, to)| [from, to]).collect();
    let graph = |ends: &[(String, String)]| {
        let mut g = GraphBuilder::new();
        for name in &names {
            let labels: &[&str] = if name.starts_with('_') { &[] } else { &["L"] };
            g = g.node(name.as_str(), labels.to_vec(), id(name));
        }
        for (i, (from, to)) in ends.iter().enumerate() {
            let name = format!("e{i}");
            let (from, to, directed) = (from.as_str(), to.as_str(), EdgeDirection::Directed);
            g = g.edge(name.as_str(), from, to, vec!["X"], id(&name), directed);
        }
        Value::from(Graph::from(g.build().expect("graph")))
    };
    let (nodes, graph) = (graph(&[]), graph(ends));
    let query = format!("SELECT VALUE m FROM (g MATCH ALL SHORTEST (a WHERE a.id = 's') {step}+ (b WHERE b.id = 't')) AS m");
    let find = ordered_on(&nodes, &query, SearchPath::FromSources).1;
    let (rows, used) = ordered_on(&graph, &query, SearchPath::Auto);
    let (expected, from_source) = ordered_on(&graph, &query, SearchPath::FromSources);
    assert_eq!(rows, expected);
    assert_eq!(rows.len(), 1);
    (used - find, from_source - find)
}

#[test]
fn searching_from_both_ends_has_a_bound_on_its_work() {
    let path = ["s", "a", "b", "c", "t"].windows(2);
    let path: Vec<(String, String)> = path.map(|w| (w[0].into(), w[1].into())).collect();
    // `count` more edges that start or end at `node`, each with a node of its own.
    let out = |node: &str, far: &str, count: usize| -> Vec<(String, String)> {
        let edge = |i| (node.to_string(), format!("{far}{i}"));
        (0..count).map(edge).collect()
    };
    let into = |node: &str, far: &str, count: usize| -> Vec<(String, String)> {
        let edge = |i| (format!("{far}{i}"), node.to_string());
        (0..count).map(edge).collect()
    };
    let (s, t) = (out("s", "p", 500), into("t", "q", 499));
    let (from_b, into_b) = (out("b", "u", 500), into("b", "v", 500));
    // Here `t` is alone in its level and `s` leads to two nodes, but `t` has far more edges.
    let few = [("s", "x"), ("s", "y"), ("x", "t")]
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .to_vec();
    let hubs: [&[_]; 8] = [
        &[&few, &t],
        &[&path, &t],
        &[&path, &s],
        &[&path, &into_b],
        &[&path, &from_b],
        &[&path, &into_b, &from_b],
        &[&path, &s, &t],
        &[&path, &s, &t, &into_b, &from_b],
    ];
    for (i, hub) in hubs.into_iter().enumerate() {
        let edges: Vec<_> = hub.iter().copied().flatten().cloned().collect();
        let (used, from_source) = search_work("-[e]->", &edges);
        assert!(used <= from_source, "hub {i}: {used} and {from_source}");
    }
    // The most it can cost: the search from `s` reads 4 times as many edges, but a label rejects
    // each one, for 2 units, where the other side keeps each one, for up to 6. With no direction,
    // an edge that a label rejects costs more.
    let edges = [path, out("s", "_p", 2_000), into("t", "q", 499)].concat();
    for (step, percent) in [("((x:L) -[e]-> (y:L))", 175), ("((x:L) -[e]- (y:L))", 100)] {
        let (used, from_source) = search_work(step, &edges);
        let most = from_source * percent / 100;
        assert!(used <= most, "{step}: {used} and {from_source}");
        // It is close to that, so this is still the worst case.
        assert!(used > most * 9 / 10, "{step}: {used} and {from_source}");
    }
}

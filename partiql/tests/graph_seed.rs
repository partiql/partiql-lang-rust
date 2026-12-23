//! A path's head seeded from an index gives what the scan of every node gives: the same
//! result, the same recorded errors and the same work, at every budget, in both modes.

use partiql_catalog::catalog::PartiqlCatalog;
use partiql_eval::eval::EvalPlan;
use partiql_eval::graph_test_support::{kernel_proof_passes, seed_index_builds};
use partiql_eval::plan::EvaluationMode;
use partiql_value::{tuple, EdgeDirection, Graph, GraphBuilder, SimpleGraph, Value};

use crate::common::{compile, lower, parse, CountingContext};

mod common;

/// 40 nodes and 120 edges: labels A and B, nodes with `{id, w}`, node 7 with no payload,
/// node 11 with a string id, node 13 with a decimal id, and some parallel edges.
fn mixed_graph() -> Value {
    graph(40, |i| match i {
        7 => None,
        11 => Some(Value::from(tuple![("id", "eleven"), ("w", i)])),
        13 => Some(Value::from(tuple![
            ("id", Value::from(rust_decimal::Decimal::new(130, 1))),
            ("w", i)
        ])),
        _ => Some(Value::from(tuple![("id", i), ("w", (i * 37) % 100)])),
    })
}

/// 40 nodes that each have an integer `id` and `w`, so a seed on either is exact in strict
/// mode too.
fn clean_graph() -> Value {
    graph(40, |i| {
        Some(Value::from(tuple![("id", i), ("w", (i * 37) % 100)]))
    })
}

fn graph(nodes: i64, payload: impl Fn(i64) -> Option<Value>) -> Value {
    let mut g = GraphBuilder::new();
    for i in 0..nodes {
        let label = if i % 2 == 0 { "A" } else { "B" };
        g = g.node(format!("n{i}"), [label], payload(i));
    }
    let mut x: u64 = 0x5EED;
    for k in 0..120 {
        x = x
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let src = ((x >> 33) % 40) as usize;
        let src = if k % 5 == 0 { src % 4 } else { src };
        let dst = ((x >> 13) % 40) as usize;
        let label = if k % 7 == 0 { "F" } else { "E" };
        g = g.edge(
            format!("e{k}"),
            format!("n{src}"),
            format!("n{dst}"),
            [label],
            Some(Value::from(tuple![("w", (k * 13) % 100)])),
            EdgeDirection::Directed,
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

type Outcome = (Result<Value, Vec<String>>, usize);

/// A compiled query, and whether its plan holds a seed hint.
fn plan(query: &str, strict: bool) -> (EvalPlan, bool) {
    let parsed = parse(query).expect("parse");
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let lowered = lower(&catalog, &parsed).expect("lower");
    let plan = compile(mode(strict), &catalog, lowered).expect("compile");
    let seeded = plan.to_dot_graph().contains("SeedHint");
    (plan, seeded)
}

/// Runs `plan` over `graph` with `limit` units of work.
fn run(plan: &EvalPlan, graph: &Value, limit: usize) -> Outcome {
    let ctx = CountingContext::new(tuple![("g", graph.clone())].into(), limit);
    let result = plan
        .execute(&ctx)
        .map(|r| r.result)
        .map_err(|e| e.errors.iter().map(|e| e.to_string()).collect());
    (result, ctx.used())
}

/// Checks that `seeded` (which plans a seed) and `scanned` (the same WHERE, which does not)
/// give the same outcome at every budget from 0 to one past the work, in both modes. Each
/// plan runs at every budget in turn, so a seeded plan also reuses its index.
#[track_caller]
fn same(seeded: &str, scanned: &str, graph: &Value) {
    for strict in [false, true] {
        let (fast, has_seed) = plan(seeded, strict);
        let (slow, no_seed) = plan(scanned, strict);
        assert!(has_seed && !no_seed, "{seeded}");
        let (_, used) = run(&slow, graph, usize::MAX);
        assert!(used > 0, "{scanned}");
        for limit in (0..=used + 1).chain([usize::MAX]) {
            assert_eq!(
                run(&fast, graph, limit),
                run(&slow, graph, limit),
                "strict {strict} at limit {limit}:\n  {seeded}\n  {scanned}"
            );
        }
    }
}

const SHAPES: [&str; 4] = [
    "(a WHERE {}) -[:E]-> (b)",
    "(a WHERE {}) -[:E]-> (m) -[:E]-> (b)",
    "TRAIL (a WHERE {}) -[:E]->{1,3} (b)",
    "(a WHERE {})",
];

fn count(pattern: &str, columns: &str) -> String {
    format!("SELECT COUNT(*) AS n FROM GRAPH_TABLE (g MATCH {pattern} COLUMNS ({columns})) AS r")
}

#[track_caller]
fn same_shapes(seeded: &str, scanned: &str, graph: &Value) {
    for shape in SHAPES {
        let fast = shape.replace("{}", seeded);
        let slow = shape.replace("{}", scanned);
        for columns in ["1 AS k", "ELEMENT_ID(a) AS k, b.w AS w"] {
            if shape == "(a WHERE {})" && columns.contains("b.w") {
                continue;
            }
            same(&count(&fast, columns), &count(&slow, columns), graph);
        }
    }
}

#[test]
fn a_seeded_head_is_the_scan() {
    // `(...) = TRUE` keeps the same WHERE from being seeded.
    for graph in [mixed_graph(), clean_graph()] {
        for seed in [
            "a.id = 3",
            "3 = a.id",
            "a.id = 1000",
            "a.id = 'eleven'",
            "a.id = 13",
            "a.w = 11",
            "ELEMENT_ID(a) = 'n3'",
            "'n3' = ELEMENT_ID(a)",
            "ELEMENT_ID(a) = 'e3'",
        ] {
            same_shapes(seed, &format!("({seed}) = TRUE"), &graph);
        }
    }
}

#[test]
fn seeds_on_two_heads_share_one_read() {
    // Two path patterns whose heads read `id`, and a node pattern whose WHERE is not a head's.
    let g = clean_graph();
    same(
        &count(
            "(a WHERE a.id = 3) -[:E]-> (b), (c WHERE c.id = 5) -[:E]-> (b)",
            "1 AS k",
        ),
        &count(
            "(a WHERE (a.id = 3) = TRUE) -[:E]-> (b), (c WHERE (c.id = 5) = TRUE) -[:E]-> (b)",
            "1 AS k",
        ),
        &g,
    );
    same(
        &count("(a) -[:E]-> (b WHERE b.id = 3)", "1 AS k"),
        &count("(a) -[:E]-> (b WHERE (b.id = 3) = TRUE)", "1 AS k"),
        &g,
    );
}

#[test]
fn a_seeded_head_in_strict_mode_raises_the_scans_errors() {
    // Node 7 has no `id`, and every other node an integer one: the scan raises an error in
    // strict mode, and so does the seed. The first run scans and the second builds the index,
    // so the later runs ask the index.
    let g = graph(40, |i| {
        (i != 7).then(|| Value::from(tuple![("id", i), ("w", (i * 37) % 100)]))
    });
    let query = count("(a WHERE a.id = 3) -[:E]-> (b)", "1 AS k");
    let (strict_plan, _) = plan(&query, true);
    let before = seed_index_builds();
    for _ in 0..3 {
        let (strict, _) = run(&strict_plan, &g, usize::MAX);
        let errors = strict.expect_err("strict mode raises an error");
        assert!(
            errors
                .iter()
                .any(|e| e.contains("path step `.id` found no value")),
            "{errors:?}"
        );
    }
    // In strict mode node 7's missing `id` makes the index not exact, so the head scans. The
    // second run built it, and the third did not build it again.
    assert_eq!(seed_index_builds() - before, 1);
    let (permissive_plan, _) = plan(&query, false);
    let (first, _) = run(&permissive_plan, &g, usize::MAX);
    assert!(first.is_ok(), "{first:?}");
    for _ in 0..2 {
        assert_eq!(run(&permissive_plan, &g, usize::MAX).0, first);
    }
    // In permissive mode the missing `id` is left out of an exact index, and the later runs
    // give the first run's count. Permissive mode has its own index.
    assert_eq!(seed_index_builds() - before, 2);
}

#[test]
fn a_new_plan_uses_the_index_an_earlier_plan_built() {
    let g = clean_graph();
    let other = clean_graph();
    let query = count("(a WHERE a.id = 3) -[:E]-> (m) -[:E]-> (b)", "1 AS k");
    let before = seed_index_builds();
    let (first, _) = plan(&query, false);
    let (expected, used) = run(&first, &g, usize::MAX);
    assert!(expected.is_ok(), "{expected:?}");
    // The second ask over `g` builds the index.
    assert_eq!(run(&first, &g, usize::MAX), (expected.clone(), used));
    assert_eq!(seed_index_builds() - before, 1);
    // Every new plan over `g` uses it, with the same result and work, and builds nothing.
    for _ in 0..3 {
        let (fresh, _) = plan(&query, false);
        assert_eq!(run(&fresh, &g, usize::MAX), (expected.clone(), used));
        // Another query with the same read shares the index too.
        let (fresh, _) = plan(&count("(a WHERE a.id = 3)", "1 AS k"), false);
        assert!(run(&fresh, &g, usize::MAX).0.is_ok());
    }
    assert_eq!(seed_index_builds() - before, 1);
    // An equal graph value of its own has its own index.
    let (fresh, _) = plan(&query, false);
    assert_eq!(run(&fresh, &other, usize::MAX), (expected.clone(), used));
    assert_eq!(run(&fresh, &other, usize::MAX), (expected, used));
    assert_eq!(seed_index_builds() - before, 2);
}

#[test]
fn an_equality_seeds_when_the_other_conjuncts_cannot_fail() {
    for graph in [mixed_graph(), clean_graph()] {
        for seed in [
            "a.id = 3 AND TRUE",
            "TRUE AND a.id = 3",
            "a.id = 3 AND ELEMENT_ID(a) <> 'n4'",
            "ELEMENT_ID(a) >= 'n2' AND a.id = 3 AND NOT (a IS LABELED B)",
            "(a IS LABELED A OR PROPERTY_EXISTS(a, w)) AND a.id = 'eleven'",
            "ELEMENT_ID(a) = 'n3' AND (PROPERTY_EXISTS(a, id) OR NULL)",
            "a.id = 7 AND (MISSING OR ELEMENT_ID(a) = 'n7')",
            "a.id = 3 AND NOT MISSING",
            "a.id = 3 AND NOT NULL",
        ] {
            same_shapes(seed, &format!("({seed}) = TRUE"), &graph);
        }
    }
}

#[test]
fn a_conjunct_that_can_fail_keeps_the_scan() {
    // A property read can be an error in strict mode, and a comparison of a payload value can
    // be one in either mode, so these scan.
    for query in [
        "(a WHERE a.id = 3 AND a.w > 3) -[:E]-> (b)",
        "(a WHERE a.w = a.w AND a.id = 3) -[:E]-> (b)",
        "(a WHERE a.id = 3 AND ELEMENT_ID(a) < 3) -[:E]-> (b)",
        "(a WHERE a.id = 3 AND a.id + 1 = 4) -[:E]-> (b)",
        "(a WHERE a.id = 3 OR TRUE) -[:E]-> (b)",
    ] {
        for strict in [false, true] {
            let (_, seeded) = plan(&count(query, "1 AS k"), strict);
            assert!(!seeded, "{query}");
        }
    }
}

#[test]
fn a_new_plan_reuses_the_kernel_proofs_of_the_graph_value() {
    // `m.w < 50` has a kernel, and every A node of `clean_graph` has an integer `w`.
    let g = clean_graph();
    let query = count("(a) -[:E]-> (m:A WHERE m.w < 50) -[:E]-> (b)", "1 AS k");
    let before = kernel_proof_passes();
    let (first, _) = plan(&query, false);
    let (expected, used) = run(&first, &g, usize::MAX);
    assert!(expected.is_ok(), "{expected:?}");
    assert_eq!(kernel_proof_passes() - before, 1);
    for strict in [false, true] {
        let (fresh, _) = plan(&query, strict);
        assert_eq!(run(&fresh, &g, usize::MAX), (expected.clone(), used));
    }
    // The facts do not depend on the mode, so no new plan made a pass.
    assert_eq!(kernel_proof_passes() - before, 1);
    // An equal graph value of its own proves its kernels again.
    let (fresh, _) = plan(&query, false);
    assert_eq!(run(&fresh, &clean_graph(), usize::MAX), (expected, used));
    assert_eq!(kernel_proof_passes() - before, 2);
}

/// `graph` with the topology of `like`, shared and not copied, and `payload(i)` on node `i`.
/// The edges keep `like`'s payloads.
fn same_topology(like: &Value, payload: impl Fn(i64) -> Option<Value>) -> Value {
    let Value::Graph(graph) = like else {
        panic!("not a graph: {like:?}");
    };
    let Graph::Simple(like) = graph.as_ref() else {
        panic!("not a simple graph");
    };
    let nodes = like.topology().node_count();
    let payloads: Vec<Option<Value>> = (0..nodes as i64)
        .map(payload)
        .chain(like.payloads()[nodes..].iter().cloned())
        .collect();
    let graph = SimpleGraph::try_from_parts(like.topology().clone(), payloads.into_boxed_slice())
        .expect("graph");
    Value::from(Graph::from(graph))
}

#[test]
fn a_plan_over_several_graph_values_never_reuses_the_others_seeds_or_proofs() {
    // Each case: the query, whether it is seeded, and how many node labels its kernels test,
    // each one pass over a graph's nodes. The seed's equality `a.id = 3` is a kernel too.
    for (query, seeded, labels) in [
        (
            count("(a WHERE a.id = 3) -[:E]-> (m) -[:E]-> (b)", "1 AS k"),
            true,
            1,
        ),
        (
            count("(a) -[:E]-> (m:A WHERE m.w < 50) -[:E]-> (b)", "1 AS k"),
            false,
            1,
        ),
        (
            count(
                "(a WHERE a.id = 3) -[:E]-> (m:A WHERE m.w < 50) -[:E]-> (b)",
                "1 AS k",
            ),
            true,
            2,
        ),
    ] {
        for strict in [false, true] {
            // New graph values for each case, so the counts below start from nothing.
            let g = clean_graph();
            // The same topology with other payloads: another node has `id` 3, and `w` differs.
            let h = same_topology(&g, |i| {
                Some(Value::from(tuple![
                    ("id", (i + 5) % 40),
                    ("w", (i * 53) % 100)
                ]))
            });
            // An equal topology of its own, with `g`'s payloads but one A node whose `w` is a
            // string, so the kernel's proof fails over it.
            let k = graph(40, |i| {
                let w = if i == 4 {
                    Value::from("x")
                } else {
                    Value::from((i * 37) % 100)
                };
                Some(Value::from(tuple![("id", i), ("w", w)]))
            });
            // String and decimal ids and a node with no payload: the seed index is not exact,
            // so a reused plan keeps "scan" for it, and the kernel's proof fails.
            let m = mixed_graph();
            let graphs = [&g, &h, &k, &m];
            let (reused, has_seed) = plan(&query, strict);
            assert_eq!(has_seed, seeded, "{query}");
            let (builds, passes) = (seed_index_builds(), kernel_proof_passes());
            // What a fresh plan gives over each graph value, on its first run.
            let fresh = |graph: &Value| run(&plan(&query, strict).0, graph, usize::MAX);
            let expected: Vec<Outcome> = graphs.iter().map(|g| fresh(g)).collect();
            assert_ne!(expected[0].0, expected[1].0, "{query}: g and h must differ");
            // One plan, alternating between the graph values, with indexes and proofs built
            // along the way, gives what a fresh plan gives each time.
            for round in 0..3 {
                for (graph, want) in graphs.iter().zip(&expected) {
                    assert_eq!(
                        &run(&reused, graph, usize::MAX),
                        want,
                        "{query}, strict {strict}, round {round}"
                    );
                }
            }
            // Each graph value built its own seed index once, exact or not, and proved its
            // kernel facts once per label: nothing was shared between them.
            let seeds = if seeded { graphs.len() } else { 0 };
            assert_eq!(seed_index_builds() - builds, seeds, "{query}, {strict}");
            assert_eq!(
                kernel_proof_passes() - passes,
                labels * graphs.len(),
                "{query}, {strict}"
            );
        }
    }
}

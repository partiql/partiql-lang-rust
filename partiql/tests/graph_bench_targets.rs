//! Checks the pinned targets of the graph benchmarks (`benches/graph/mod.rs`), so a wrong count
//! or a change in the generator fails here and not first in the benchmark job.

#[path = "../benches/graph/mod.rs"]
mod graph;

use graph::vm::{vm, vm_graph, vm_logical, vm_plan, vm_run, Names};
use graph::{bindings, logical, plan, run, target, GenGraph, Query, SCALES, TARGETS};
use partiql_vm::CompilationContext;
use std::sync::Arc;

#[test]
fn every_query_has_one_target_per_scale_and_start() {
    let mut expected = 0;
    for edges in SCALES {
        for query in Query::ALL {
            for &start in query.starts() {
                // `target` panics when the row is missing.
                let t = target(edges, query, start);
                assert!(t.budget >= 1_000_000, "{} {}", query.name(), start.name());
                expected += 1;
            }
        }
    }
    assert_eq!(TARGETS.len(), expected, "TARGETS has a row no query uses");
}

/// At 10k edges, every pinned count equals the oracle and the count PartiQL returns, within
/// the pinned budget, on `partiql-eval` and on `partiql-vm`, which spend the same work. The
/// larger scales are checked by the benchmark before it times them.
#[test]
fn the_10k_targets_match_the_oracle_and_partiql() {
    let edges = SCALES[0];
    let generated = GenGraph::generate(edges);
    let starts = generated.starts();
    let value = generated.to_value();
    let vm_value = vm_graph(&value);
    for query in Query::ALL {
        for &start in query.starts() {
            let t = target(edges, query, start);
            let node = start.node(starts);
            let name = format!("{} from {}", query.name(), start.name());
            assert_eq!(query.oracle(&generated, node), t.expected, "oracle, {name}");
            let text = query.partiql(node);
            let (count, used) = run(&plan(&text), bindings(&value), t.budget);
            assert_eq!(count, t.expected, "PartiQL, {name}");
            assert!(used <= t.budget, "{name} used {used} of {}", t.budget);
            let mut machine = vm(&vm_plan(&text), &vm_value, t.budget);
            // A VM run again gives the same count and spends the same work
            for attempt in 1..=3 {
                assert_eq!(
                    vm_run(&mut machine),
                    (count, used),
                    "partiql-vm run {attempt}, {name}"
                );
            }
        }
    }
}

/// A plan names its catalog by an id, which the VM gives to another context once the context that holds it is dropped.
/// `vm_plan` and `vm` share one context that is never dropped, so a context made between them can't take the id.
#[test]
fn a_plan_keeps_its_catalog_when_other_contexts_exist() {
    let edges = SCALES[0];
    let generated = GenGraph::generate(edges);
    let query = Query::ALL[0];
    let start = query.starts()[0];
    let plan = vm_plan(&query.partiql(start.node(generated.starts())));
    let mut other = CompilationContext::new();
    other.add_catalog("other", Arc::new(Names));
    let t = target(edges, query, start);
    let mut machine = vm(&plan, &vm_graph(&generated.to_value()), t.budget);
    assert_eq!(vm_run(&mut machine).0, t.expected);
}

/// The generator is pinned: the sizes, start nodes and their degrees do not move.
#[test]
fn the_generator_is_pinned() {
    for (edges, median, max, median_degree) in [
        (10_000, 160, 0, 3),
        (100_000, 1268, 0, 3),
        (1_000_000, 9764, 0, 3),
    ] {
        let g = GenGraph::generate(edges);
        let starts = g.starts();
        let out = g.out_degrees();
        assert_eq!((starts.median, starts.max), (median, max), "{edges} edges");
        assert_eq!(out[median as usize], median_degree, "{edges} edges");
        assert_eq!(
            out[max as usize],
            u64::from(graph::DEGREE_CAP),
            "{edges} edges"
        );
        assert_eq!(g.nodes.len(), edges / graph::EDGES_PER_NODE);
        assert_eq!(g.edges.len(), edges);
    }
}

/// At 10k edges, every path search benchmark returns the oracle's count and uses at most half
/// its pinned budget, the headroom `bench_graph.rs` checks before it times anything. A change
/// to how the search charges work fails here, not first in the benchmark job.
#[test]
fn the_10k_search_targets_fit_their_budgets() {
    use graph::search::{budget, query, runs};
    let edges = SCALES[0];
    let generated = GenGraph::generate(edges);
    let starts = generated.starts();
    let value = generated.to_value();
    let vm_value = vm_graph(&value);
    for &q in runs(edges) {
        let (text, expected) = query(&generated, starts, q);
        let limit = budget(edges, q);
        let (count, used) = run(&plan(&text), bindings(&value), limit);
        assert_eq!(count, expected, "{}", q.name());
        let mut machine = vm(&vm_plan(&text), &vm_value, limit);
        assert_eq!(
            vm_run(&mut machine),
            (count, used),
            "partiql-vm, {}",
            q.name()
        );
        assert!(
            used.saturating_mul(2) <= limit,
            "{} used {used} of {limit}",
            q.name()
        );
    }
}

/// Each benchmark query lowers to the same logical plan for both engines, but for name
/// resolution: the VM's planner resolves `g` to the catalog and `p` to the lateral search's
/// pairs, and `partiql-eval`'s, with no catalog, looks both up at run time. There `g` tries
/// `p.g` first, which no pair has, so both read the same graph and pairs. So the `vm_` series
/// and `partiql-eval`'s time one plan, and `partiql-eval`'s lateral search also pays for its
/// lookups.
#[test]
fn the_eval_and_vm_plans_match() {
    use graph::search::{query, runs};
    let edges = SCALES[0];
    let generated = GenGraph::generate(edges);
    let starts = generated.starts();
    let mut texts: Vec<String> = runs(edges)
        .iter()
        .map(|&q| query(&generated, starts, q).0)
        .collect();
    for q in Query::ALL {
        for &start in q.starts() {
            texts.push(q.partiql(start.node(starts)));
        }
    }
    for text in texts {
        let eval = format!("{:?}", logical(&text))
            .replace(
                r#"DynamicLookup([VarRef(CaseInsensitive("g"), Global), Path(VarRef(CaseInsensitive("p"), Local), [Key(CaseInsensitive("g"))])])"#,
                "G",
            )
            .replace(
                r#"DynamicLookup([VarRef(CaseInsensitive("g"), Global)])"#,
                "G",
            )
            .replace(
                r#"DynamicLookup([VarRef(CaseInsensitive("p"), Local), VarRef(CaseInsensitive("p"), Global)])"#,
                r#"VarRef(CaseInsensitive("p"), Local)"#,
            );
        let vm = format!("{:?}", vm_logical(&text)).replace(
            r#"DBRef(DBRef { catalog: "default", path: [CaseInsensitive("g")] })"#,
            "G",
        );
        assert!(eval.contains("value: G"), "`{text}` reads `g`");
        assert_eq!(eval, vm, "{text}");
    }
}

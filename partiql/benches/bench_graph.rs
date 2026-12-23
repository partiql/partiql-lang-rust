//! Graph query benchmarks over the pinned power-law graphs of `graph/mod.rs`, at 10k, 100k
//! and 1M edges, on `partiql-eval` and on `partiql-vm` (the `vm_` series).
//!
//! Each target checks its count against the pinned one before it is timed, and runs with its
//! pinned budget. The `Benchmark` workflow runs this suite in its own job, so the main job
//! sets `PARTIQL_SKIP_GRAPH_BENCH` to leave it out of its series.

mod graph;

use std::time::Duration;

use criterion::{
    black_box, criterion_group, criterion_main, BatchSize, BenchmarkId, Criterion, SamplingMode,
};

use graph::vm::{vm, vm_graph, vm_plan, vm_run};
use graph::{bindings, plan, run, target, GenGraph, Query, Start, SCALES};

/// The name of a scale, as in `1m`.
fn scale_name(edges: usize) -> String {
    match edges {
        e if e >= 1_000_000 => format!("{}m", e / 1_000_000),
        e => format!("{}k", e / 1_000),
    }
}

fn bench_graph(c: &mut Criterion) {
    if std::env::var_os("PARTIQL_SKIP_GRAPH_BENCH").is_some() {
        return;
    }
    for edges in SCALES {
        let generated = GenGraph::generate(edges);
        let starts = generated.starts();
        let value = generated.to_value();
        let vm_value = vm_graph(&value);

        let mut group = c.benchmark_group(format!("graph_{}", scale_name(edges)));
        group
            .sample_size(10)
            .warm_up_time(Duration::from_secs(1))
            .measurement_time(Duration::from_secs(5))
            .sampling_mode(SamplingMode::Flat);

        // B9 (T2): the build of the graph value, which builds its adjacency index, the only
        // place one is built, with its ids, labels and canonical order. The builders are made
        // outside the timed part.
        group.bench_function("b9_graph_build", |b| {
            b.iter_batched(
                || generated.to_builder(),
                |builder| builder.build().expect("a generated graph is valid"),
                BatchSize::LargeInput,
            )
        });
        // W2-B1 to W2-B4: path search prefixes. Each count is the breadth-first oracle's.
        for &query in graph::search::runs(edges) {
            let (text, expected) = graph::search::query(&generated, starts, query);
            let budget = graph::search::budget(edges, query);
            let compiled = plan(&text);
            let (count, used) = run(&compiled, bindings(&value), budget);
            assert_eq!(count, expected, "{}", query.name());
            assert!(
                used.saturating_mul(2) <= budget,
                "{} used {used} of {budget}",
                query.name()
            );
            group.bench_with_input(
                BenchmarkId::new(query.name(), "auto"),
                &compiled,
                |b, compiled| b.iter(|| run(black_box(compiled), bindings(&value), budget)),
            );
            // The same query on the VM, which must count the same and spend the same work
            let mut machine = vm(&vm_plan(&text), &vm_value, budget);
            assert_eq!(vm_run(&mut machine), (count, used), "vm {}", query.name());
            group.bench_function(
                BenchmarkId::new(format!("vm_{}", query.name()), "auto"),
                |b| b.iter(|| vm_run(black_box(&mut machine))),
            );
        }
        drop(generated);

        for query in Query::ALL {
            for &start in query.starts() {
                let t = target(edges, query, start);
                let text = query.partiql(start.node(starts));
                let compiled = plan(&text);
                let (count, used) = run(&compiled, bindings(&value), t.budget);
                assert_eq!(count, t.expected, "{text}");
                assert!(used <= t.budget, "{text} used {used} of {}", t.budget);
                group.bench_with_input(
                    BenchmarkId::new(query.name(), start.name()),
                    &compiled,
                    |b, compiled| b.iter(|| run(black_box(compiled), bindings(&value), t.budget)),
                );
                let mut machine = vm(&vm_plan(&text), &vm_value, t.budget);
                assert_eq!(vm_run(&mut machine), (count, used), "vm {text}");
                group.bench_function(
                    BenchmarkId::new(format!("vm_{}", query.name()), start.name()),
                    |b| b.iter(|| vm_run(black_box(&mut machine))),
                );
            }
        }

        // T1: B2 with a new plan for every query over the same graph value. The value keeps its
        // index, so the gap to B2 is planning alone.
        let t = target(edges, Query::TwoHop, Start::Median);
        let text = Query::TwoHop.partiql(Start::Median.node(starts));
        group.bench_function(BenchmarkId::new("t1_b2_new_plan", "median"), |b| {
            b.iter(|| {
                let compiled = plan(black_box(&text));
                let (count, _) = run(&compiled, bindings(&value), t.budget);
                assert_eq!(count, t.expected);
                count
            })
        });
        group.finish();
    }
}

criterion_group!(benches, bench_graph);
criterion_main!(benches);

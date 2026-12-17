//! Graph query benchmarks over the pinned power-law graphs of `graph/mod.rs`, at 10k, 100k
//! and 1M edges, on `partiql-eval`.
//!
//! Each target checks its count against the pinned one before it is timed, and runs with its
//! pinned budget. The `Benchmark` workflow runs this suite in its own job, so the main job
//! sets `PARTIQL_SKIP_GRAPH_BENCH` to leave it out of its series.

mod graph;

use std::time::Duration;

use criterion::{black_box, criterion_group, criterion_main, BenchmarkId, Criterion, SamplingMode};
use partiql_value::GraphIndex;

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

        let mut group = c.benchmark_group(format!("graph_{}", scale_name(edges)));
        group
            .sample_size(10)
            .warm_up_time(Duration::from_secs(1))
            .measurement_time(Duration::from_secs(5))
            .sampling_mode(SamplingMode::Flat);

        // B9 (T2): the adjacency index build. Its graph is dropped before the queries run, so
        // only one copy of the graph is alive while B3 and B4 collect their rows.
        let simple = generated.to_simple_graph();
        drop(generated);
        group.bench_function("b9_index_build", |b| {
            b.iter(|| GraphIndex::build(black_box(&simple)))
        });
        drop(simple);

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
            }
        }

        // T1: B2 with a new plan for every query, so each one plans and builds the index again.
        // Its gap to B2 is planning plus the index build; B9 times the build alone.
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

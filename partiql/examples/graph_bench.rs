//! The PartiQL side of the graph comparison harness in `benchmarks/graph/`.
//!
//! ```text
//! graph_bench export <edges> <dir>    write nodes.csv, edges.csv and meta.json
//! graph_bench check                   print every target's count from the oracle and PartiQL
//! graph_bench run <edges> <query> <start> <runs> <warmup-secs>
//!                                     time one target and print one JSON line
//! ```
//!
//! `run` checks the count before it times anything. It warms up for `warmup-secs` seconds, or
//! until 5 medians of 5 runs in a row move less than 2%, then prints the first (cold) run and
//! every timed run in nanoseconds. The harness computes the statistics, the same way for
//! every engine.

#[path = "../benches/graph/mod.rs"]
mod graph;

use std::fmt::Write as _;
use std::fs;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use graph::{bindings, plan, run, target, GenGraph, Query, Start, SCALES, TARGETS};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["export", edges, dir] => export(parse_edges(edges), Path::new(dir)),
        ["check"] => check(),
        ["run", edges, query, start, runs, warmup] => {
            let query = Query::from_name(query).unwrap_or_else(|| usage());
            let start = parse_start(start);
            time(
                parse_edges(edges),
                query,
                start,
                runs.parse().unwrap_or_else(|_| usage()),
                Duration::from_secs(warmup.parse().unwrap_or_else(|_| usage())),
            );
        }
        _ => usage(),
    }
}

fn usage() -> ! {
    eprintln!(
        "usage: graph_bench export <edges> <dir> | check | run <edges> <query> <start> <runs> <warmup-secs>"
    );
    std::process::exit(2)
}

fn parse_edges(s: &str) -> usize {
    match s.parse() {
        Ok(edges) if SCALES.contains(&edges) => edges,
        _ => usage(),
    }
}

fn parse_start(s: &str) -> Start {
    match s {
        "all" => Start::All,
        "median" => Start::Median,
        "max" => Start::Max,
        _ => usage(),
    }
}

/// Writes the graph as CSV, and the start nodes and pinned counts as JSON.
fn export(edges: usize, dir: &Path) {
    let graph = GenGraph::generate(edges);
    fs::create_dir_all(dir).expect("create the output directory");
    let mut nodes = BufWriter::new(fs::File::create(dir.join("nodes.csv")).expect("nodes.csv"));
    writeln!(nodes, "id,label,w").unwrap();
    for (i, n) in graph.nodes.iter().enumerate() {
        let label = if n.label_a { "A" } else { "B" };
        writeln!(nodes, "{i},{label},{}", n.w).unwrap();
    }
    nodes.flush().unwrap();
    let mut out = BufWriter::new(fs::File::create(dir.join("edges.csv")).expect("edges.csv"));
    writeln!(out, "id,src,dst,label,w").unwrap();
    for (k, e) in graph.edges.iter().enumerate() {
        writeln!(out, "{k},{},{},{},{}", e.src, e.dst, graph::EDGE_LABEL, e.w).unwrap();
    }
    out.flush().unwrap();

    let starts = graph.starts();
    let mut targets = String::new();
    for t in TARGETS.iter().filter(|t| t.edges == edges) {
        if !targets.is_empty() {
            targets.push_str(",\n    ");
        }
        let node = t
            .start
            .node(starts)
            .map_or("null".to_string(), |n| n.to_string());
        write!(
            targets,
            r#"{{"query": "{}", "start": "{}", "node": {node}, "expected": {}, "budget": {}}}"#,
            t.query.name(),
            t.start.name(),
            t.expected,
            t.budget
        )
        .unwrap();
    }
    let meta = format!(
        r#"{{
  "edges": {edges},
  "nodes": {},
  "seed": {},
  "degree_exponent": {},
  "degree_cap": {},
  "median_node": {},
  "max_node": {},
  "targets": [
    {targets}
  ]
}}
"#,
        graph.nodes.len(),
        graph::SEED,
        graph::DEGREE_EXPONENT,
        graph::DEGREE_CAP,
        starts.median,
        starts.max,
    );
    fs::write(dir.join("meta.json"), meta).expect("meta.json");
}

/// Prints every target as a Rust `Target` literal, with the oracle's count and the work
/// PartiQL uses, so the table in `benches/graph/mod.rs` can be checked or regenerated.
fn check() {
    for edges in SCALES {
        let graph = GenGraph::generate(edges);
        let starts = graph.starts();
        let out = graph.out_degrees();
        eprintln!(
            "{edges} edges: {} nodes, median node {} (out-degree {}), max node {} (out-degree {})",
            graph.nodes.len(),
            starts.median,
            out[starts.median as usize],
            starts.max,
            out[starts.max as usize],
        );
        let value = graph.to_value();
        for query in Query::ALL {
            for &start in query.starts() {
                let node = start.node(starts);
                let oracle = query.oracle(&graph, node);
                let (count, used) = run(&plan(&query.partiql(node)), bindings(&value), usize::MAX);
                assert_eq!(
                    count,
                    oracle,
                    "{} {} at {edges}",
                    query.name(),
                    start.name()
                );
                println!(
                    "    // used {used}\n    Target {{ edges: {edges}, query: Query::{query:?}, start: Start::{start:?}, expected: {count}, budget: {} }},",
                    budget_above(used)
                );
            }
        }
    }
}

/// A round budget above `used`: twice it, rounded up to a power of ten times 1, 2 or 5, and
/// at least the default.
fn budget_above(used: usize) -> usize {
    let want = used.saturating_mul(2).max(1_000_000);
    let mut step = 1usize;
    loop {
        for m in [1, 2, 5] {
            if step * m >= want {
                return step * m;
            }
        }
        step *= 10;
    }
}

/// Times one target and prints one JSON line.
fn time(edges: usize, query: Query, start: Start, runs: usize, warmup: Duration) {
    let t = target(edges, query, start);
    let graph = GenGraph::generate(edges);
    let node = start.node(graph.starts());
    let load = Instant::now();
    let value = graph.to_value();
    let load_ns = load.elapsed().as_nanos();
    drop(graph);
    let compiled = plan(&query.partiql(node));

    let once = || {
        let b = bindings(&value);
        let begin = Instant::now();
        let (count, used) = run(&compiled, b, t.budget);
        (begin.elapsed().as_nanos(), count, used)
    };
    // The first run builds the index, so it is reported apart as the cold run.
    let (cold, count, used) = once();
    assert_eq!(count, t.expected, "the count of {}", query.name());

    let began = Instant::now();
    let mut medians: Vec<u128> = vec![];
    while began.elapsed() < warmup {
        let mut five: Vec<u128> = (0..5).map(|_| once().0).collect();
        five.sort_unstable();
        medians.push(five[2]);
        if medians.len() >= 5 {
            let last = &medians[medians.len() - 5..];
            let (lo, hi) = (last.iter().min().unwrap(), last.iter().max().unwrap());
            if (*hi - *lo) * 50 < *lo {
                break;
            }
        }
    }
    let samples: Vec<String> = (0..runs).map(|_| once().0.to_string()).collect();
    println!(
        r#"{{"engine": "partiql-eval", "edges": {edges}, "query": "{}", "start": "{}", "count": {count}, "used": {used}, "budget": {}, "load_ns": {load_ns}, "cold_ns": {cold}, "samples_ns": [{}]}}"#,
        query.name(),
        start.name(),
        t.budget,
        samples.join(", ")
    );
}

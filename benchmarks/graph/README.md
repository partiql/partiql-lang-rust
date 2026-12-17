# Graph benchmarks

Two parts run the same graphs and the same queries:

- **The criterion suite**, `partiql/benches/bench_graph.rs`. It times `partiql-eval` only. The `Benchmark` workflow runs it in its read-only `graph` job, on the CodeBuild runner.
- **The comparison harness**, `harness.py` in this directory. It runs PartiQL, DuckDB with DuckPGQ, and Neo4j on one machine, one after another. It is a manual script, and CI does not run it.

## The graphs

`partiql/benches/graph/mod.rs` generates every graph. The generator is pinned:

| Parameter | Value |
|---|---|
| Seed | `0x5EED_2026_1216`, with SplitMix64, so no `rand` release changes the graph |
| Sizes | 10k, 100k and 1M edges, with 1k, 10k and 100k nodes |
| Out-degree | Power law with exponent 2: sources drawn with integer weight `2^40 / (i + 1)` |
| Degree cap | 1,000 outgoing edges per node |
| Destinations | Uniform, never the source, so there are no self-loops |
| Labels | Every edge has label `E`. Every node has label `A` or `B`, half each |
| Properties | Nodes `{id, w}`, edges `{w}`, with `w` in `0..100` |

The edges are directed, and parallel edges can occur. With no self-loops, Cypher's default match mode (different relationships) gives the same rows as WALK on B1 to B4 and B8.

Single-start queries run from two nodes: the lowest id with the median out-degree (3 at every size), and the lowest id with the largest (node 0, with 1,000 edges).

## The queries

Each query is a `COUNT(*)`. Every target, a query at one size from one start, has a pinned count and a pinned `max_graph_bindings` budget in `TARGETS` in `partiql/benches/graph/mod.rs`. Every engine checks its count against that number before it times anything. `cargo run --release -p partiql --example graph_bench -- check` recomputes the counts with plain loops over the edge list and with PartiQL, and prints the table again.

| Id | PartiQL pattern | Measures |
|---|---|---|
| B1 | `(a WHERE a.id = s) -[:E]-> (b)` | one-hop count from one node |
| B2 | `(a WHERE a.id = s) -[:E]-> (m) -[:E]-> (b)` | two-hop count from one node (T3) |
| B3 | `(a) -[:E]-> (m) -[:E]-> (b)` | two-hop count over all nodes (T4) |
| B4 | `(a) -[:E]-> (m:A WHERE m.w < 50) -[:E]-> (b)` | B3 with a label and a property test |
| B5 | `WALK` and `TRAIL (a WHERE a.id = s) -[:E]->{1,3} (b)` | bounded quantifier and path mode |
| B8 | `(a WHERE ELEMENT_ID(a) = 'ns') -[:E]-> (m) -[:E]-> (b)` | B2 seeded by element id |
| B9 | `GraphIndex::build` | index build time and bytes per adjacency entry (T2) |
| T1 | B2 with a new plan per query | the index build that each query pays today |

The other targets wait for features. T5 needs `ANY SHORTEST`, T6 needs a build with budget charging compiled out, and T7 needs the WASM script. B6 needs stored graph values in pqlite, and B7 needs the VM's graph operator.

## Pins

| Engine | Version | How it runs |
|---|---|---|
| PartiQL | this checkout, `partiql-eval`, release build | `graph_bench` example, one process per target |
| DuckDB | `v2.0.1` (`8d78114`), the `duckdb` submodule of DuckPGQ `90a4426` | Python package `duckdb==2.0.1`, which is built from the same commit, loading the extension from `build_duckpgq.sh`. `threads = 1` |
| Neo4j | Community `2026.11.0`, image pinned by digest in `harness.py` | Cypher 25, `runtime=slotted`, a range index on `:N(id)`, loaded with `neo4j-admin database import full` |

DuckDB runs each query twice: through DuckPGQ's `GRAPH_TABLE`, and as the plain SQL joins it rewrites to. DuckPGQ has one label per table, so B4 tests the `label` column. Its `->{1,3}` returns one row per node it reaches, not one per walk, so its B5 WALK is timed and marked, not compared as equal work. It has no TRAIL. The SQL form of B5 TRAIL uses edge id inequalities, which are exact for `{1,3}`. DuckDB and Neo4j have no element id lookup, so their B8 is B2.

## What is timed

- **Execute only.** PartiQL runs a compiled plan, and Neo4j reports `resultAvailableAfter` plus `resultConsumedAfter`. DuckDB runs a prepared statement, timed in Python around `EXECUTE` and the fetch of its one row, so its times include that call. Neo4j's server times are whole milliseconds, so `harness.py` also keeps the client wall time per run.
- **Warm runs.** Each target warms up for 10 seconds, or until 5 medians of 5 runs in a row move less than 2%. Then 20 timed runs give the median, p95 and MAD. The first run is reported apart as the cold run. For PartiQL it builds the index.
- **One core.** On Linux every engine runs under `taskset -c <core>`, and Neo4j's container under `--cpuset-cpus`, which holds its JIT and GC threads too. macOS has no CPU affinity, so there only the container is pinned.
- **Peak memory.** The peak resident set of the PartiQL process per target, of the DuckDB process per graph size, and of the Neo4j container (cgroup `memory.peak`) per graph size.

## Running the comparison

Keep the engines and the data outside the repository. The commands below use `~/bench-engines`.

```bash
# The tools: cmake and ninja for the build, and the drivers.
python3 -m venv ~/bench-engines/.venv
~/bench-engines/.venv/bin/pip install cmake ninja duckdb==2.0.1 neo4j
export PATH=~/bench-engines/.venv/bin:$PATH

# DuckPGQ and its DuckDB, from source (about 15 minutes on 8 cores).
benchmarks/graph/build_duckpgq.sh ~/bench-engines

# Neo4j.
docker pull neo4j:2026.11.0-community

H="python benchmarks/graph/harness.py"
W="--work ~/bench-engines/work --core 2"
$H export $W
$H partiql $W
$H duckdb $W --duckpgq ~/bench-engines/duckpgq/build/release/extension/duckpgq/duckpgq.duckdb_extension
$H neo4j $W
$H report $W > ~/bench-engines/work/report.md
```

`neo4j` uses `docker`, `finch` or `podman`, whichever is running. It publishes Bolt on `127.0.0.1` only, with a random password per run, and removes the container when it is done. `--heap` and `--pagecache` set Neo4j's memory, 4g and 2g by default.

A baseline report names the machine, the commit and each engine's pin. See `BASELINE.md`.

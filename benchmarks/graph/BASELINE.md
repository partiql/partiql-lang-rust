# Graph benchmark baseline

The first numbers for the graph suite, from `harness.py` (see README.md), with the counts checked equal on every engine before timing.

## Machine and pins

| | |
|---|---|
| Machine | Apple M4 Pro, 14 cores (10 performance, 4 efficiency), 48 GB, macOS 26.7.4 |
| PartiQL | `main` at `c494a15`, `partiql-eval`, release build, Rust 1.98.1 |
| DuckDB | `v2.0.1` (`8d78114`), Python package, with DuckPGQ `90a4426` built from source by `build_duckpgq.sh`. `threads = 1` |
| Neo4j | Community `2026.11.0`, image `sha256:c105b851...`, in a Linux VM (Finch, 7 vCPUs, 24 GiB). Heap 4g, page cache 2g |
| Date | 2026-12-16 |

**Read these numbers as a first look, not as the reference baseline.**

- macOS has no CPU affinity, so PartiQL and DuckDB ran unpinned, single-threaded. Neo4j's container ran on one VM core with `--cpuset-cpus`.
- Other builds were running on the machine. The load average was between 9 and 77 on 14 cores during the runs.
- Neo4j ran in a VM and was reached over Bolt, so its client wall times include a VM network hop.

The reference baseline is the CodeBuild runner that `benchmark.yml` uses, with `taskset`. Its `graph` job runs the criterion suite only. The comparison against DuckDB and Neo4j on that runner is still to do.

## What ran

- The comparison harness, on all three engines, at 10k, 100k and 1M edges: B1 to B5, B8 and B9, and T1 from the criterion suite.
- The criterion suite, `cargo bench -p partiql --bench bench_graph`, locally.

What did not run: T5 (needs `ANY SHORTEST`), T6 (needs a build with budget charging compiled out), T7 (needs the WASM script), B6 (needs stored graph values) and B7 (needs the VM's graph operator). The `graph` CI job runs only on pushes to `main`, so it has not run yet.

## Targets

| # | Target | This run | Status |
|---|---|---|---|
| T1 | 1 index build per graph value | A new plan rebuilds the index: B2's first run at 1M edges takes 180 ms, then 5.8 ms | Not met; the index lives in the match expression |
| T2 | Index build at 1M edges under 200 ms, and under 24 bytes per adjacency entry | 172 ms, 84.6 bytes per entry | Time met, bytes not |
| T3 | Two-hop count from one node at 1M edges under 1 ms | 5.8 ms from the median node, 9.0 ms from the maximum | Not met |
| T4 | Two-hop count over all nodes: VM no slower than `partiql-eval` | `partiql-eval` 5.2 s; the VM cannot run graphs yet | Baseline only |

## Medians

Median milliseconds over 20 warm runs. Neo4j's server time is whole milliseconds, so its client wall time is beside it. A DuckPGQ value in brackets is timed but not equal work: DuckPGQ's `->{1,3}` returns one row per node reached, not one per walk.

| Edges | Query | Start | partiql-eval (eval) | duckdb (sql) | duckdb (duckpgq) | neo4j (slotted) | neo4j (wall) |
|---|---|---|---|---|---|---|---|
| 10000 | b1_one_hop | median | 0.061 | 0.090 | 0.278 | 2.000 | 4.300 |
| 10000 | b1_one_hop | max | 0.305 | 0.085 | 0.307 | 2.000 | 3.865 |
| 10000 | b2_two_hop | median | 0.073 | 0.185 | 0.527 | 1.000 | 2.661 |
| 10000 | b2_two_hop | max | 2.384 | 0.243 | 0.757 | 2.000 | 3.263 |
| 10000 | b3_two_hop_all | all | 31.670 | 0.139 | 0.554 | 9.000 | 11.261 |
| 10000 | b4_two_hop_all_filtered | all | 8.066 | 0.401 | 0.728 | 3.000 | 3.499 |
| 10000 | b5_trail_1_3 | median | 0.127 | 0.560 |  | 3.000 | 10.514 |
| 10000 | b5_trail_1_3 | max | 42.212 | 1.305 |  | 9.000 | 10.023 |
| 10000 | b5_walk_1_3 | median | 0.135 | 0.501 | [1.864] | 1.000 | 1.648 |
| 10000 | b5_walk_1_3 | max | 41.229 | 0.948 | [1.859] | 8.000 | 8.441 |
| 10000 | b8_two_hop_element_id | median | 0.090 | 0.179 | 0.529 | 0.000 | 1.113 |
| 10000 | b8_two_hop_element_id | max | 2.420 | 0.247 | 0.724 | 1.000 | 1.608 |
| 100000 | b1_one_hop | median | 0.591 | 0.123 | 0.360 | 2.000 | 4.656 |
| 100000 | b1_one_hop | max | 0.777 | 0.093 | 0.346 | 2.000 | 4.263 |
| 100000 | b2_two_hop | median | 0.510 | 0.291 | 0.641 | 2.000 | 2.827 |
| 100000 | b2_two_hop | max | 3.103 | 0.379 | 0.941 | 2.000 | 3.210 |
| 100000 | b3_two_hop_all | all | 352.224 | 0.311 | 1.215 | 62.000 | 63.075 |
| 100000 | b4_two_hop_all_filtered | all | 93.920 | 0.546 | 1.165 | 18.000 | 19.405 |
| 100000 | b5_trail_1_3 | median | 0.601 | 0.767 |  | 0.000 | 0.504 |
| 100000 | b5_trail_1_3 | max | 42.866 | 2.122 |  | 7.000 | 7.563 |
| 100000 | b5_walk_1_3 | median | 0.596 | 0.689 | [5.247] | 1.000 | 1.322 |
| 100000 | b5_walk_1_3 | max | 41.403 | 1.776 | [5.422] | 7.000 | 8.549 |
| 100000 | b8_two_hop_element_id | median | 0.793 | 0.324 | 0.663 | 0.000 | 2.787 |
| 100000 | b8_two_hop_element_id | max | 3.144 | 0.379 | 0.948 | 1.000 | 2.674 |
| 1000000 | b1_one_hop | median | 5.902 | 0.502 | 0.757 | 2.000 | 3.730 |
| 1000000 | b1_one_hop | max | 5.382 | 0.094 | 0.442 | 1.000 | 1.933 |
| 1000000 | b2_two_hop | median | 5.794 | 1.407 | 1.958 | 1.000 | 2.020 |
| 1000000 | b2_two_hop | max | 9.028 | 1.363 | 2.806 | 2.000 | 4.997 |
| 1000000 | b3_two_hop_all | all | 5196.083 | 2.323 | 8.588 | 701.500 | 692.383 |
| 1000000 | b4_two_hop_all_filtered | all | 1535.008 | 4.168 | 7.889 | 357.000 | 361.898 |
| 1000000 | b5_trail_1_3 | median | 5.335 | 3.421 |  | 2.000 | 7.638 |
| 1000000 | b5_trail_1_3 | max | 80.078 | 5.418 |  | 16.000 | 17.990 |
| 1000000 | b5_walk_1_3 | median | 5.259 | 3.102 | [48.103] | 2.000 | 9.241 |
| 1000000 | b5_walk_1_3 | max | 79.437 | 4.634 | [50.991] | 19.000 | 23.480 |
| 1000000 | b8_two_hop_element_id | median | 7.885 | 1.439 | 1.931 | 1.000 | 1.827 |
| 1000000 | b8_two_hop_element_id | max | 12.231 | 1.350 | 2.581 | 1.000 | 1.669 |


## Gaps against DuckDB

Ratios are PartiQL's median over DuckDB's plain SQL median at 1M edges.

| Gap | Cause | Polish |
|---|---|---|
| B3 2,200 times, B4 370 times | DuckDB counts the 10M two-hop matches in 2.3 ms, 0.2 ns a match, so it never builds them: its join and aggregate work on counts per key over 2,048-row vectors. PartiQL builds a binding row per match, about 520 ns each, collects all of them in a bag, then counts | Factorized counting for `COUNT(*)` over a fixed pattern (W5). Stream matches into the aggregate instead of a bag. Batch expansion with label bitmasks (W5 step 16) |
| B1 12 times, B2 4 times, B8 5.5 times | PartiQL finds the start by testing `a.id = s` on all 100k nodes, about 5 ms, before it reads one edge. B8's `ELEMENT_ID` test costs more, 7.9 ms. DuckDB filters `src` with a vectorized scan and zone maps | A seed lookup: keep the builder's id map in the topology and seed from `ELEMENT_ID(a) = ...` (W5). Push a start equality into the head scan |
| B5 from the maximum node 15 to 17 times | DuckDB joins the edge table three times, as sets of rows. PartiQL keeps each path with its group variable lists and checks the mode per step, about 600 ns a path | Skip group lists that no column reads. A per-step edge bitset for short TRAIL paths (W5) |
| Peak memory at 1M edges: 9.4 GB against 248 MB | The bag of 10M binding rows in B3. The graph value with string ids and tuple payloads, and its index at 85 bytes per entry (T2) | Streaming into the aggregate, as above. The `u32` topology and label CSRs (W1, W5 step 16) |
| Index rebuilt per plan (T1) | One cached index per match expression. A new plan pays 172 ms at 1M edges | The stored index (W1, step 9) |

Where PartiQL leads DuckDB: single-start queries on small graphs. At 10k edges B1 and B2 from the median node take 0.061 and 0.073 ms, against 0.090 and 0.185 ms. B5 from the median node is 0.13 ms against 0.50 ms at 10k edges, and 0.60 ms against 0.69 ms at 100k. DuckPGQ's `GRAPH_TABLE` costs 0.2 to 6 ms more than the SQL it rewrites to, so PartiQL is closer to DuckPGQ than to DuckDB.

## Gaps against Neo4j

Ratios are PartiQL's median over Neo4j's server median at 1M edges. Neo4j's single-start times round to 1 or 2 ms, so those ratios are rough.

| Gap | Cause | Polish |
|---|---|---|
| B3 7.4 times, B4 4.3 times | Neo4j expands from its record store, already in the page cache, in the slotted runtime, and only counts. PartiQL builds and keeps a row per match | Streaming into the aggregate and factorized counting, as for DuckDB. Batch suspensions over up to 1,024 candidates (W5 step 16) |
| B1, B2, B8 about 3 to 8 times | A range index seek on `:N(id)`, then index-free adjacency. PartiQL scans every node for the start | The seed lookup, as for DuckDB |
| B5 from the maximum node 4 to 5 times | A pruning variable-length expand with one relationship-uniqueness check per step | The per-step edge bitset, and skipping unread group lists |
| B4 label test | A token lookup index per label | Per-label node lists in the topology, so a labeled node reads only its label (W5) |

Where PartiQL leads Neo4j: anything that pays Neo4j's round trip or start. Neo4j's client wall time is 2 to 4 ms for a single-start query at any size, while PartiQL's single-start queries at 10k and 100k edges run in 0.06 to 3 ms in process. Loading the 1M-edge graph takes PartiQL 0.4 s and Neo4j's import 13 s.

## Cold runs and loading, 1M edges

| Engine | Load | B2 first run, median node | B3 first run |
|---|---|---|---|
| PartiQL | 0.4 s, graph value from the generator | 180 ms (builds the index) | 5.0 s |
| DuckDB | 0.15 s, CSV into tables | 1.5 ms (SQL), 2.1 ms (DuckPGQ) | 6.7 ms (SQL), 9.0 ms (DuckPGQ) |
| Neo4j | 13 s, `neo4j-admin database import` | 161 ms | 1.3 s |

## Peak memory

Peak resident set, MiB: of the PartiQL process (largest target), of the DuckDB process, and of the Neo4j container (cgroup `memory.peak`, which includes its 4g heap reserved up front).

| Edges | PartiQL | DuckDB | Neo4j |
|---|---|---|---|
| 10k | 599 | 172 | 4,853 |
| 100k | 2,743 | 177 | 4,889 |
| 1M | 9,364 | 248 | 4,985 |

## Index build (B9, T2)

| Edges | Median ms | Bytes per adjacency entry |
|---|---|---|
| 10k | 0.8 | 124.8 |
| 100k | 11.2 | 102.5 |
| 1M | 172.4 | 84.6 |

The bytes come from a counting allocator in `graph_index`, and a directed edge has two entries. Each step is two `usize` ids, 16 bytes, and the index keeps every step twice, once in `steps` and once in `labeled`, so the steps alone take 32 bytes per entry. The rest is the edge ends, the label-range `HashMap` and the offsets.

## Criterion suite

`cargo bench -p partiql --bench bench_graph` on the same machine, 10 samples each, in nanoseconds per run. The suite and the harness agree within the noise of a loaded machine.

```text
test graph_10k/b9_index_build ... bench:      696748 ns/iter (+/- 8874)
test graph_10k/b1_one_hop/median ... bench:       58811 ns/iter (+/- 166)
test graph_10k/b1_one_hop/max ... bench:      274505 ns/iter (+/- 4489)
test graph_10k/b2_two_hop/median ... bench:       66151 ns/iter (+/- 327)
test graph_10k/b2_two_hop/max ... bench:     2121678 ns/iter (+/- 6150)
test graph_10k/b3_two_hop_all/all ... bench:    28102887 ns/iter (+/- 374742)
test graph_10k/b4_two_hop_all_filtered/all ... bench:     7436527 ns/iter (+/- 46569)
test graph_10k/b5_walk_1_3/median ... bench:      118422 ns/iter (+/- 700)
test graph_10k/b5_walk_1_3/max ... bench:    37748111 ns/iter (+/- 265502)
test graph_10k/b5_trail_1_3/median ... bench:      118675 ns/iter (+/- 1051)
test graph_10k/b5_trail_1_3/max ... bench:    37844610 ns/iter (+/- 407961)
test graph_10k/b8_two_hop_element_id/median ... bench:       79680 ns/iter (+/- 388)
test graph_10k/b8_two_hop_element_id/max ... bench:     2179058 ns/iter (+/- 16493)
test graph_10k/t1_b2_new_plan/median ... bench:      767206 ns/iter (+/- 5601)
test graph_100k/b9_index_build ... bench:    12125481 ns/iter (+/- 251015)
test graph_100k/b1_one_hop/median ... bench:      561680 ns/iter (+/- 6507)
test graph_100k/b1_one_hop/max ... bench:      796907 ns/iter (+/- 9482)
test graph_100k/b2_two_hop/median ... bench:      582490 ns/iter (+/- 6889)
test graph_100k/b2_two_hop/max ... bench:     2875741 ns/iter (+/- 85993)
test graph_100k/b3_two_hop_all/all ... bench:   300064250 ns/iter (+/- 6578919)
test graph_100k/b4_two_hop_all_filtered/all ... bench:    85705093 ns/iter (+/- 1786160)
test graph_100k/b5_walk_1_3/median ... bench:      571287 ns/iter (+/- 3533)
test graph_100k/b5_walk_1_3/max ... bench:    39057961 ns/iter (+/- 601079)
test graph_100k/b5_trail_1_3/median ... bench:      571642 ns/iter (+/- 3051)
test graph_100k/b5_trail_1_3/max ... bench:    38328594 ns/iter (+/- 640173)
test graph_100k/b8_two_hop_element_id/median ... bench:      703775 ns/iter (+/- 3380)
test graph_100k/b8_two_hop_element_id/max ... bench:     2906560 ns/iter (+/- 41008)
test graph_100k/t1_b2_new_plan/median ... bench:    13015925 ns/iter (+/- 220397)
test graph_1m/b9_index_build ... bench:   178233298 ns/iter (+/- 3437255)
test graph_1m/b1_one_hop/median ... bench:     5646471 ns/iter (+/- 39693)
test graph_1m/b1_one_hop/max ... bench:     5890153 ns/iter (+/- 37606)
test graph_1m/b2_two_hop/median ... bench:     5723444 ns/iter (+/- 38709)
test graph_1m/b2_two_hop/max ... bench:     9201058 ns/iter (+/- 100526)
test graph_1m/b3_two_hop_all/all ... bench:  4401914604 ns/iter (+/- 186392353)
test graph_1m/b4_two_hop_all_filtered/all ... bench:  1313906520 ns/iter (+/- 35066400)
test graph_1m/b5_walk_1_3/median ... bench:     5860781 ns/iter (+/- 93248)
test graph_1m/b5_walk_1_3/max ... bench:    74700104 ns/iter (+/- 856223)
test graph_1m/b5_trail_1_3/median ... bench:     5842613 ns/iter (+/- 88977)
test graph_1m/b5_trail_1_3/max ... bench:    74495517 ns/iter (+/- 474436)
test graph_1m/b8_two_hop_element_id/median ... bench:     7141131 ns/iter (+/- 49733)
test graph_1m/b8_two_hop_element_id/max ... bench:    10797958 ns/iter (+/- 244888)
test graph_1m/t1_b2_new_plan/median ... bench:   188573118 ns/iter (+/- 1614834)
```

`t1_b2_new_plan` is B2 with a new plan for every run, so each run builds the index again. At 1M edges it is 189 ms against B2's 5.7 ms.

## Every run

<details>
<summary>Median, p95, MAD and peak resident set for every engine and target</summary>

| Edges | Query | Start | Count | Engine | Median ms | p95 ms | MAD ms | Peak RSS MiB |
|---|---|---|---|---|---|---|---|---|
| 10000 | b1_one_hop | median | 3 | partiql-eval (eval) | 0.061 | 0.066 | 0.000 | 19 |
| 10000 | b1_one_hop | max | 1000 | partiql-eval (eval) | 0.305 | 0.334 | 0.002 | 20 |
| 10000 | b2_two_hop | median | 26 | partiql-eval (eval) | 0.073 | 0.077 | 0.000 | 20 |
| 10000 | b2_two_hop | max | 7827 | partiql-eval (eval) | 2.384 | 2.420 | 0.020 | 26 |
| 10000 | b3_two_hop_all | all | 103231 | partiql-eval (eval) | 31.670 | 32.418 | 0.284 | 584 |
| 10000 | b4_two_hop_all_filtered | all | 25313 | partiql-eval (eval) | 8.066 | 8.166 | 0.041 | 39 |
| 10000 | b5_walk_1_3 | median | 156 | partiql-eval (eval) | 0.135 | 0.140 | 0.002 | 20 |
| 10000 | b5_walk_1_3 | max | 95095 | partiql-eval (eval) | 41.229 | 42.635 | 0.326 | 599 |
| 10000 | b5_trail_1_3 | median | 156 | partiql-eval (eval) | 0.127 | 0.133 | 0.002 | 20 |
| 10000 | b5_trail_1_3 | max | 95078 | partiql-eval (eval) | 42.212 | 42.897 | 0.416 | 514 |
| 10000 | b8_two_hop_element_id | median | 26 | partiql-eval (eval) | 0.090 | 0.106 | 0.002 | 19 |
| 10000 | b8_two_hop_element_id | max | 7827 | partiql-eval (eval) | 2.420 | 2.455 | 0.020 | 25 |
| 100000 | b1_one_hop | median | 3 | partiql-eval (eval) | 0.591 | 0.684 | 0.012 | 85 |
| 100000 | b1_one_hop | max | 1000 | partiql-eval (eval) | 0.777 | 0.808 | 0.006 | 87 |
| 100000 | b2_two_hop | median | 5 | partiql-eval (eval) | 0.510 | 0.525 | 0.004 | 88 |
| 100000 | b2_two_hop | max | 7974 | partiql-eval (eval) | 3.103 | 3.445 | 0.139 | 90 |
| 100000 | b3_two_hop_all | all | 994072 | partiql-eval (eval) | 352.224 | 462.408 | 12.044 | 2743 |
| 100000 | b4_two_hop_all_filtered | all | 244184 | partiql-eval (eval) | 93.920 | 98.828 | 1.929 | 1085 |
| 100000 | b5_walk_1_3 | median | 21 | partiql-eval (eval) | 0.596 | 0.613 | 0.003 | 85 |
| 100000 | b5_walk_1_3 | max | 82191 | partiql-eval (eval) | 41.403 | 42.336 | 0.578 | 585 |
| 100000 | b5_trail_1_3 | median | 21 | partiql-eval (eval) | 0.601 | 0.621 | 0.028 | 87 |
| 100000 | b5_trail_1_3 | max | 82190 | partiql-eval (eval) | 42.866 | 44.454 | 0.569 | 583 |
| 100000 | b8_two_hop_element_id | median | 5 | partiql-eval (eval) | 0.793 | 0.843 | 0.009 | 87 |
| 100000 | b8_two_hop_element_id | max | 7974 | partiql-eval (eval) | 3.144 | 3.421 | 0.036 | 90 |
| 1000000 | b1_one_hop | median | 3 | partiql-eval (eval) | 5.902 | 5.983 | 0.024 | 811 |
| 1000000 | b1_one_hop | max | 1000 | partiql-eval (eval) | 5.382 | 5.471 | 0.052 | 811 |
| 1000000 | b2_two_hop | median | 4 | partiql-eval (eval) | 5.794 | 5.858 | 0.050 | 811 |
| 1000000 | b2_two_hop | max | 11669 | partiql-eval (eval) | 9.028 | 10.038 | 0.233 | 818 |
| 1000000 | b3_two_hop_all | all | 9966182 | partiql-eval (eval) | 5196.083 | 7787.874 | 276.492 | 9364 |
| 1000000 | b4_two_hop_all_filtered | all | 2450559 | partiql-eval (eval) | 1535.008 | 2849.393 | 80.911 | 3024 |
| 1000000 | b5_walk_1_3 | median | 55 | partiql-eval (eval) | 5.259 | 5.383 | 0.052 | 741 |
| 1000000 | b5_walk_1_3 | max | 129806 | partiql-eval (eval) | 79.437 | 80.269 | 0.521 | 894 |
| 1000000 | b5_trail_1_3 | median | 55 | partiql-eval (eval) | 5.335 | 5.900 | 0.144 | 813 |
| 1000000 | b5_trail_1_3 | max | 129806 | partiql-eval (eval) | 80.078 | 81.507 | 0.555 | 892 |
| 1000000 | b8_two_hop_element_id | median | 4 | partiql-eval (eval) | 7.885 | 8.141 | 0.131 | 741 |
| 1000000 | b8_two_hop_element_id | max | 11669 | partiql-eval (eval) | 12.231 | 12.937 | 0.290 | 818 |
| 10000 | b1_one_hop | median | 3 | duckdb (sql) | 0.090 | 0.145 | 0.000 | 172 |
| 10000 | b1_one_hop | median | 3 | duckdb (duckpgq) | 0.278 | 0.283 | 0.001 | 172 |
| 10000 | b1_one_hop | max | 1000 | duckdb (sql) | 0.085 | 0.137 | 0.000 | 172 |
| 10000 | b1_one_hop | max | 1000 | duckdb (duckpgq) | 0.307 | 0.337 | 0.004 | 172 |
| 10000 | b2_two_hop | median | 26 | duckdb (sql) | 0.185 | 0.260 | 0.005 | 172 |
| 10000 | b2_two_hop | median | 26 | duckdb (duckpgq) | 0.527 | 0.741 | 0.017 | 172 |
| 10000 | b2_two_hop | max | 7827 | duckdb (sql) | 0.243 | 0.309 | 0.006 | 172 |
| 10000 | b2_two_hop | max | 7827 | duckdb (duckpgq) | 0.757 | 1.023 | 0.047 | 172 |
| 10000 | b3_two_hop_all | all | 103231 | duckdb (sql) | 0.139 | 0.143 | 0.001 | 172 |
| 10000 | b3_two_hop_all | all | 103231 | duckdb (duckpgq) | 0.554 | 0.745 | 0.024 | 172 |
| 10000 | b4_two_hop_all_filtered | all | 25313 | duckdb (sql) | 0.401 | 0.414 | 0.003 | 172 |
| 10000 | b4_two_hop_all_filtered | all | 25313 | duckdb (duckpgq) | 0.728 | 1.002 | 0.043 | 172 |
| 10000 | b5_walk_1_3 | median | 156 | duckdb (sql) | 0.501 | 0.664 | 0.012 | 172 |
| 10000 | b5_walk_1_3 | median | 150 | duckdb (duckpgq), marked: reachability, one row per node reached | 1.864 | 2.411 | 0.138 | 172 |
| 10000 | b5_walk_1_3 | max | 95095 | duckdb (sql) | 0.948 | 1.208 | 0.014 | 172 |
| 10000 | b5_walk_1_3 | max | 1000 | duckdb (duckpgq), marked: reachability, one row per node reached | 1.859 | 2.386 | 0.080 | 172 |
| 10000 | b5_trail_1_3 | median | 156 | duckdb (sql) | 0.560 | 0.709 | 0.001 | 172 |
| 10000 | b5_trail_1_3 | max | 95078 | duckdb (sql) | 1.305 | 1.646 | 0.081 | 172 |
| 10000 | b8_two_hop_element_id | median | 26 | duckdb (sql) | 0.179 | 0.184 | 0.001 | 172 |
| 10000 | b8_two_hop_element_id | median | 26 | duckdb (duckpgq) | 0.529 | 0.702 | 0.026 | 172 |
| 10000 | b8_two_hop_element_id | max | 7827 | duckdb (sql) | 0.247 | 0.256 | 0.002 | 172 |
| 10000 | b8_two_hop_element_id | max | 7827 | duckdb (duckpgq) | 0.724 | 1.042 | 0.016 | 172 |
| 100000 | b1_one_hop | median | 3 | duckdb (sql) | 0.123 | 0.126 | 0.000 | 177 |
| 100000 | b1_one_hop | median | 3 | duckdb (duckpgq) | 0.360 | 0.524 | 0.014 | 177 |
| 100000 | b1_one_hop | max | 1000 | duckdb (sql) | 0.093 | 0.097 | 0.000 | 177 |
| 100000 | b1_one_hop | max | 1000 | duckdb (duckpgq) | 0.346 | 0.465 | 0.017 | 177 |
| 100000 | b2_two_hop | median | 5 | duckdb (sql) | 0.291 | 0.304 | 0.003 | 177 |
| 100000 | b2_two_hop | median | 5 | duckdb (duckpgq) | 0.641 | 0.784 | 0.012 | 177 |
| 100000 | b2_two_hop | max | 7974 | duckdb (sql) | 0.379 | 0.536 | 0.023 | 177 |
| 100000 | b2_two_hop | max | 7974 | duckdb (duckpgq) | 0.941 | 1.032 | 0.016 | 177 |
| 100000 | b3_two_hop_all | all | 994072 | duckdb (sql) | 0.311 | 0.435 | 0.010 | 177 |
| 100000 | b3_two_hop_all | all | 994072 | duckdb (duckpgq) | 1.215 | 1.395 | 0.080 | 177 |
| 100000 | b4_two_hop_all_filtered | all | 244184 | duckdb (sql) | 0.546 | 0.622 | 0.018 | 177 |
| 100000 | b4_two_hop_all_filtered | all | 244184 | duckdb (duckpgq) | 1.165 | 1.396 | 0.055 | 177 |
| 100000 | b5_walk_1_3 | median | 21 | duckdb (sql) | 0.689 | 0.706 | 0.003 | 177 |
| 100000 | b5_walk_1_3 | median | 21 | duckdb (duckpgq), marked: reachability, one row per node reached | 5.247 | 5.645 | 0.245 | 177 |
| 100000 | b5_walk_1_3 | max | 82191 | duckdb (sql) | 1.776 | 2.029 | 0.083 | 177 |
| 100000 | b5_walk_1_3 | max | 9949 | duckdb (duckpgq), marked: reachability, one row per node reached | 5.422 | 5.812 | 0.133 | 177 |
| 100000 | b5_trail_1_3 | median | 21 | duckdb (sql) | 0.767 | 0.971 | 0.016 | 177 |
| 100000 | b5_trail_1_3 | max | 82190 | duckdb (sql) | 2.122 | 2.345 | 0.068 | 177 |
| 100000 | b8_two_hop_element_id | median | 5 | duckdb (sql) | 0.324 | 0.416 | 0.020 | 177 |
| 100000 | b8_two_hop_element_id | median | 5 | duckdb (duckpgq) | 0.663 | 1.004 | 0.051 | 177 |
| 100000 | b8_two_hop_element_id | max | 7974 | duckdb (sql) | 0.379 | 0.502 | 0.018 | 177 |
| 100000 | b8_two_hop_element_id | max | 7974 | duckdb (duckpgq) | 0.948 | 1.164 | 0.021 | 177 |
| 1000000 | b1_one_hop | median | 3 | duckdb (sql) | 0.502 | 0.601 | 0.004 | 248 |
| 1000000 | b1_one_hop | median | 3 | duckdb (duckpgq) | 0.757 | 0.856 | 0.012 | 248 |
| 1000000 | b1_one_hop | max | 1000 | duckdb (sql) | 0.094 | 0.097 | 0.000 | 248 |
| 1000000 | b1_one_hop | max | 1000 | duckdb (duckpgq) | 0.442 | 0.537 | 0.013 | 248 |
| 1000000 | b2_two_hop | median | 4 | duckdb (sql) | 1.407 | 1.449 | 0.011 | 248 |
| 1000000 | b2_two_hop | median | 4 | duckdb (duckpgq) | 1.958 | 2.229 | 0.059 | 248 |
| 1000000 | b2_two_hop | max | 11669 | duckdb (sql) | 1.363 | 1.518 | 0.051 | 248 |
| 1000000 | b2_two_hop | max | 11669 | duckdb (duckpgq) | 2.806 | 10.866 | 0.230 | 248 |
| 1000000 | b3_two_hop_all | all | 9966182 | duckdb (sql) | 2.323 | 2.551 | 0.034 | 248 |
| 1000000 | b3_two_hop_all | all | 9966182 | duckdb (duckpgq) | 8.588 | 8.894 | 0.115 | 248 |
| 1000000 | b4_two_hop_all_filtered | all | 2450559 | duckdb (sql) | 4.168 | 4.397 | 0.130 | 248 |
| 1000000 | b4_two_hop_all_filtered | all | 2450559 | duckdb (duckpgq) | 7.889 | 8.406 | 0.117 | 248 |
| 1000000 | b5_walk_1_3 | median | 55 | duckdb (sql) | 3.102 | 3.297 | 0.093 | 248 |
| 1000000 | b5_walk_1_3 | median | 55 | duckdb (duckpgq), marked: reachability, one row per node reached | 48.103 | 51.531 | 1.319 | 248 |
| 1000000 | b5_walk_1_3 | max | 129806 | duckdb (sql) | 4.634 | 4.791 | 0.091 | 248 |
| 1000000 | b5_walk_1_3 | max | 70674 | duckdb (duckpgq), marked: reachability, one row per node reached | 50.991 | 52.468 | 0.974 | 248 |
| 1000000 | b5_trail_1_3 | median | 55 | duckdb (sql) | 3.421 | 3.603 | 0.130 | 248 |
| 1000000 | b5_trail_1_3 | max | 129806 | duckdb (sql) | 5.418 | 5.774 | 0.164 | 248 |
| 1000000 | b8_two_hop_element_id | median | 4 | duckdb (sql) | 1.439 | 1.599 | 0.024 | 248 |
| 1000000 | b8_two_hop_element_id | median | 4 | duckdb (duckpgq) | 1.931 | 2.165 | 0.059 | 248 |
| 1000000 | b8_two_hop_element_id | max | 11669 | duckdb (sql) | 1.350 | 1.484 | 0.019 | 248 |
| 1000000 | b8_two_hop_element_id | max | 11669 | duckdb (duckpgq) | 2.581 | 3.037 | 0.122 | 248 |
| 10000 | b1_one_hop | median | 3 | neo4j (slotted) | 2.000 | 4.000 | 1.000 | 4853 |
| 10000 | b1_one_hop | max | 1000 | neo4j (slotted) | 2.000 | 4.000 | 0.000 | 4853 |
| 10000 | b2_two_hop | median | 26 | neo4j (slotted) | 1.000 | 2.000 | 0.000 | 4853 |
| 10000 | b2_two_hop | max | 7827 | neo4j (slotted) | 2.000 | 7.000 | 0.000 | 4853 |
| 10000 | b3_two_hop_all | all | 103231 | neo4j (slotted) | 9.000 | 17.000 | 1.000 | 4853 |
| 10000 | b4_two_hop_all_filtered | all | 25313 | neo4j (slotted) | 3.000 | 4.000 | 1.000 | 4853 |
| 10000 | b5_walk_1_3 | median | 156 | neo4j (slotted) | 1.000 | 1.000 | 0.000 | 4853 |
| 10000 | b5_walk_1_3 | max | 95095 | neo4j (slotted) | 8.000 | 10.000 | 1.000 | 4853 |
| 10000 | b5_trail_1_3 | median | 156 | neo4j (slotted) | 3.000 | 15.000 | 1.500 | 4853 |
| 10000 | b5_trail_1_3 | max | 95078 | neo4j (slotted) | 9.000 | 10.000 | 0.000 | 4853 |
| 10000 | b8_two_hop_element_id | median | 26 | neo4j (slotted) | 0.000 | 1.000 | 0.000 | 4853 |
| 10000 | b8_two_hop_element_id | max | 7827 | neo4j (slotted) | 1.000 | 1.000 | 0.000 | 4853 |
| 100000 | b1_one_hop | median | 3 | neo4j (slotted) | 2.000 | 5.000 | 1.000 | 4889 |
| 100000 | b1_one_hop | max | 1000 | neo4j (slotted) | 2.000 | 3.000 | 1.000 | 4889 |
| 100000 | b2_two_hop | median | 5 | neo4j (slotted) | 2.000 | 6.000 | 1.000 | 4889 |
| 100000 | b2_two_hop | max | 7974 | neo4j (slotted) | 2.000 | 2.000 | 0.000 | 4889 |
| 100000 | b3_two_hop_all | all | 994072 | neo4j (slotted) | 62.000 | 65.000 | 1.000 | 4889 |
| 100000 | b4_two_hop_all_filtered | all | 244184 | neo4j (slotted) | 18.000 | 23.000 | 0.000 | 4889 |
| 100000 | b5_walk_1_3 | median | 21 | neo4j (slotted) | 1.000 | 3.000 | 0.000 | 4889 |
| 100000 | b5_walk_1_3 | max | 82191 | neo4j (slotted) | 7.000 | 9.000 | 0.500 | 4889 |
| 100000 | b5_trail_1_3 | median | 21 | neo4j (slotted) | 0.000 | 1.000 | 0.000 | 4889 |
| 100000 | b5_trail_1_3 | max | 82190 | neo4j (slotted) | 7.000 | 7.000 | 0.000 | 4889 |
| 100000 | b8_two_hop_element_id | median | 5 | neo4j (slotted) | 0.000 | 2.000 | 0.000 | 4889 |
| 100000 | b8_two_hop_element_id | max | 7974 | neo4j (slotted) | 1.000 | 3.000 | 0.000 | 4889 |
| 1000000 | b1_one_hop | median | 3 | neo4j (slotted) | 2.000 | 4.000 | 1.000 | 4985 |
| 1000000 | b1_one_hop | max | 1000 | neo4j (slotted) | 1.000 | 3.000 | 0.000 | 4985 |
| 1000000 | b2_two_hop | median | 4 | neo4j (slotted) | 1.000 | 2.000 | 0.000 | 4985 |
| 1000000 | b2_two_hop | max | 11669 | neo4j (slotted) | 2.000 | 4.000 | 0.000 | 4985 |
| 1000000 | b3_two_hop_all | all | 9966182 | neo4j (slotted) | 701.500 | 806.000 | 11.000 | 4985 |
| 1000000 | b4_two_hop_all_filtered | all | 2450559 | neo4j (slotted) | 357.000 | 421.000 | 39.500 | 4985 |
| 1000000 | b5_walk_1_3 | median | 55 | neo4j (slotted) | 2.000 | 9.000 | 1.000 | 4985 |
| 1000000 | b5_walk_1_3 | max | 129806 | neo4j (slotted) | 19.000 | 48.000 | 3.000 | 4985 |
| 1000000 | b5_trail_1_3 | median | 55 | neo4j (slotted) | 2.000 | 6.000 | 1.000 | 4985 |
| 1000000 | b5_trail_1_3 | max | 129806 | neo4j (slotted) | 16.000 | 26.000 | 1.000 | 4985 |
| 1000000 | b8_two_hop_element_id | median | 4 | neo4j (slotted) | 1.000 | 1.000 | 0.000 | 4985 |
| 1000000 | b8_two_hop_element_id | max | 11669 | neo4j (slotted) | 1.000 | 2.000 | 0.000 | 4985 |


</details>

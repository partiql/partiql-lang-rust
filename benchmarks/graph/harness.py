#!/usr/bin/env python3
"""Runs the graph benchmark targets in PartiQL, DuckDB with DuckPGQ, and Neo4j.

Every engine reads the same generated graphs, checks each count against the pinned one
before it times anything, and runs on one core. See README.md for the setup.

    harness.py export   --work DIR                write the graphs and meta.json
    harness.py partiql  --work DIR                time partiql-eval
    harness.py duckdb   --work DIR --duckpgq EXT  time DuckDB, with DuckPGQ and as plain SQL
    harness.py neo4j    --work DIR                time Neo4j Community in a container
    harness.py report   --work DIR                print the tables of results
"""

import argparse
import json
import os
import platform
import secrets
import shutil
import statistics
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent
SCALES = [10_000, 100_000, 1_000_000]

# Pins. The DuckDB build is checked by build_duckpgq.sh.
DUCKDB_VERSION = "v2.0.1"
DUCKDB_COMMIT = "8d78114e90"
DUCKPGQ_COMMIT = "90a4426"
NEO4J_IMAGE = (
    "neo4j:2026.11.0-community@sha256:"
    "c105b85158dc45022ad53f976d59feb00502d128292f1b75fe61aaa13b4847a2"
)

RUNS = 20
WARMUP_SECS = 10


def scale_dir(work, edges):
    return Path(work) / f"graph-{edges}"


def meta(work, edges):
    return json.loads((scale_dir(work, edges) / "meta.json").read_text())


def pin(core):
    """The command prefix that pins a process to `core`. macOS has no CPU affinity, so there
    the engine runs unpinned; DuckDB still runs with threads=1 and PartiQL is single-threaded."""
    if shutil.which("taskset"):
        return ["taskset", "-c", str(core)]
    if not getattr(pin, "warned", False):
        print(f"warning: no taskset on {platform.system()}; processes are not pinned", file=sys.stderr)
        pin.warned = True
    return []


def run_pinned(cmd, core):
    """Runs `cmd` on `core`. Returns its stdout and its peak resident set in bytes."""
    proc = subprocess.Popen(pin(core) + cmd, stdout=subprocess.PIPE, text=True)
    out = proc.stdout.read()
    _, status, usage = os.wait4(proc.pid, 0)
    if os.waitstatus_to_exitcode(status) != 0:
        sys.exit(f"{' '.join(cmd)} failed")
    # ru_maxrss is in bytes on macOS and in KiB on Linux.
    rss = usage.ru_maxrss if platform.system() == "Darwin" else usage.ru_maxrss * 1024
    return out, rss


def warm_and_time(once, runs, warmup_secs):
    """Warms up for `warmup_secs`, or until 5 medians of 5 runs in a row move less than 2%,
    then returns `runs` timings of `once()` in nanoseconds."""
    began = time.monotonic()
    medians = []
    while time.monotonic() - began < warmup_secs:
        medians.append(statistics.median(once() for _ in range(5)))
        last = medians[-5:]
        if len(last) == 5 and (max(last) - min(last)) * 50 < min(last):
            break
    return [once() for _ in range(runs)]


def write_results(work, engine, rows):
    path = Path(work) / f"results-{engine}.jsonl"
    with path.open("w") as f:
        for row in rows:
            f.write(json.dumps(row) + "\n")
    print(f"wrote {path}")


def check(row, target):
    if row["count"] != target["expected"]:
        sys.exit(
            f"{row['engine']} {row.get('variant', '')} {target['query']} {target['start']} at "
            f"{row['edges']}: count {row['count']}, expected {target['expected']}"
        )


# PartiQL -------------------------------------------------------------------------------


def cargo_example(name):
    """Builds a release example and returns the path of its binary."""
    subprocess.run(
        ["cargo", "build", "--release", "-q", "-p", "partiql", "--example", name],
        cwd=REPO,
        check=True,
    )
    target = os.environ.get("CARGO_TARGET_DIR", REPO / "target")
    return str(Path(target) / "release" / "examples" / name)


def cmd_export(args):
    bench = cargo_example("graph_bench")
    for edges in args.scales:
        subprocess.run([bench, "export", str(edges), str(scale_dir(args.work, edges))], check=True)
        print(f"exported {edges} edges to {scale_dir(args.work, edges)}")


def cmd_partiql(args):
    bench = cargo_example("graph_bench")
    rows = []
    for edges in args.scales:
        for t in meta(args.work, edges)["targets"]:
            out, rss = run_pinned(
                [bench, "run", str(edges), t["query"], t["start"], str(args.runs), str(args.warmup)],
                args.core,
            )
            row = json.loads(out)
            row["variant"] = "eval"
            row["peak_rss"] = rss
            check(row, t)
            rows.append(row)
            print(summary(row))
    index = cargo_example("graph_index")
    out, _ = run_pinned([index, *map(str, args.scales)], args.core)
    for line in out.splitlines():
        row = json.loads(line)
        row.update(engine="partiql-eval", query="b9_index_build", variant="eval")
        rows.append(row)
    write_results(args.work, "partiql", rows)


# DuckDB --------------------------------------------------------------------------------

# A DuckPGQ query, or None where it has none. DuckPGQ has one label per table, so B4's node
# label is the `label` column. It has no TRAIL. Its `->{1,3}` returns one row per node it
# reaches, not one per walk, so B5 WALK is timed and marked, not compared as equal work.
PGQ = {
    "b1_one_hop": "(a:N WHERE a.id = {s})-[x:E]->(b:N)",
    "b2_two_hop": "(a:N WHERE a.id = {s})-[x:E]->(m:N)-[y:E]->(b:N)",
    "b3_two_hop_all": "(a:N)-[x:E]->(m:N)-[y:E]->(b:N)",
    "b4_two_hop_all_filtered": "(a:N)-[x:E]->(m:N WHERE m.label = 'A' AND m.w < 50)-[y:E]->(b:N)",
    "b5_walk_1_3": "(a:N WHERE a.id = {s})-[x:E]->{{1,3}}(b:N)",
    "b5_trail_1_3": None,
    # DuckPGQ has no seed lookup by element id; the start is the same property test as B2.
    "b8_two_hop_element_id": "(a:N WHERE a.id = {s})-[x:E]->(m:N)-[y:E]->(b:N)",
}

HOP2 = "edge_t x JOIN edge_t y ON x.dst = y.src"
HOP3 = HOP2 + " JOIN edge_t z ON y.dst = z.src"

# Rows timed but not compared as equal work, and why.
MARKED = {("duckpgq", "b5_walk_1_3"): "reachability, one row per node reached"}

# The plain SQL that DuckPGQ rewrites fixed-length patterns to. B5 TRAIL uses edge id
# inequalities, which are exact for {1,3}.
SQL = {
    "b1_one_hop": "SELECT count(*) FROM edge_t x WHERE x.src = {s}",
    "b2_two_hop": f"SELECT count(*) FROM {HOP2} WHERE x.src = {{s}}",
    "b3_two_hop_all": f"SELECT count(*) FROM {HOP2}",
    "b4_two_hop_all_filtered": f"SELECT count(*) FROM {HOP2} JOIN node_t m ON m.id = x.dst "
    "WHERE m.label = 'A' AND m.w < 50",
    "b5_walk_1_3": "SELECT (SELECT count(*) FROM edge_t x WHERE x.src = {s}) "
    f"+ (SELECT count(*) FROM {HOP2} WHERE x.src = {{s}}) "
    f"+ (SELECT count(*) FROM {HOP3} WHERE x.src = {{s}})",
    "b5_trail_1_3": "SELECT (SELECT count(*) FROM edge_t x WHERE x.src = {s}) "
    f"+ (SELECT count(*) FROM {HOP2} WHERE x.src = {{s}} AND y.id <> x.id) "
    f"+ (SELECT count(*) FROM {HOP3} WHERE x.src = {{s}} AND y.id <> x.id "
    "AND z.id <> x.id AND z.id <> y.id)",
    "b8_two_hop_element_id": f"SELECT count(*) FROM {HOP2} WHERE x.src = {{s}}",
}


def duckdb_queries(target):
    s = target["node"] if target["node"] is not None else 0
    out = {"sql": SQL[target["query"]].format(s=s)}
    pattern = PGQ[target["query"]]
    if pattern is not None:
        out["duckpgq"] = (
            f"FROM GRAPH_TABLE (g MATCH {pattern.format(s=s)} COLUMNS (b.id AS bid)) "
            "SELECT count(*)"
        )
    return out


def cmd_duckdb_worker(args):
    """Runs every target of one scale in this process, so its peak RSS is DuckDB's."""
    import duckdb

    if duckdb.__version__ != DUCKDB_VERSION.lstrip("v") or not duckdb.__git_revision__.startswith(
        DUCKDB_COMMIT
    ):
        sys.exit(f"duckdb {duckdb.__version__} {duckdb.__git_revision__} is not {DUCKDB_VERSION}")
    con = duckdb.connect(config={"allow_unsigned_extensions": "true", "threads": "1"})
    con.execute(f"LOAD '{args.duckpgq}'")
    # The SQL/PGQ grammar is per connection and off until named.
    con.execute("SET active_grammar_extensions = ['duckpgq']")
    d = scale_dir(args.work, args.edges)
    load = time.perf_counter_ns()
    con.execute(f"CREATE TABLE node_t AS FROM read_csv('{d / 'nodes.csv'}')")
    con.execute(f"CREATE TABLE edge_t AS FROM read_csv('{d / 'edges.csv'}')")
    con.execute(
        "CREATE PROPERTY GRAPH g VERTEX TABLES (node_t LABEL N) EDGE TABLES (edge_t "
        "SOURCE KEY (src) REFERENCES node_t (id) DESTINATION KEY (dst) REFERENCES node_t (id) "
        "LABEL E)"
    )
    load_ns = time.perf_counter_ns() - load
    for i, t in enumerate(meta(args.work, args.edges)["targets"]):
        for variant, text in duckdb_queries(t).items():
            name = f"q{i}_{variant}"
            con.execute(f"PREPARE {name} AS {text}")

            def once():
                begin = time.perf_counter_ns()
                con.execute(f"EXECUTE {name}").fetchall()
                return time.perf_counter_ns() - begin

            begin = time.perf_counter_ns()
            count = con.execute(f"EXECUTE {name}").fetchall()[0][0]
            cold = time.perf_counter_ns() - begin
            row = dict(
                engine="duckdb",
                variant=variant,
                edges=args.edges,
                query=t["query"],
                start=t["start"],
                count=count,
                load_ns=load_ns,
                cold_ns=cold,
            )
            marked = MARKED.get((variant, t["query"]))
            if marked:
                row["marked"] = marked
            else:
                check(row, t)
            row["samples_ns"] = warm_and_time(once, args.runs, args.warmup)
            print(json.dumps(row), flush=True)


def cmd_duckdb(args):
    rows = []
    for edges in args.scales:
        out, rss = run_pinned(
            [
                sys.executable,
                str(Path(__file__).resolve()),
                "duckdb-worker",
                "--work",
                str(args.work),
                "--edges",
                str(edges),
                "--duckpgq",
                args.duckpgq,
                "--runs",
                str(args.runs),
                "--warmup",
                str(args.warmup),
            ],
            args.core,
        )
        for line in out.splitlines():
            row = json.loads(line)
            row["peak_rss"] = rss
            rows.append(row)
            print(summary(row))
    write_results(args.work, "duckdb", rows)


# Neo4j ---------------------------------------------------------------------------------

CYPHER = {
    "b1_one_hop": "MATCH (a:N {{id: {s}}})-[:E]->(b) RETURN count(*) AS n",
    "b2_two_hop": "MATCH (a:N {{id: {s}}})-[:E]->(m)-[:E]->(b) RETURN count(*) AS n",
    "b3_two_hop_all": "MATCH (a)-[:E]->(m)-[:E]->(b) RETURN count(*) AS n",
    "b4_two_hop_all_filtered": "MATCH (a)-[:E]->(m:A)-[:E]->(b) WHERE m.w < 50 RETURN count(*) AS n",
    # Cypher matches under DIFFERENT RELATIONSHIPS by default, which is TRAIL here.
    "b5_walk_1_3": "MATCH REPEATABLE ELEMENTS (a:N {{id: {s}}})-[:E]->{{1,3}}(b) RETURN count(*) AS n",
    "b5_trail_1_3": "MATCH (a:N {{id: {s}}})-[:E]->{{1,3}}(b) RETURN count(*) AS n",
    # Neo4j finds the start through the range index on :N(id), as in B2.
    "b8_two_hop_element_id": "MATCH (a:N {{id: {s}}})-[:E]->(m)-[:E]->(b) RETURN count(*) AS n",
}


def container_cli():
    for cli in ("docker", "finch", "podman"):
        if shutil.which(cli):
            probe = subprocess.run([cli, "info"], capture_output=True)
            if probe.returncode == 0:
                return cli
    sys.exit("no running docker, finch or podman")


def neo4j_csv(work, edges):
    """Neo4j import files with the same rows: every node has labels N and A or B."""
    d = scale_dir(work, edges)
    imp = d / "neo4j-import"
    imp.mkdir(exist_ok=True)
    with (d / "nodes.csv").open() as src, (imp / "nodes.csv").open("w") as dst:
        next(src)
        dst.write("nid:ID,id:long,w:long,:LABEL\n")
        for line in src:
            i, label, w = line.rstrip("\n").split(",")
            dst.write(f"{i},{i},{w},N;{label}\n")
    with (d / "edges.csv").open() as src, (imp / "rels.csv").open("w") as dst:
        next(src)
        dst.write(":START_ID,:END_ID,:TYPE,w:long\n")
        for line in src:
            _, s, t, label, w = line.rstrip("\n").split(",")
            dst.write(f"{s},{t},{label},{w}\n")
    return imp


def cmd_neo4j(args):
    from neo4j import GraphDatabase

    cli = container_cli()
    rows = []
    for edges in args.scales:
        imp = neo4j_csv(args.work, edges)
        data = scale_dir(args.work, edges) / "neo4j-data"
        shutil.rmtree(data, ignore_errors=True)
        data.mkdir()
        mounts = ["-v", f"{imp}:/import", "-v", f"{data}:/data"]
        begin = time.perf_counter_ns()
        subprocess.run(
            [cli, "run", "--rm", *mounts, args.image, "neo4j-admin", "database", "import", "full",
             "--nodes=/import/nodes.csv", "--relationships=/import/rels.csv",
             "--overwrite-destination", "neo4j"],
            check=True,
            capture_output=True,
        )
        import_ns = time.perf_counter_ns() - begin
        password = secrets.token_hex(16)
        name = f"plr-graph-bench-{edges}"
        subprocess.run([cli, "rm", "-f", name], capture_output=True)
        # One core for the server, its JIT and its GC. Bolt is published on loopback only,
        # and the server keeps password authentication with a random password.
        subprocess.run(
            [cli, "run", "-d", "--name", name, f"--cpuset-cpus={args.core}",
             "-p", f"127.0.0.1:{args.port}:7687", *mounts,
             "-e", f"NEO4J_AUTH=neo4j/{password}",
             "-e", f"NEO4J_server_memory_heap_initial__size={args.heap}",
             "-e", f"NEO4J_server_memory_heap_max__size={args.heap}",
             "-e", f"NEO4J_server_memory_pagecache_size={args.pagecache}",
             args.image],
            check=True,
            capture_output=True,
        )
        try:
            driver = GraphDatabase.driver(f"bolt://127.0.0.1:{args.port}", auth=("neo4j", password))
            deadline = time.monotonic() + 180
            while True:
                try:
                    driver.verify_connectivity()
                    break
                except Exception:
                    if time.monotonic() > deadline:
                        raise
                    time.sleep(1)
            with driver.session() as session:
                session.run("CREATE RANGE INDEX n_id IF NOT EXISTS FOR (n:N) ON (n.id)").consume()
                session.run("CALL db.awaitIndexes(300)").consume()
                for t in meta(args.work, edges)["targets"]:
                    s = t["node"] if t["node"] is not None else 0
                    text = "CYPHER 25 runtime=slotted " + CYPHER[t["query"]].format(s=s)
                    wall = []

                    def once():
                        begin = time.perf_counter_ns()
                        result = session.run(text)
                        result.single()
                        summary_ = result.consume()
                        wall.append(time.perf_counter_ns() - begin)
                        # Server time, in whole milliseconds.
                        return (summary_.result_available_after + summary_.result_consumed_after) * 1_000_000

                    begin = time.perf_counter_ns()
                    count = session.run(text).single()["n"]
                    cold = time.perf_counter_ns() - begin
                    row = dict(engine="neo4j", variant="slotted", edges=edges, query=t["query"],
                               start=t["start"], count=count, load_ns=import_ns, cold_ns=cold)
                    check(row, t)
                    row["samples_ns"] = warm_and_time(once, args.runs, args.warmup)
                    row["wall_samples_ns"] = wall[-args.runs:]
                    rows.append(row)
            driver.close()
            peak = subprocess.run(
                [cli, "exec", name, "cat", "/sys/fs/cgroup/memory.peak"], capture_output=True, text=True
            )
            for row in rows:
                if row["edges"] == edges and peak.returncode == 0:
                    row["peak_rss"] = int(peak.stdout.strip())
            for row in rows:
                if row["edges"] == edges:
                    print(summary(row))
        finally:
            subprocess.run([cli, "rm", "-f", name], capture_output=True)
    write_results(args.work, "neo4j", rows)


# Report --------------------------------------------------------------------------------


def stats(samples):
    s = sorted(samples)
    median = statistics.median(s)
    p95 = s[min(len(s) - 1, -(-95 * len(s) // 100) - 1)]
    mad = statistics.median(abs(x - median) for x in s)
    return median, p95, mad


def ms(ns):
    return f"{ns / 1e6:.3f}"


def summary(row):
    if "samples_ns" not in row:
        return json.dumps(row)
    median, p95, mad = stats(row["samples_ns"])
    return (
        f"{row['engine']:12} {row.get('variant', ''):8} {row['edges']:>8} {row['query']:24} "
        f"{row['start']:6} n={row['count']:<9} median={ms(median)} ms p95={ms(p95)} mad={ms(mad)}"
    )


def cmd_report(args):
    rows = []
    for engine in ("partiql", "duckdb", "neo4j"):
        path = Path(args.work) / f"results-{engine}.jsonl"
        if path.exists():
            rows += [json.loads(line) for line in path.read_text().splitlines()]
    # Medians side by side. A marked row is in brackets.
    # Neo4j's server times are whole milliseconds, so its client wall time is a column too.
    columns = [
        ("partiql-eval", "eval"),
        ("duckdb", "sql"),
        ("duckdb", "duckpgq"),
        ("neo4j", "slotted"),
        ("neo4j", "wall"),
    ]
    cells = {}
    for row in rows:
        if "samples_ns" in row:
            text = ms(stats(row["samples_ns"])[0])
            cells[(row["edges"], row["query"], row["start"], row["engine"], row["variant"])] = (
                f"[{text}]" if "marked" in row else text
            )
        if "wall_samples_ns" in row:
            cells[(row["edges"], row["query"], row["start"], row["engine"], "wall")] = ms(
                stats(row["wall_samples_ns"])[0]
            )
    print("| Edges | Query | Start | " + " | ".join(f"{e} ({v})" for e, v in columns) + " |")
    print("|---|---|---|" + "---|" * len(columns))
    seen = []
    for row in rows:
        if "samples_ns" in row and (row["edges"], row["query"], row["start"]) not in seen:
            seen.append((row["edges"], row["query"], row["start"]))
    for edges, query, start in sorted(seen, key=lambda k: (k[0], k[1])):
        values = [cells.get((edges, query, start, e, v), "") for e, v in columns]
        print(f"| {edges} | {query} | {start} | " + " | ".join(values) + " |")
    print()
    print("| Edges | Query | Start | Count | Engine | Median ms | p95 ms | MAD ms | Peak RSS MiB |")
    print("|---|---|---|---|---|---|---|---|---|")
    for row in rows:
        if "samples_ns" not in row:
            continue
        median, p95, mad = stats(row["samples_ns"])
        engine = f"{row['engine']} ({row['variant']})"
        if "marked" in row:
            engine += ", marked: " + row["marked"]
        rss = f"{row['peak_rss'] / 2**20:.0f}" if "peak_rss" in row else ""
        print(
            f"| {row['edges']} | {row['query']} | {row['start']} | {row['count']} | {engine} | "
            f"{ms(median)} | {ms(p95)} | {ms(mad)} | {rss} |"
        )
    print()
    print("| Edges | Index build median ms | Bytes per adjacency entry |")
    print("|---|---|---|")
    for row in rows:
        if row.get("query") == "b9_index_build":
            print(f"| {row['edges']} | {row['build_ms_median']:.1f} | {row['bytes_per_entry']:.1f} |")


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="cmd", required=True)

    def common(sp):
        sp.add_argument("--work", required=True, type=Path, help="directory for graphs and results")
        sp.add_argument("--scales", type=int, nargs="+", default=SCALES, choices=SCALES)
        sp.add_argument("--core", type=int, default=2, help="the core every engine is pinned to")
        sp.add_argument("--runs", type=int, default=RUNS)
        sp.add_argument("--warmup", type=int, default=WARMUP_SECS, help="warm-up seconds")
        return sp

    common(sub.add_parser("export"))
    common(sub.add_parser("partiql"))
    d = common(sub.add_parser("duckdb"))
    d.add_argument("--duckpgq", required=True, help="path of duckpgq.duckdb_extension")
    w = common(sub.add_parser("duckdb-worker"))
    w.add_argument("--edges", type=int, required=True)
    w.add_argument("--duckpgq", required=True)
    n = common(sub.add_parser("neo4j"))
    n.add_argument("--image", default=NEO4J_IMAGE)
    n.add_argument("--port", type=int, default=17687)
    n.add_argument("--heap", default="4g")
    n.add_argument("--pagecache", default="2g")
    common(sub.add_parser("report"))
    args = p.parse_args()
    {
        "export": cmd_export,
        "partiql": cmd_partiql,
        "duckdb": cmd_duckdb,
        "duckdb-worker": cmd_duckdb_worker,
        "neo4j": cmd_neo4j,
        "report": cmd_report,
    }[args.cmd](args)


if __name__ == "__main__":
    main()

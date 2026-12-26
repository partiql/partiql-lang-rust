//! Reachability: a path pattern read only through its endpoints, under `SELECT DISTINCT`, a `GROUP BY`
//! whose aggregates ignore duplicates, or `EXISTS`, runs as a reachability search. This test
//! compares it with plain enumeration plus the query's own duplicate removal, which the search
//! switch of `partiql_graph::testing` forces, on random graphs with cycles, self-loops and
//! parallel edges, in both modes and at several budgets.

use partiql_catalog::catalog::PartiqlCatalog;
use partiql_eval::plan::EvaluationMode;
use partiql_value::{tuple, EdgeDirection, Graph, GraphBuilder, Value};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use crate::common::{compile, lower, parse, CountingContext};
use partiql_graph::testing::{set_search_path, SearchPath};

mod common;
mod vm_runner;

/// A random graph of up to 6 nodes. Even nodes have a property `w`, odd ones do not, so that a
/// read of `w` is MISSING in permissive mode and an error in strict mode.
fn random_graph(rng: &mut StdRng, most_edges: usize) -> (Value, String) {
    let nodes = rng.random_range(1..=6);
    let count = rng.random_range(0..=most_edges);
    let none = Vec::<String>::new;
    let mut g = GraphBuilder::new();
    for n in 0..nodes {
        let payload = if n % 2 == 0 {
            tuple![("id", format!("n{n}")), ("w", n as i64)]
        } else {
            tuple![("id", format!("n{n}"))]
        };
        g = g.node(format!("n{n}"), none(), Some(Value::from(payload)));
    }
    let mut shape = vec![];
    for i in 0..count {
        let from = rng.random_range(0..nodes);
        // A self-loop or a parallel edge now and then.
        let to = match rng.random_range(0..4) {
            0 => from,
            1 if !shape.is_empty() => {
                let (f, t, _): (usize, usize, bool) = shape[rng.random_range(0..shape.len())];
                g = g.edge(
                    format!("e{i}"),
                    format!("n{f}"),
                    format!("n{t}"),
                    none(),
                    Some(Value::from(tuple![("id", format!("e{i}"))])),
                    EdgeDirection::Directed,
                );
                shape.push((f, t, true));
                continue;
            }
            _ => rng.random_range(0..nodes),
        };
        let directed = rng.random_bool(0.7);
        g = g.edge(
            format!("e{i}"),
            format!("n{from}"),
            format!("n{to}"),
            none(),
            Some(Value::from(tuple![("id", format!("e{i}"))])),
            if directed {
                EdgeDirection::Directed
            } else {
                EdgeDirection::Undirected
            },
        );
        shape.push((from, to, directed));
    }
    (
        Value::from(Graph::from(g.build().expect("graph"))),
        format!("{nodes} nodes, edges {shape:?}"),
    )
}

/// What a query gives: its rows sorted as text, or its distinct errors, sorted.
type Outcome = Result<Vec<String>, Vec<String>>;

/// Runs `query` on `path` with a budget of `budget`; gives the outcome and the work it used.
fn run(
    graph: &Value,
    query: &str,
    strict: bool,
    path: SearchPath,
    budget: usize,
) -> (Outcome, usize) {
    let _guard = set_search_path(path);
    let mode = if strict {
        EvaluationMode::Strict
    } else {
        EvaluationMode::Permissive
    };
    let parsed = parse(query).expect("parse");
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let lowered = lower(&catalog, &parsed).expect("lower");
    let plan = compile(mode, &catalog, lowered).expect("compile");
    let ctx = CountingContext::new(tuple![("g", graph.clone())].into(), budget);
    let outcome = match plan.execute(&ctx) {
        Ok(result) => {
            let mut rows: Vec<String> = match result.result {
                Value::Bag(bag) => bag.into_iter().map(|v| v.to_string()).collect(),
                other => vec![other.to_string()],
            };
            rows.sort();
            Ok(rows)
        }
        Err(e) => {
            let mut errors: Vec<String> = e.errors.iter().map(|e| format!("{e:?}")).collect();
            errors.sort();
            errors.dedup();
            Err(errors)
        }
    };
    // The VM runs the same rewrite and search, with the same rows and work
    let vm = vm_runner::run_vm(graph, strict, budget, query);
    match (&outcome, vm.result) {
        (Ok(rows), Ok(value)) => {
            let mut vm_rows: Vec<String> = match value {
                Value::Bag(bag) => bag.into_iter().map(|v| v.to_string()).collect(),
                other => vec![other.to_string()],
            };
            vm_rows.sort();
            assert_eq!(rows, &vm_rows, "the VM's rows for `{query}`");
            assert_eq!(ctx.used(), vm.used, "the VM's work for `{query}`");
        }
        (Err(_), Err(_)) => {}
        // The VM's path step on a FROM binding gives MISSING with no error in strict mode, a
        // gap of the VM that is not about graphs (see `graph.rs`)
        (Err(e), Ok(_)) if strict && e.iter().any(|e| e.contains("found no value")) => {}
        (eval, vm) => panic!("`{query}`: eval {eval:?}, VM {vm:?}"),
    }
    (outcome, ctx.used())
}

const LARGE: usize = 50_000_000;

/// Fills `{M}` and `{Q}` in `template`, and `{D}` with an edge pattern of that direction.
fn fill(template: &str, mode: &str, quant: &str, direction: &str) -> String {
    let edge = match direction {
        "->" => "-[]->",
        "<-" => "<-[]-",
        "-" => "-[]-",
        _ => "~[]~",
    };
    template
        .replace("{M}", mode)
        .replace("{Q}", quant)
        .replace("{D}", edge)
}

/// Shapes the rewrite applies to. `{D}{Q}` is the quantified edge.
const REWRITTEN: [&str; 9] = [
    "SELECT DISTINCT r.b FROM GRAPH_TABLE (g MATCH {M} (a WHERE a.id = 'n0') {D}{Q} (b) COLUMNS (b.id AS b)) AS r",
    "SELECT COUNT(DISTINCT r.b) AS c FROM GRAPH_TABLE (g MATCH {M} (a) {D}{Q} (b) COLUMNS (b.id AS b)) AS r",
    "SELECT x, y FROM GRAPH_TABLE (g MATCH {M} (a) {D}{Q} (b) COLUMNS (a.id AS a, b.w AS b)) AS r GROUP BY r.a AS x, r.b AS y",
    "EXISTS (SELECT VALUE r FROM GRAPH_TABLE (g MATCH {M} (a WHERE a.id = 'n1') {D}{Q} (b) COLUMNS (b.id AS b)) AS r WHERE r.b = 'n2')",
    "SELECT DISTINCT m.b.id AS b, m.a.w AS w FROM (g MATCH {M} (a) {D}{Q} (b)) AS m",
    "SELECT MAX(r.b) AS hi, MIN(r.b) AS lo, COUNT(DISTINCT r.a) AS n FROM GRAPH_TABLE (g MATCH {M} (a) {D}{Q} (b) COLUMNS (a.id AS a, ELEMENT_ID(b) AS b)) AS r",
    "SELECT DISTINCT r.b FROM GRAPH_TABLE (g MATCH {M} (a WHERE a.id = 'n0') -[]-> (t) ({D} () -[]->){Q} (b) COLUMNS (b.w AS b)) AS r",
    "SELECT VALUE COUNT(DISTINCT [r.a, r.b]) FROM GRAPH_TABLE (g MATCH {M} (a) {D}{Q} (b) WHERE true COLUMNS (a.id AS a, b.id AS b)) AS r",
    "EXISTS (SELECT 1 FROM GRAPH_TABLE (g MATCH {M} (a) {D}{Q} (b) COLUMNS (b.w AS w)) AS r WHERE r.w > 2)",
];

/// Shapes the rewrite must leave alone: each reads more than the endpoints, or keeps
/// duplicates, order or counts.
const KEPT: [&str; 11] = [
    "SELECT COUNT(*) AS n, COUNT(DISTINCT r.b) AS c FROM GRAPH_TABLE (g MATCH {M} (a) {D}{Q} (b) COLUMNS (b.id AS b)) AS r",
    "SELECT DISTINCT r.n FROM GRAPH_TABLE (g MATCH p = {M} (a) {D}{Q} (b) COLUMNS (PATH_LENGTH(p) AS n)) AS r",
    "SELECT DISTINCT r.t FROM GRAPH_TABLE (g MATCH {M} (a) -[]-> (t) ({D} () -[]->){Q} (b) COLUMNS (t.id AS t)) AS r",
    "SELECT DISTINCT r.b FROM GRAPH_TABLE (g MATCH {M} (a) -[]-> (t WHERE t.id <> 'n3') ({D} () -[]->){Q} (b) COLUMNS (b.id AS b)) AS r",
    "SELECT DISTINCT r.b FROM GRAPH_TABLE (g MATCH {M} (a) {D}{Q} (b WHERE b.id <> 'n1') COLUMNS (b.id AS b)) AS r",
    "SELECT DISTINCT r.b FROM GRAPH_TABLE (g MATCH {M} (a) {D}{Q} (b) COLUMNS (b.id AS b)) AS r LIMIT 2",
    "SELECT DISTINCT r.b FROM GRAPH_TABLE (g MATCH {M} (a) {D}{Q} (b) COLUMNS (b.id AS b)) AS r ORDER BY r.b",
    "SELECT DISTINCT m.b.id AS b FROM (g MATCH {M} (a) -[]-> (t) ({D} () -[]->){Q} (b)) AS m",
    "SELECT r.b AS b, COUNT(*) AS n FROM GRAPH_TABLE (g MATCH {M} (a) {D}{Q} (b) COLUMNS (b.id AS b)) AS r GROUP BY r.b",
    "SELECT VALUE r.b FROM GRAPH_TABLE (g MATCH {M} (a) {D}{Q} (b) COLUMNS (b.id AS b)) AS r",
    "SELECT DISTINCT r.b FROM GRAPH_TABLE (g MATCH {M} (a) {D}{Q} (b) WHERE a.id = 'n0' COLUMNS (b.id AS b)) AS r",
];

/// A random mode, quantifier and direction. WALK takes only a bounded quantifier.
fn random_pattern(rng: &mut StdRng) -> (&'static str, &'static str, &'static str) {
    let mode = ["WALK", "WALK", "TRAIL", "ACYCLIC", "SIMPLE"][rng.random_range(0..5)];
    let quants: &[&str] = if mode == "WALK" {
        &["{1,3}", "{0,2}", "{2,4}", "{1,1}"]
    } else {
        &["+", "*", "{1,3}", "{2,}", "{0,2}"]
    };
    let quant = quants[rng.random_range(0..quants.len())];
    let direction = ["->", "->", "-", "<-", "~"][rng.random_range(0..5)];
    (mode, quant, direction)
}

#[test]
fn reachability_equals_enumeration() {
    let mut rng = StdRng::seed_from_u64(0x0011_4EAC);
    let mut cheaper = 0;
    let mut checked = 0;
    for i in 0..400 {
        let (mode, quant, direction) = random_pattern(&mut rng);
        let (graph, shape) = random_graph(&mut rng, if mode == "WALK" { 10 } else { 7 });
        let query = fill(REWRITTEN[i % REWRITTEN.len()], mode, quant, direction);
        for strict in [false, true] {
            let (reference, enumerated) = run(&graph, &query, strict, SearchPath::General, LARGE);
            let (outcome, used) = run(&graph, &query, strict, SearchPath::Auto, LARGE);
            let case = format!("{shape}, strict {strict}: `{query}`");
            assert_eq!(outcome, reference, "{case}");
            if used < enumerated {
                cheaper += 1;
            }
            if outcome.is_err() {
                continue;
            }
            // The budget: a query fits exactly the work it used, and every run is the same.
            for budget in [0, used / 2, used.saturating_sub(1), used, used + 1] {
                let first = run(&graph, &query, strict, SearchPath::Auto, budget);
                let again = run(&graph, &query, strict, SearchPath::Auto, budget);
                assert_eq!(first, again, "budget {budget}, {case}");
                if budget >= used {
                    assert_eq!(first, (reference.clone(), used), "budget {budget}, {case}");
                } else {
                    assert!(first.0.is_err(), "budget {budget} of {used}, {case}");
                }
            }
            checked += 1;
        }
    }
    assert!(checked > 500, "{checked} cases checked");
    // Graphs with cycles have many more paths than pairs of endpoints.
    assert!(cheaper > 100, "{cheaper} cases did less work");
}

/// The rows of `query` in the order one engine gives them, or `None` for an error, and its work.
fn in_order(graph: &Value, query: &str, vm: bool, budget: usize) -> (Option<String>, usize) {
    if vm {
        let run = vm_runner::run_vm(graph, true, budget, query);
        return (run.result.ok().map(|v| v.to_string()), run.used);
    }
    let parsed = parse(query).expect("parse");
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let lowered = lower(&catalog, &parsed).expect("lower");
    let plan = compile(EvaluationMode::Strict, &catalog, lowered).expect("compile");
    let ctx = CountingContext::new(tuple![("g", graph.clone())].into(), budget);
    let result = plan.execute(&ctx).ok().map(|r| r.result.to_string());
    (result, ctx.used())
}

/// Checks `pattern`, read only through its ends, against `ANY` with the length of each path, which
/// keeps the same pairs of ends and builds each path: the same rows in the same order, for no more
/// work, on both engines. Whatever fits a budget with `ANY` fits it here. Gives whether the work was
/// less.
fn check_ends(graph: &Value, pattern: &str, case: &str) -> bool {
    let rest = format!("{pattern} COLUMNS (a.id AS a, b.id AS b");
    let ends = format!("SELECT DISTINCT r.a, r.b FROM GRAPH_TABLE (g MATCH {rest})) AS r");
    let paths = format!(
        "SELECT r.a, r.b FROM GRAPH_TABLE (g MATCH p = ANY {rest}, PATH_LENGTH(p) AS n)) AS r"
    );
    less_work(graph, &ends, &paths, case)
}

/// Whether `ends` did less work than `paths`, which gives the same rows in the same order, and never
/// did more, on both engines and at several budgets.
fn less_work(graph: &Value, ends: &str, paths: &str, case: &str) -> bool {
    let mut less = false;
    for vm in [false, true] {
        let case = format!("{case}: `{ends}`, VM: {vm}");
        let (expected, most) = in_order(graph, paths, vm, LARGE);
        let (rows, used) = in_order(graph, ends, vm, LARGE);
        assert_eq!(rows, expected, "{case}");
        assert!(used <= most, "{case}: {used} units, {most} for whole paths");
        less = used < most;
        for budget in [used / 2, used.saturating_sub(1), used, most] {
            let (rows, _) = in_order(graph, ends, vm, budget);
            let fits = budget >= used;
            assert_eq!(rows, expected.clone().filter(|_| fits), "{case}: {budget}");
        }
    }
    less
}

#[test]
fn the_ends_come_in_the_order_of_whole_paths() {
    let mut rng = StdRng::seed_from_u64(0x0011_0E4D);
    let mut cheaper = 0;
    for i in 0..200 {
        let (graph, shape) = random_graph(&mut rng, 10);
        let pattern = [
            "TRAIL (a) -[]->+ (b)",
            "TRAIL (a) -[]->* (b)",
            "TRAIL (a WHERE a.id = 'n1') <-[]-* (b)",
            "ACYCLIC (a) -[]->+ (b)",
            "SIMPLE (a) -[]->+ (b)",
            "WALK (a) -[]-> (t) (-[]-> () -[]->){0,3} (b)",
        ][i % 6];
        cheaper += usize::from(check_ends(&graph, pattern, &shape));
    }
    assert!(cheaper > 100, "{cheaper} cases did less work");
}

/// A selective path pattern read only through its ends builds no path. The reference also reads the
/// length of each path.
#[test]
fn a_selective_pattern_read_by_its_ends_builds_no_path() {
    let mut rng = StdRng::seed_from_u64(0x0011_5E1E);
    let mut cheaper = 0;
    for i in 0..390 {
        let (graph, shape) = random_graph(&mut rng, 10);
        // `{P}` is the path variable of the reference.
        let pattern = [
            "{P}ANY (a) -[]->+ (b)",
            "{P}ANY SHORTEST (a) -[]->* (b)",
            "{P}ANY (a WHERE a.id = 'n1') (<-[e]- (m) -[]-> (n))+ (b)",
            "{P}ANY ACYCLIC (a) -[]->+ (b)",
            // Each element of the path is tested, `w` with an error in strict mode.
            "{P}ANY (a) (-[]-> (m WHERE m.id <> 'n2') -[]-> ())* (b WHERE b.id <> 'n0')",
            "{P}ANY (a) (-[]-> (m WHERE m.w < 4))+ (b)",
            "{P}ANY (a) -[]->+ (b), (b) -[]-> (c)",
            "(c) -[]-> (a), {P}ANY (a) -[]->+ (b), ANY (b) -[]->* (c)",
            "{P}ANY (a) -[]->+ (b) WHERE a.id < b.id",
            // Several paths can have the same ends, and each gives a row.
            "{P}ALL SHORTEST (a) -[]->+ (b)",
            "{P}ALL SHORTEST (a WHERE a.id = 'n1') -[]-> () -[]-> (b)",
            "{P}SHORTEST 2 (a) -[]->{1,3} (b)",
            "{P}SHORTEST 2 GROUPS (a) -[]->{1,3} (b)",
        ][i % 13];
        let query = |path: &str, more: &str| {
            let pattern = pattern.replace("{P}", path);
            format!(
                "SELECT r.a, r.b FROM GRAPH_TABLE (g MATCH {pattern} \
                 COLUMNS (a.id AS a, b.id AS b{more})) AS r"
            )
        };
        let (ends, paths) = (query("", ""), query("p = ", ", PATH_LENGTH(p) AS n"));
        cheaper += usize::from(less_work(&graph, &ends, &paths, &shape));
        // The errors too, in both modes, and against the search that has no such rule.
        for strict in [false, true] {
            let (expected, _) = run(&graph, &paths, strict, SearchPath::Auto, LARGE);
            for path in [SearchPath::Auto, SearchPath::General] {
                let (outcome, _) = run(&graph, &ends, strict, path, LARGE);
                assert_eq!(outcome, expected, "{shape}, strict {strict}: `{ends}`");
            }
        }
    }
    assert!(cheaper > 120, "{cheaper} cases did less work");
}

/// Every selector with every path mode gives a pair of ends once for each path it selects, however
/// few of the paths' variables are read. The references read the length of each path, on the usual
/// search and on the general one, which has no rule for the ends.
#[test]
fn every_selector_and_mode_keeps_the_number_of_paths() {
    let selectors = [
        "{M}",
        "ANY {M}",
        "ANY 2 {M}",
        "ANY SHORTEST {M}",
        "ALL SHORTEST {M}",
        "SHORTEST 2 {M}",
        "SHORTEST 2 {M} GROUPS",
    ];
    let patterns = [
        "(a) {D}{Q} (b)",
        "(a WHERE a.id = 'n0') {D}{Q} (b)",
        "(a) (-[]-> () {D}){Q} (b)",
        "(a) {D} (m) {D}{Q} (b)",
        "(b) {D}{Q} (a) {D} (b)",
        "(a) {D}{Q} (b) {D}{0,1} (b)",
        // One vertex at both ends
        "(a) {D}{Q} (a)",
    ];
    let mut rng = StdRng::seed_from_u64(0x0011_5E20);
    let (mut repeated, mut checked) = (0, 0);
    for selector in selectors {
        for mode in ["WALK", "TRAIL", "ACYCLIC", "SIMPLE"] {
            for quant in ["*", "+", "{0,1}", "{0,2}", "{1,3}", "{2,}"] {
                // A WALK with no selector needs an upper bound.
                let open = matches!(quant, "*" | "+" | "{2,}");
                if selector == "{M}" && mode == "WALK" && open {
                    continue;
                }
                for pattern in patterns {
                    let (graph, shape) = random_graph(&mut rng, 7);
                    let direction = ["->", "<-", "-", "~"][rng.random_range(0..4)];
                    let edges = ["", "DIFFERENT EDGES"][usize::from(rng.random_bool(0.2))];
                    let pattern = fill(pattern, "", quant, direction);
                    let prefix = selector.replace("{M}", mode);
                    let end = if pattern.contains("(b)") { "b" } else { "a" };
                    let query = |select: &str, path: &str, more: &str| {
                        format!(
                            "SELECT {select} FROM GRAPH_TABLE (g MATCH {edges} {path}{prefix} \
                             {pattern} COLUMNS (a.id AS a, {end}.id AS b{more})) AS r"
                        )
                    };
                    let whole = |select| query(select, "p = ", ", PATH_LENGTH(p) AS n");
                    for select in [
                        "VALUE [r.a, r.b]",
                        "COUNT(*) AS n, COUNT(DISTINCT r.b) AS d",
                        "COUNT(DISTINCT r.b) AS d",
                        "r.b AS b, COUNT(*) AS n, COUNT(DISTINCT r.a) AS d",
                    ] {
                        let group = if select.starts_with("r.b") {
                            " GROUP BY r.b"
                        } else {
                            ""
                        };
                        let ends = query(select, "", "") + group;
                        let paths = whole(select) + group;
                        let (expected, most) = run(&graph, &paths, false, SearchPath::Auto, LARGE);
                        for (text, path) in [
                            (&paths, SearchPath::General),
                            (&ends, SearchPath::General),
                            (&ends, SearchPath::Auto),
                        ] {
                            let (outcome, used) = run(&graph, text, false, path, LARGE);
                            assert_eq!(outcome, expected, "{shape}: `{text}`");
                            // With no selector, `DISTINCT` runs a search instead of an enumeration, which
                            // another test compares.
                            let more = path == SearchPath::Auto && selector != "{M}" && used > most;
                            assert!(!more, "`{text}`: {used}, {most}");
                        }
                        checked += 1;
                        if let ("VALUE [r.a, r.b]", Ok(mut rows)) = (select, expected) {
                            let count = rows.len();
                            rows.dedup();
                            repeated += usize::from(rows.len() < count);
                        }
                    }
                }
            }
        }
    }
    // In many cases several paths have the same ends.
    assert!(checked > 4000 && repeated > 200, "{checked}, {repeated}");
}

/// Whole paths stay when anything reads what is between the ends. The reference also reads the length
/// of each path.
#[test]
fn a_selective_pattern_read_between_its_ends_keeps_its_paths() {
    let mut rng = StdRng::seed_from_u64(0x0011_5E1F);
    for i in 0..160 {
        let (graph, shape) = random_graph(&mut rng, 10);
        let (pattern, column) = [
            ("ANY (a) -[]-> (t) -[]->+ (b)", "t.id"),
            ("ANY (a) (-[]-> (m))+ (b)", "COUNT(m.w)"),
            ("ANY (a) (-[]-> (m))+ (b)", "MAX(m.id)"),
            ("ANY (a) -[]-> (t) -[]->+ (b) WHERE t.id <> 'n1'", "a.id"),
            (
                "ANY (a) -[]-> (t) -[]->+ (b), ((b) -[]-> (c) WHERE c.id <> t.id)",
                "c.id",
            ),
        ][i % 5];
        let table = |pattern: &str, more: &str| {
            format!(
                "SELECT r.a, r.k, r.b FROM GRAPH_TABLE (g MATCH {pattern} \
                 COLUMNS (a.id AS a, {column} AS k, b.id AS b{more})) AS r"
            )
        };
        let mut query = table(pattern, "");
        let whole = table(&format!("p = {pattern}"), ", PATH_LENGTH(p) AS n");
        for form in ["GRAPH_TABLE", "MATCH"] {
            if form == "MATCH" {
                if column != "t.id" {
                    continue;
                }
                query = format!(
                    "SELECT m.a.id AS a, m.t.id AS k, m.b.id AS b FROM (g MATCH {pattern}) AS m"
                );
            }
            let (expected, _) = run(&graph, &whole, false, SearchPath::Auto, LARGE);
            let (outcome, _) = run(&graph, &query, false, SearchPath::Auto, LARGE);
            assert_eq!(outcome, expected, "{shape}: `{query}`");
        }
    }
}

#[test]
fn many_sources_and_few_ends_come_in_the_order_of_whole_paths() {
    // More sources than one narrow batch holds, on a ring with chords. Each search may stop when
    // it has found every node with the label.
    const NODES: usize = 90;
    let mut g = GraphBuilder::new();
    for n in 0..NODES {
        let labels = if n % 40 == 7 { vec!["T"] } else { vec!["N"] };
        let payload = Value::from(tuple![("id", format!("n{n}"))]);
        g = g.node(format!("n{n}"), labels, Some(payload));
    }
    for (i, (from, step)) in (0..NODES).flat_map(|n| [(n, 1), (n, 11)]).enumerate() {
        let (from, to) = (format!("n{from}"), format!("n{}", (from + step) % NODES));
        let labels = Vec::<&str>::new();
        g = g.edge(
            format!("e{i}"),
            from,
            to,
            labels,
            None,
            EdgeDirection::Directed,
        );
    }
    let graph = Value::from(Graph::from(g.build().expect("graph")));
    for pattern in [
        "TRAIL (a) -[]->+ (b)",
        "TRAIL (a) -[]->* (b:T)",
        "TRAIL (a:T) -[]->+ (b:T)",
        "WALK (a) -[]->{1,4} (b:T)",
    ] {
        assert!(check_ends(&graph, pattern, "a ring"), "`{pattern}`");
    }
}

#[test]
fn other_shapes_are_enumerated() {
    // The work is the same with the rewrite on and off, so it did not apply.
    let mut rng = StdRng::seed_from_u64(0x0011_0FF);
    for i in 0..200 {
        let (mode, quant, direction) = random_pattern(&mut rng);
        let (graph, shape) = random_graph(&mut rng, if mode == "WALK" { 10 } else { 7 });
        let query = fill(KEPT[i % KEPT.len()], mode, quant, direction);
        for strict in [false, true] {
            let reference = run(&graph, &query, strict, SearchPath::General, LARGE);
            let outcome = run(&graph, &query, strict, SearchPath::Auto, LARGE);
            assert_eq!(outcome, reference, "{shape}, strict {strict}: `{query}`");
        }
    }
}

#[test]
fn reach_over_a_cycle_reads_each_pair_once() {
    // A complete directed graph on 5 nodes, with a self-loop on each: under TRAIL, the number
    // of trails from a node grows fast, while it reaches 5 nodes.
    let none = Vec::<String>::new;
    let mut g = GraphBuilder::new();
    for n in 0..5 {
        g = g.node(
            format!("n{n}"),
            none(),
            Some(Value::from(tuple![("id", format!("n{n}"))])),
        );
    }
    let mut i = 0;
    for a in 0..5 {
        for b in 0..5 {
            g = g.edge(
                format!("e{i}"),
                format!("n{a}"),
                format!("n{b}"),
                none(),
                None,
                EdgeDirection::Directed,
            );
            i += 1;
        }
    }
    let graph = Value::from(Graph::from(g.build().expect("graph")));
    let query = "SELECT COUNT(DISTINCT r.b) AS c FROM GRAPH_TABLE (g MATCH TRAIL (a WHERE a.id = 'n0') -[]->+ (b) COLUMNS (b.id AS b)) AS r";
    // Enumerating the trails passes the default budget; the search reads each pair once.
    let default = partiql_eval::eval::DEFAULT_MAX_GRAPH_BINDINGS;
    let (reference, _) = run(&graph, query, false, SearchPath::General, default);
    let (outcome, used) = run(&graph, query, false, SearchPath::Auto, default);
    assert!(reference.is_err(), "{reference:?}");
    assert_eq!(outcome, Ok(vec!["{ 'c': 5 }".to_string()]));
    assert!(used < 1_000, "reachability used {used}");
}

//! The graph matches of `partiql-vm` against those of `partiql-eval`: MISSING, LIMIT and the
//! graph work budget, in both modes. Each case runs on both engines, which must
//! give the same rows and spend the same work, or fail with the same graph error.

use partiql_catalog::catalog::PartiqlCatalog;
use partiql_eval::eval::DEFAULT_MAX_GRAPH_BINDINGS;
use partiql_eval::plan::EvaluationMode;
use partiql_extension_ion::decode::{IonDecoderBuilder, IonDecoderConfig};
use partiql_extension_ion::Encoding;
use partiql_value::{tuple, Value};

use crate::common::{compile, lower, parse, CountingContext};

mod common;
mod vm_runner;

/// Two accounts that transfer to each other, one with a payload that lacks `owner`, one with a
/// NULL `owner`, a node with no payload, an edge with a NULL `w` and one with a MISSING
/// attribute.
const GRAPH: &str = r#"$graph::{
    nodes: [ { id: a, labels: ["Account"], payload: { owner: "Ann", n: 1 } },
             { id: b, labels: ["Account"], payload: { n: 2 } },
             { id: c, labels: ["Account"], payload: { owner: null, n: 3 } },
             { id: d, labels: ["Phone"] } ],
    edges: [ { id: e1, labels: ["T"], payload: { w: 10, z: $missing::null }, ends: (a -> b) },
             { id: e2, labels: ["T"], payload: { w: 20 }, ends: (b -> c) },
             { id: e3, labels: ["T"], payload: { w: null }, ends: (c -> a) },
             { id: e4, labels: ["Has"], ends: (a -> d) } ] }"#;

fn graph() -> Value {
    decode(GRAPH)
}

fn decode(graph: &str) -> Value {
    let reader = ion_rs_old::ReaderBuilder::new()
        .build(graph)
        .expect("an Ion reader");
    IonDecoderBuilder::new(IonDecoderConfig::default().with_mode(Encoding::PartiqlEncodedAsIon))
        .build(reader)
        .expect("a decoder")
        .next()
        .expect("a value")
        .expect("a graph")
}

/// What one engine gave: its rows or its first error, and its graph work.
type Outcome = (Result<Value, String>, usize);

fn eval(graph: &Value, strict: bool, limit: usize, query: &str) -> Outcome {
    let mode = match strict {
        true => EvaluationMode::Strict,
        false => EvaluationMode::Permissive,
    };
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = parse(query).expect("parse");
    let lowered = lower(&catalog, &parsed).expect("lower");
    let plan = compile(mode, &catalog, lowered).expect("compile");
    let ctx = CountingContext::new(tuple![("g", graph.clone())].into(), limit);
    let result = plan
        .execute(&ctx)
        .map(|r| r.result)
        .map_err(|e| e.errors[0].to_string());
    (result, ctx.used())
}

fn vm(graph: &Value, strict: bool, limit: usize, query: &str) -> Outcome {
    let run = vm_runner::run_vm(graph, strict, limit, query);
    (run.result, run.used)
}

/// Runs `query` on both engines and checks they agree; gives `partiql-eval`'s outcome.
#[track_caller]
fn both(strict: bool, limit: usize, query: &str) -> Outcome {
    both_over(&graph(), strict, limit, query)
}

#[track_caller]
fn both_over(g: &Value, strict: bool, limit: usize, query: &str) -> Outcome {
    let (e, v) = (eval(g, strict, limit, query), vm(g, strict, limit, query));
    match (&e.0, &v.0) {
        (Ok(rows), Ok(vm_rows)) => {
            assert_eq!(
                rows, vm_rows,
                "rows of `{query}` (strict: {strict}, limit {limit})"
            );
            assert_eq!(
                e.1, v.1,
                "work of `{query}` (strict: {strict}, limit {limit})"
            );
        }
        (Err(error), Err(vm_error)) => assert!(
            vm_error.ends_with(error.trim_start_matches("Illegal State: ")),
            "first error of `{query}` (strict: {strict}, limit {limit}): {error} / {vm_error}"
        ),
        _ => panic!("`{query}` (strict: {strict}, limit {limit}): eval {e:?}, VM {v:?}"),
    }
    e
}

/// `text`, a PartiQL literal.
fn value(text: &str) -> Value {
    let (result, _) = eval(&graph(), false, DEFAULT_MAX_GRAPH_BINDINGS, text);
    result.expect("a literal")
}

#[track_caller]
fn rows(strict: bool, query: &str, expected: &str) {
    let (result, _) = both(strict, DEFAULT_MAX_GRAPH_BINDINGS, query);
    assert_eq!(result, Ok(value(expected)), "`{query}` (strict: {strict})");
}

/// The error of a strict path step that finds no value.
const NO_VALUE: &str = "found no value in a value of type";

#[track_caller]
fn fails(strict: bool, query: &str, error: &str) {
    let (result, _) = both(strict, DEFAULT_MAX_GRAPH_BINDINGS, query);
    assert!(
        matches!(&result, Err(e) if e.contains(error)),
        "`{query}` (strict: {strict}) gave {result:?}, not an error with `{error}`"
    );
}

#[test]
fn missing_reads_the_same_in_both_engines() {
    // An element with no payload has no properties: `x.n` of `d` is MISSING in permissive
    // mode and an error in strict mode
    let no_payload =
        "SELECT VALUE r FROM GRAPH_TABLE (g MATCH (x:Phone) COLUMNS (ELEMENT_ID(x) AS i, x.n AS n)) AS r";
    rows(false, no_payload, "<<{'i': 'd'}>>");
    fails(true, no_payload, NO_VALUE);
    for strict in [false, true] {
        // A NULL property is NULL
        rows(
            strict,
            "SELECT VALUE r FROM GRAPH_TABLE (g MATCH (x:Account WHERE x.n = 3) COLUMNS (x.owner AS o)) AS r",
            "<<{'o': NULL}>>",
        );
        // An attribute whose value is MISSING exists
        rows(
            strict,
            "SELECT VALUE r.p FROM GRAPH_TABLE (g MATCH () -[e:T WHERE e.w = 10]-> () \
             COLUMNS (PROPERTY_EXISTS(e, z) AS p)) AS r",
            "<<true>>",
        );
        // An aggregate skips a NULL
        rows(
            strict,
            "SELECT VALUE r FROM GRAPH_TABLE (g MATCH (x:Account WHERE x.n = 1) -[e:T]->{3} (y) \
             COLUMNS (COUNT(e.w) AS n, SUM(e.w) AS s)) AS r",
            "<<{'n': 2, 's': 30}>>",
        );
    }
    // An absent property is MISSING in permissive mode, which IS MISSING tells apart from NULL,
    // and an error in strict mode
    let is_missing =
        "SELECT VALUE r.i FROM GRAPH_TABLE (g MATCH (x:Account WHERE x.owner IS NOT MISSING) \
                      COLUMNS (ELEMENT_ID(x) AS i)) AS r";
    rows(false, is_missing, "<<'a', 'c'>>");
    fails(true, is_missing, NO_VALUE);
    // A WHERE that is NULL or MISSING is false
    rows(
        false,
        "SELECT VALUE r.i FROM GRAPH_TABLE (g MATCH (x:Account WHERE x.owner = 'Ann') \
         COLUMNS (ELEMENT_ID(x) AS i)) AS r",
        "<<'a'>>",
    );
    rows(
        false,
        "SELECT VALUE r FROM GRAPH_TABLE (g MATCH (x:Account WHERE x.n = 2) COLUMNS (x.owner AS o, x.n AS n)) AS r",
        "<<{'n': 2}>>",
    );
    fails(
        true,
        "SELECT VALUE r FROM GRAPH_TABLE (g MATCH (x:Account WHERE x.n = 2) COLUMNS (x.owner AS o, x.n AS n)) AS r",
        NO_VALUE,
    );
}

/// One match's work does not depend on a LIMIT above it: both engines match eagerly.
#[test]
fn a_limit_does_not_change_one_match_s_work() {
    let query = "SELECT r.s FROM GRAPH_TABLE (g MATCH (x) -[e:T]->{1,3} (y) \
                 COLUMNS (SUM(e.w) AS s)) AS r";
    let count = |rows: &Result<Value, String>| match rows {
        Ok(Value::Bag(b)) => b.len(),
        other => panic!("not a bag of rows: {other:?}"),
    };
    for strict in [false, true] {
        let (all_rows, all) = both(strict, DEFAULT_MAX_GRAPH_BINDINGS, query);
        let (one_row, one) = both(
            strict,
            DEFAULT_MAX_GRAPH_BINDINGS,
            &format!("{query} LIMIT 1"),
        );
        assert!(count(&all_rows) > 1, "strict: {strict}");
        assert_eq!(count(&one_row), 1, "strict: {strict}");
        assert_eq!(all, one, "strict: {strict}");
    }
}

/// At every limit up to twice the work a query does, both engines fail with the same error or
/// both succeed with the same rows and work. Below the first limit that is enough, the error is
/// the budget's; that limit is exactly the work its run does, and every larger one is enough
/// and gives the unlimited rows for the same work.
#[test]
fn both_engines_stop_at_the_same_limit() {
    let queries = [
        "SELECT r.s FROM GRAPH_TABLE (g MATCH (x) -[e:T]->{1,3} (y) COLUMNS (SUM(e.w) AS s)) AS r",
        "SELECT COUNT(*) AS n FROM GRAPH_TABLE (g MATCH (x) -> (y) -> (z) COLUMNS (1 AS k)) AS r",
        "SELECT r.i FROM GRAPH_TABLE (g MATCH (x:Account WHERE x.n > 1) -[e]-> (y), (y) -> (z) \
         COLUMNS (ELEMENT_ID(z) AS i)) AS r",
        "SELECT * FROM (g MATCH (x WHERE x.n < 3) -[e]-> (y))",
    ];
    for query in queries {
        for strict in [false, true] {
            let (unlimited, work) = both(strict, usize::MAX, query);
            assert!(work > 0, "`{query}` does work");
            let mut enough = false;
            for limit in 0..=work.saturating_mul(2) {
                let (result, used) = both(strict, limit, query);
                let ok = result.is_ok();
                assert!(
                    ok || !enough,
                    "`{query}` fails at {limit} after an earlier success"
                );
                match &result {
                    Ok(_) => {
                        assert_eq!(result, unlimited, "`{query}` rows at {limit}");
                        assert_eq!(used, work, "`{query}` work at {limit}");
                        if !enough {
                            assert_eq!(used, limit, "`{query}` first fits at {limit}");
                        }
                    }
                    Err(e) if unlimited.is_ok() => assert!(
                        e.contains("max_graph_bindings"),
                        "`{query}` at {limit}: {e}"
                    ),
                    Err(_) => {}
                }
                enough |= ok;
            }
            // A query that fails for another reason, such as a STRICT error, fails at every limit
            assert_eq!(
                enough,
                unlimited.is_ok(),
                "`{query}` (strict: {strict}) runs within twice its work"
            );
        }
    }
}

/// The VM shares the graph value's topology, so matching builds no index, in either engine.
#[test]
fn matching_builds_no_index() {
    use partiql_value::graph_test_support::index_builds;
    let g = graph();
    let before = index_builds();
    let query =
        "SELECT r.i FROM GRAPH_TABLE (g MATCH (x) -> (y) COLUMNS (ELEMENT_ID(x) AS i)) AS r";
    for _ in 0..2 {
        let (e, v) = (
            eval(&g, false, DEFAULT_MAX_GRAPH_BINDINGS, query),
            vm(&g, false, DEFAULT_MAX_GRAPH_BINDINGS, query),
        );
        assert_eq!(e, v);
    }
    assert_eq!(index_builds(), before);
}

/// The VM seeds a head from an index and runs a node WHERE as a proven kernel, by the rules
/// `partiql-eval` follows, kept with its own graph value: each engine builds the index on the
/// second ask and makes one pass for each fact its kernels need, and they agree on rows and
/// work.
#[test]
fn the_vm_seeds_and_proves_kernels_as_partiql_eval_does() {
    use partiql_eval::graph_test_support::{kernel_proof_passes, seed_index_builds};
    let seeded = "SELECT r.i FROM GRAPH_TABLE (g MATCH (x WHERE x.n = 2) -> (y) \
                  COLUMNS (ELEMENT_ID(y) AS i)) AS r";
    let kernel = "SELECT r.i FROM GRAPH_TABLE (g MATCH (x:Account WHERE x.n > 1) -> (y) \
                  COLUMNS (ELEMENT_ID(y) AS i)) AS r";
    for strict in [false, true] {
        let g = graph();
        let (builds, passes) = (seed_index_builds(), kernel_proof_passes());
        for _ in 0..3 {
            for query in [seeded, kernel] {
                let (e, v) = (
                    eval(&g, strict, DEFAULT_MAX_GRAPH_BINDINGS, query),
                    vm(&g, strict, DEFAULT_MAX_GRAPH_BINDINGS, query),
                );
                match (&e.0, &v.0) {
                    (Ok(_), Ok(_)) => assert_eq!(e, v, "`{query}` (strict: {strict})"),
                    // Node `d` has no payload, so `x.n` is an error there in strict mode
                    (Err(error), Err(vm_error)) if strict => assert!(
                        vm_error.ends_with(error.trim_start_matches("Illegal State: ")),
                        "`{query}`: {error} / {vm_error}"
                    ),
                    _ => panic!("`{query}` (strict: {strict}): eval {e:?}, VM {v:?}"),
                }
            }
        }
        assert_eq!(seed_index_builds() - builds, 2, "strict: {strict}");
        // Both WHEREs are kernels, over two labels: two facts per engine
        assert_eq!(kernel_proof_passes() - passes, 4, "strict: {strict}");
    }
}

/// A graph match in an inner query reads the table `g`, though the outer query binds `g`, and in
/// its WHERE `g` is the outer query's.
#[test]
fn a_match_reads_the_table_that_an_outer_variable_is_named_as() {
    for source in [
        "GRAPH_TABLE (g MATCH (x:Account WHERE x.n = g.k) COLUMNS (x.n AS n)) AS r",
        "GRAPH_TABLE (g MATCH (x:Account) COLUMNS (x.n AS n)) AS r WHERE r.n = g.k",
    ] {
        let query =
            format!("SELECT (SELECT r.n FROM {source}) AS m FROM <<{{'k': 1}}, {{'k': 3}}>> AS g");
        for strict in [false, true] {
            rows(strict, &query, "<<{'m': 1}, {'m': 3}>>");
        }
    }
}

/// Payloads that a path step reads in different ways. Each node points to the next one.
const PAYLOADS: &str = r#"$graph::{
    nodes: [ { id: a, labels: ["P", "Q"], payload: { n: 1, s: "x", sub: { n: 7 } } },
             { id: b, labels: ["P"], payload: { N: 2, n: 3 } },
             { id: c, labels: ["P"], payload: { n: null, s: "y" } },
             { id: d, labels: ["P", "Q"], payload: { s: "z", sub: 4 } },
             { id: e, labels: ["P"], payload: { n: [1, 2], n: 5 } },
             { id: f, labels: ["R"], payload: "text" },
             { id: g, labels: ["R"], payload: null },
             { id: h, labels: ["R"] } ],
    edges: [ { id: e1, labels: ["T"], payload: { n: 1 }, ends: (a -> b) },
             { id: e2, labels: ["T"], payload: { n: 2 }, ends: (b -> c) },
             { id: e3, labels: ["T"], payload: { s: "w" }, ends: (c -> d) },
             { id: e4, labels: ["T"], ends: (d -> e) },
             { id: e5, labels: ["T"], payload: { n: 9 }, ends: (e -> g) },
             { id: e6, labels: ["T"], payload: { n: 0 }, ends: (g -> h) } ] }"#;

/// The VM reads a property in place, and `partiql-eval` steps into the payload.
#[test]
fn a_property_is_what_a_path_step_reads() {
    let graph = decode(PAYLOADS);
    let nodes = |label: &str, columns: &str| {
        format!("SELECT * FROM GRAPH_TABLE (g MATCH (a:{label}) COLUMNS ({columns})) AS r")
    };
    let path = |pattern: &str, columns: &str| {
        format!("SELECT * FROM GRAPH_TABLE (g MATCH {pattern} COLUMNS ({columns})) AS r")
    };
    let mut queries = vec![];
    for label in ["P", "Q", "R", "P|R"] {
        for columns in [
            "a.n AS x",
            "a.N AS x",
            "a.\"n\" AS x",
            "a.\"N\" AS x",
            "A.n AS x",
            "a.none AS x",
            "a.n AS x, a.n AS y, a.s AS z",
            "a.sub.n AS x",
            "a.sub AS x",
            "a.n IS MISSING AS x, a.s IS NULL AS y",
            "COALESCE(a.n, a.s, 0) AS x",
            "CASE WHEN a.s = 'x' THEN a.n ELSE a.s END AS x",
        ] {
            queries.push(nodes(label, columns));
        }
        for test in [
            "a.n + 0 > 1",
            "a.n + 0 > 1 AND a <> 1",
            "a IS NOT NULL AND COALESCE(a.s, 'x') = 'x'",
            "EXISTS (SELECT 1 AS x FROM [1, 3] AS v WHERE v = a.n)",
        ] {
            queries.push(format!(
                "SELECT r.a.n AS x FROM (g MATCH (a:{label} WHERE {test})) AS r"
            ));
        }
    }
    let steps = "(a) -[t:T]->{1,2} (b)";
    queries.extend([
        path("(a) -[t]-> (b)", "a.n AS x, t.n AS y, b.n AS z, a.s AS s"),
        path("(a) -[t]-> (b) WHERE COALESCE(a.s, b.s) = 'y'", "t.n AS y"),
        path("(a) -[t]-> (b) WHERE a.n + 0 < 9 OR t.n = 2", "t.n AS y"),
        path(steps, "SUM(t.n) AS s, COUNT(t.s) AS c, a.n AS x"),
        path(steps, "SUM(t.n + a.n) AS s"),
        path(steps, "COUNT(t.none) AS c, SUM(t.n) AS s"),
        path("p = (a) -[t]-> (b)", "PATH_LENGTH(p) + a.n AS x"),
        path("(a) -[t]-> (b) WHERE a.n < b.n", "t.n AS y"),
        path("(a) -[t]-> (b) WHERE t.n > a.n AND b.n <> 1", "t.n AS y"),
    ]);
    let mut read = 0;
    for strict in [false, true] {
        for query in &queries {
            let (rows, _) = both_over(&graph, strict, DEFAULT_MAX_GRAPH_BINDINGS, query);
            read += usize::from(rows.is_ok());
        }
    }
    // The VM matches the graph in a NOT EXISTS once, so it does less work
    let query =
        "SELECT * FROM GRAPH_TABLE (g MATCH (a:Q) COLUMNS (a.n AS i)) AS r WHERE NOT EXISTS \
         (SELECT 1 AS x FROM GRAPH_TABLE (g MATCH (a)-[t]->(b) COLUMNS (b.n AS i)) AS q \
          WHERE q.i = r.i)";
    let run = |run: fn(&Value, bool, usize, &str) -> Outcome| {
        run(&graph, false, DEFAULT_MAX_GRAPH_BINDINGS, query)
    };
    let (eval, vm) = (run(eval), run(vm));
    assert_eq!(vm.0, eval.0);
    assert!(vm.1 < eval.1, "{} {}", vm.1, eval.1);
    // The first field that a name matches is the one read
    for (columns, expected) in [
        (
            "a.n AS x",
            "<<{'x': 1}, {'x': 2}, {'x': NULL}, {}, {'x': [1, 2]}>>",
        ),
        ("a.\"N\" AS x", "<<{}, {'x': 2}, {}, {}, {}>>"),
        (
            "a.\"n\" AS x",
            "<<{'x': 1}, {'x': 3}, {'x': NULL}, {}, {'x': [1, 2]}>>",
        ),
        ("a['N'] AS x", "<<{}, {'x': 2}, {}, {}, {}>>"),
        (
            "a['n'] AS x",
            "<<{'x': 1}, {'x': 3}, {'x': NULL}, {}, {'x': [1, 2]}>>",
        ),
    ] {
        let query = nodes("P", columns);
        let (rows, _) = both_over(&graph, false, DEFAULT_MAX_GRAPH_BINDINGS, &query);
        assert_eq!(rows, Ok(value(expected)), "{query}");
    }
    assert!(
        read > queries.len(),
        "{read} of {} queries gave rows",
        2 * queries.len()
    );
}

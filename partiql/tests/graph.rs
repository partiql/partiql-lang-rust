use insta::assert_snapshot;
use partiql_catalog::catalog::{PartiqlCatalog, SharedCatalog};
use partiql_eval::plan::EvaluationMode;
use partiql_extension_ion::decode::{IonDecodeResult, IonDecoderBuilder, IonDecoderConfig};

use crate::common::{compile, lower, parse, CountingContext};
use partiql_eval::eval::DEFAULT_MAX_GRAPH_BINDINGS;
use partiql_extension_ion::Encoding;
use partiql_logical::graph::PathPatternMatch;
use partiql_logical::{BindingsOp, LogicalPlan, ValueExpr};
use partiql_value::{bag, tuple, Bag, EdgeDirection, Graph, GraphBuilder, Value};

mod common;
mod vm_runner;

#[track_caller]
fn decode_ion_text(contents: &str, encoding: Encoding) -> IonDecodeResult {
    let reader = ion_rs_old::ReaderBuilder::new().build(contents)?;
    let mut iter =
        IonDecoderBuilder::new(IonDecoderConfig::default().with_mode(encoding)).build(reader)?;

    let val = iter.next();

    val.unwrap()
}

#[track_caller]
fn pass(contents: &str) {
    let result = decode_ion_text(contents, Encoding::PartiqlEncodedAsIon);
    assert!(result.is_ok());
    dbg!(&result.unwrap());
}

#[track_caller]
fn fail(contents: &str) {
    let result = decode_ion_text(contents, Encoding::PartiqlEncodedAsIon);
    dbg!(&result);
    assert!(result.is_err());
}

#[test]
fn rfc_0025() {
    pass(include_str!("resources/rfc0025-example.ion"))
}

#[test]
fn gpml_paper() {
    pass(include_str!("resources/gpml-paper-example.ion"))
}

#[test]
fn empty_graph() {
    pass("$graph::{ nodes: [], edges: [] }")
}
#[test]
fn graph_wo_annotations() {
    pass("$graph::{ nodes: [], edges: [] }")
}
#[test]
fn empty_graph_no_edges() {
    fail("$graph::{ nodes: [] }")
}

#[test]
fn node_with_id_label_payload() {
    pass(r##"$graph::{ nodes: [ { id: n1, labels: ["a"], payload: 33 } ], edges: [] }"##)
}
#[test]
fn node_with_labels() {
    pass(r##"$graph::{ nodes: [ { id: n1, labels: ["a", "b", "c"] } ], edges: [] }"##)
}
#[test]
fn node_no_labels() {
    pass(r##"$graph::{ nodes: [ { id: n1, labels: [] } ], edges: [] }"##)
}
#[test]
fn node_complex_payload() {
    pass(r##"$graph::{ nodes: [ { id: n1, payload: {height: 12, weight: 152} } ], edges: [] }"##)
}
#[test]
fn node_no_id() {
    fail(r##"$graph::{ nodes: [ { labels: ["a"], payload: "must have the id!" } ], edges: [] }"##)
}

#[test]
fn edge_with_label() {
    pass(
        r##"$graph::{ nodes: [{id: n1}, {id: n2}],
                              edges: [ {id: e1, labels: ["go"], ends: (n1 -> n2)} ] }"##,
    )
}
#[test]
fn edge_with_labels() {
    pass(
        r##"$graph::{ nodes: [{id: n1}, {id: n2}],
                               edges: [ {id: e1, labels: ["go", "went", "gone"], ends: (n1 -> n2)} ] }"##,
    )
}
#[test]
fn undirected_edge_no_labels() {
    pass(
        r##"$graph::{ nodes: [{id: n1}, {id: n2}],
                               edges: [ {id: e1, labels: [], ends: (n1 -- n2)} ] }"##,
    )
}
#[test]
fn undirected_edge_complex_payload() {
    pass(
        r##"$graph::{ nodes: [{id: n1}, {id: n2}],
                               edges: [ {id: e1, ends: (n1 -- n2), payload: {length: 23, thickness: 3} }] }"##,
    )
}
#[test]
fn node_to_itself() {
    pass(
        r##"$graph::{ nodes: [{id: n1}, {id: n2}],
                               edges: [ {id: e1, ends: (n1 -- n1)},
                                        {id: e2, ends: (n2 <- n2)}, ] }"##,
    )
}
#[test]
fn edge_no_id() {
    fail(
        r##"$graph::{ nodes: [{id: n1}, {id: n2}],
                               edges: [ {labels: ["a"], ends: (n2 <- n1)} ] }"##,
    )
}
#[test]
fn edge_no_ends() {
    fail(
        r##"$graph::{ nodes: [{id: n1}, {id: n2}],
                               edges: [ { id: e1, labels: ["a"] } ] }"##,
    )
}

#[test]
fn nodes2_edges3() {
    pass(
        r##"$graph::{
                        nodes: [ {id: n1}, {id: n2} ],
                        edges: [ {id: e1, ends: (n1 -> n2)},
                                 {id: e2, ends: (n1 <- n2)},
                                 {id: e3, ends: (n1 -- n2)} ] }"##,
    )
}

// The following examples are valid per ISL, but are rejected by a processor.

// Nodes and edges share one id space (SQL/PGQ 6.6).
#[test]
fn shared_identifiers() {
    fail(r##"$graph::{nodes: [ {id: x}, {id: y} ], edges: [ {id:x, ends: (x -> y)} ] }"##)
}

#[test]
fn edges_bad_nodes() {
    fail(r##"$graph::{nodes: [ {id: n1}, {id: n2} ], edges: [ {id:e1, ends: (z1 -> z2)} ] }"##)
}
#[test]
fn repeated_identifers() {
    fail(
        r##"$graph::{
                        nodes: [ {id: n1}, {id: n1} ],
                        edges: [ {id:e1, ends: (n1 -> n1)},
                                 {id:e1, ends: (n1 -- n1)} ] }"##,
    )
}

/// T1: a graph value's index is built once, when the value is built. Two GRAPH_TABLEs over
/// it in one query, and two queries, build no other.
#[test]
fn a_graph_value_builds_its_index_once() {
    use partiql_value::graph_test_support::index_builds;
    let before = index_builds();
    let graph = decode_ion_text(
        "$graph::{ nodes: [ {id: a}, {id: b} ], edges: [ {id: e, ends: (a -> b)} ] }",
        Encoding::PartiqlEncodedAsIon,
    )
    .expect("graph decode");
    assert_eq!(index_builds() - before, 1);
    let query = "SELECT r.x, s.y \
                 FROM GRAPH_TABLE (g MATCH (x) -> (y) COLUMNS (ELEMENT_ID(x) AS x)) AS r, \
                      GRAPH_TABLE (g MATCH (x) -> (y) COLUMNS (ELEMENT_ID(y) AS y)) AS s";
    let want = Value::from(Bag::from(vec![Value::from(tuple![("x", "a"), ("y", "b")])]));
    for _ in 0..2 {
        assert_eq!(
            run_query_over(graph.clone(), mode(false), query),
            Ok(want.clone())
        );
    }
    assert_eq!(index_builds() - before, 1);
}

/// The evaluation mode: strict, or permissive.
fn mode(strict: bool) -> EvaluationMode {
    if strict {
        EvaluationMode::Strict
    } else {
        EvaluationMode::Permissive
    }
}

/// Runs `query` over the graph in `contents`, bound to `g`, in `mode`. On failure returns the
/// message of every error, from whichever stage failed first.
fn run_graph_query(
    contents: &str,
    mode: EvaluationMode,
    query: &str,
) -> Result<Value, Vec<String>> {
    let graph = decode_ion_text(contents, Encoding::PartiqlEncodedAsIon).expect("graph decode");
    run_query_over(graph, mode, query)
}

/// Runs `query` with `graph` bound to `g`, in `mode`, on both engines, and checks that they
/// agree: on the result and the graph work, or on the first error. The work must not depend on
/// the budget, so a query that succeeds also runs with exactly enough, one more and no limit.
fn run_query_over(
    graph: Value,
    evaluation_mode: EvaluationMode,
    query: &str,
) -> Result<Value, Vec<String>> {
    let strict = evaluation_mode == EvaluationMode::Strict;
    let (eval, used) = run_eval(
        graph.clone(),
        mode(strict),
        query,
        DEFAULT_MAX_GRAPH_BINDINGS,
    );
    let vm = vm_runner::run_vm(&graph, strict, DEFAULT_MAX_GRAPH_BINDINGS, query);
    let vm_result = vm.result.map(sorted);
    match (&eval, &vm_result) {
        (Ok(e), Ok(v)) => {
            assert_eq!(
                e, v,
                "the VM's rows differ for `{query}` (strict: {strict})"
            );
            assert_eq!(
                used, vm.used,
                "the VM's work differs for `{query}` (strict: {strict})"
            );
            for limit in [used, used + 1, usize::MAX] {
                let case = format!("`{query}` (strict: {strict}) at limit {limit}");
                let at_limit = run_eval(graph.clone(), mode(strict), query, limit);
                assert_eq!(at_limit, (eval.clone(), used), "{case}");
                let vm = vm_runner::run_vm(&graph, strict, limit, query);
                assert_eq!(
                    (vm.result.map(sorted), vm.used),
                    (vm_result.clone(), used),
                    "the VM: {case}"
                );
            }
        }
        // Both fail; the VM words the error its own way
        (Err(_), Err(_)) if VM_ERROR_TEXT.contains(&query) => {}
        (Err(e), Err(v)) if !VM_GAPS.contains(&query) => assert_eq!(
            without_prefix(&e[0]),
            without_prefix(v),
            "the VM's first error differs for `{query}` (strict: {strict})"
        ),
        (Err(_), Err(_)) | (Ok(_), Err(_)) | (Err(_), Ok(_)) if VM_GAPS.contains(&query) => {}
        _ => panic!(
            "the engines disagree on `{query}` (strict: {strict}): eval {eval:?}, VM {vm_result:?}"
        ),
    }
    eval
}

/// Queries where each engine keeps its own answer, because of VM gaps that are not about
/// graphs. A name the catalog does not have is an error in the VM and MISSING in partiql-eval. In strict
/// mode the VM's path step on a FROM binding finds MISSING with no error.
/// Queries where both engines fail, but the VM words the error its own way: the type error of
/// an aggregate.
const VM_ERROR_TEXT: &[&str] = &[
    "SELECT VALUE r FROM GRAPH_TABLE (g MATCH (a:Account WHERE a.owner = 'Scott') \
     -[e:Transfer]->{1,1} (b) COLUMNS (SUM(e.\"date\") AS s)) AS r",
];

const VM_GAPS: &[&str] = &[
    "SELECT * FROM GRAPH_TABLE (g MATCH (a:Account WHERE a.owner = 'Scott') COLUMNS (y.name AS n)) AS r",
    "SELECT e.since AS s FROM (g MATCH (a:Account WHERE a.owner = 'Scott') -[e:isLocatedIn]-> (c))",
    "SELECT r.a FROM GRAPH_TABLE (g MATCH (a:Account WHERE a.owner = 'Scott') COLUMNS (a.owner AS o)) AS r",
    "SELECT x.owner AS o, x.nope AS n FROM (g MATCH (x:Account WHERE x.owner = 'Jay'))",
];

/// An error's text after the prefix of its kind, which the engines write differently.
fn without_prefix(error: &str) -> String {
    let lower = error.to_ascii_lowercase();
    for prefix in ["illegal state: ", "invalid plan: ", "type error: "] {
        if lower.starts_with(prefix) {
            return error[prefix.len()..].to_string();
        }
    }
    error.to_string()
}

/// Runs `query` on `partiql-eval` with `graph` bound to `g`, in `mode`, and gives its graph
/// work too.
fn run_eval(
    graph: Value,
    mode: EvaluationMode,
    query: &str,
    limit: usize,
) -> (Result<Value, Vec<String>>, usize) {
    let messages = |errors: Vec<String>| (Err(errors), 0);
    let parsed = match parse(query) {
        Ok(parsed) => parsed,
        Err(e) => return messages(e.errors.iter().map(|e| e.to_string()).collect()),
    };
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let lowered = match lower(&catalog, &parsed) {
        Ok(lowered) => lowered,
        Err(e) => return messages(e.errors.iter().map(|e| e.to_string()).collect()),
    };
    let plan = match compile(mode, &catalog, lowered) {
        Ok(plan) => plan,
        Err(e) => return messages(e.errors.iter().map(|e| e.to_string()).collect()),
    };
    let ctx = CountingContext::new(tuple![("g", graph)].into(), limit);
    let result = plan
        .execute(&ctx)
        .map(|r| sorted(r.result))
        .map_err(|e| e.errors.iter().map(|e| e.to_string()).collect());
    (result, ctx.used())
}

/// `value` with the elements of a bag in `Value`'s total order. Graph matches have no order
/// (SQL/PGQ §9.1), so tests and snapshots see each bag in one fixed order.
fn sorted(value: Value) -> Value {
    match value {
        Value::Bag(bag) => {
            let mut elements: Vec<Value> = bag.into_iter().collect();
            elements.sort();
            Value::from(Bag::from(elements))
        }
        other => other,
    }
}

#[track_caller]
fn snapshot_test_graph_eval(
    name: &'static str,
    contents: &'static str,
    mode: EvaluationMode,
    query: &'static str,
) {
    match run_graph_query(contents, mode, query) {
        Ok(result) => assert_snapshot!(name, result),
        Err(errors) => panic!("`{query}` failed: {errors:?}"),
    }
}

/// Asserts that `query` fails in `mode` with an error whose message is exactly `message`.
#[track_caller]
fn graph_error(contents: &str, mode: EvaluationMode, query: &str, message: &str) {
    match run_graph_query(contents, mode, query) {
        Ok(result) => panic!("`{query}` succeeded with {result}; expected error `{message}`"),
        Err(errors) => assert!(
            errors.iter().any(|e| e == message),
            "`{query}` failed with {errors:?}; expected `{message}`"
        ),
    }
}

#[test]
fn unsupported_path_variable_is_an_error() {
    let contents = include_str!("resources/gpml-paper-example.ion");
    for mode in [EvaluationMode::Permissive, EvaluationMode::Strict] {
        graph_error(
            contents,
            mode,
            "SELECT * FROM (g MATCH p = (x))",
            "Not yet implemented: path variables in the (g MATCH ...) form, which does not define a path result; write `GRAPH_TABLE (g MATCH p = ... COLUMNS (PATH_LENGTH(p) AS len))`",
        );
    }
}

#[test]
fn select_star_rfc_0025() {
    // The RFC 0025 graph has no payloads so these just return an appropriate number of `{}`
    let contents = include_str!("resources/rfc0025-example.ion");
    snapshot_test_graph_eval(
        "RFC0025 Nodes",
        contents,
        EvaluationMode::Permissive,
        "SELECT * FROM (g MATCH (x))",
    );
    snapshot_test_graph_eval(
        "RFC0025 L Triples",
        contents,
        EvaluationMode::Permissive,
        "SELECT * FROM (g MATCH (x) -> (y))",
    );
    snapshot_test_graph_eval(
        "RFC0025 LUR Triples",
        contents,
        EvaluationMode::Permissive,
        "SELECT * FROM (g MATCH (x) - (y))",
    );
}

#[test]
fn select_star_gpml_paper() {
    let contents = include_str!("resources/gpml-paper-example.ion");
    snapshot_test_graph_eval(
        "GPML Nodes",
        contents,
        EvaluationMode::Permissive,
        "SELECT * FROM (g MATCH (x))",
    );
    snapshot_test_graph_eval(
        "GPML L Triples",
        contents,
        EvaluationMode::Permissive,
        "SELECT * FROM (g MATCH (x) -[e]-> (y))",
    );
    snapshot_test_graph_eval(
        "GPML LUR Triples",
        contents,
        EvaluationMode::Permissive,
        "SELECT * FROM (g MATCH (x) -[e]- (y))",
    );
}

/// A pattern's WHERE clauses can read the FROM items before the match. Before, these queries
/// returned no rows.
#[test]
fn where_reads_earlier_from_items() {
    let contents = include_str!("resources/gpml-paper-example.ion");
    for strict in [false, true] {
        let rows = run_graph_query(
            contents,
            mode(strict),
            "SELECT x.owner AS owner FROM << {'o': 'Scott'} >> AS t, (g MATCH (x:Account WHERE x.owner = t.o))",
        )
        .expect("query");
        assert_eq!(rows.to_string(), "<< { 'owner': 'Scott' } >>");
        let correlated = run_graph_query(
            contents,
            mode(strict),
            "SELECT e.amount AS amount FROM << {'min': 10000000} >> AS t, (g MATCH (x) -[e:Transfer WHERE e.amount >= t.\"min\"]-> (y))",
        )
        .expect("query");
        let literal = run_graph_query(
            contents,
            mode(strict),
            "SELECT e.amount AS amount FROM (g MATCH (x) -[e:Transfer WHERE e.amount >= 10000000]-> (y))",
        )
        .expect("query");
        assert_eq!(correlated, literal);
        assert_ne!(correlated.to_string(), "<<  >>");
        // A pattern variable hides an earlier FROM item with the same name.
        let rows = run_graph_query(
            contents,
            mode(strict),
            "SELECT m.x.owner AS owner FROM << {'owner': 'nobody'} >> AS x, (g MATCH (x:Account WHERE x.owner = 'Jay')) AS m",
        )
        .expect("query");
        assert_eq!(rows.to_string(), "<< { 'owner': 'Jay' } >>");
    }
}

/// A graph match over a value that is not a graph is MISSING; in strict mode it is also an
/// error that names the value's type, never the value.
#[test]
fn match_over_a_value_that_is_not_a_graph() {
    let contents = include_str!("resources/gpml-paper-example.ion");
    let rows = run_graph_query(contents, mode(false), "('secret' MATCH (x))").expect("query");
    assert_eq!(rows, Value::Missing);
    graph_error(
        contents,
        mode(true),
        "('secret' MATCH (x))",
        "Illegal State: expected a graph, found `STRING`",
    );
    graph_error(
        contents,
        mode(true),
        "(DATE '2000-01-01' MATCH (x))",
        "Illegal State: expected a graph, found `DATE`",
    );
}

/// Steps in brackets in and over a match: a string literal or a CAST to STRING names a property, and anything else is
/// a position.
#[test]
fn steps_in_brackets() {
    let contents =
        r#"$graph::{ nodes: [{ id: n1, payload: { owner: "Ann", tags: [10, 20] } }], edges: [] }"#;
    let table = |rest: &str| {
        format!("SELECT VALUE r.v FROM <<1>> AS i, GRAPH_TABLE (g MATCH (x) {rest}) AS r")
    };
    for (query, want) in [
        (table("COLUMNS (x['owner'] AS v)"), Value::from("Ann")),
        (table("COLUMNS (x.tags[1] AS v)"), 20.into()),
        (table("COLUMNS (x.tags[i] AS v)"), 20.into()),
        (
            table("WHERE x.tags[i] = 20 COLUMNS (x.owner AS v)"),
            "Ann".into(),
        ),
        (
            "SELECT VALUE r.x[CAST('ow' || 'ner' AS STRING)] FROM (g MATCH (x)) AS r".to_string(),
            "Ann".into(),
        ),
        (
            "SELECT VALUE r.x.tags[i] FROM <<1>> AS i, (g MATCH (x)) AS r".to_string(),
            20.into(),
        ),
    ] {
        for strict in [false, true] {
            let rows = run_graph_query(contents, mode(strict), &query).expect(&query);
            assert_eq!(rows, bag![want.clone()].into(), "strict {strict}: {query}");
        }
    }
}

/// The rules of GRAPH_TABLE that are checked before evaluation, each with its exact message.
#[test]
fn graph_table_errors() {
    let contents = include_str!("resources/gpml-paper-example.ion");
    let e2 = "element variable `x` can only be used in a property reference, such as `x.name`, or in an element function, such as `ELEMENT_ID(x)`";
    let cases = [
        // G905 is not supported: COLUMNS is required.
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (x))",
            "Not yet implemented: GRAPH_TABLE without COLUMNS (SQL/PGQ feature G905); add `COLUMNS (...)`, or write `(g MATCH ...)` without GRAPH_TABLE",
        ),
        (
            "SELECT x.owner FROM GRAPH_TABLE (g MATCH (x))",
            "Not yet implemented: GRAPH_TABLE without COLUMNS (SQL/PGQ feature G905); add `COLUMNS (...)`, or write `(g MATCH ...)` without GRAPH_TABLE",
        ),
        // §6.5: an element variable is not a value.
        ("SELECT * FROM GRAPH_TABLE (g MATCH (x) COLUMNS (x AS v)) AS r", e2),
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (x WHERE x IS NOT MISSING) COLUMNS (x.owner AS o)) AS r",
            e2,
        ),
        (
            "SELECT * FROM << {'k': 'owner'} >> AS t, GRAPH_TABLE (g MATCH (x) COLUMNS (x[t.k] AS v)) AS r",
            e2,
        ),
        // A name in brackets is a variable, not a property.
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (x) COLUMNS (x[owner] AS v)) AS r",
            e2,
        ),
        // The name of a property is fixed.
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (x) COLUMNS (x[CAST('owner' AS STRING)] AS v)) AS r",
            e2,
        ),
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (x) COLUMNS ((SELECT VALUE x FROM << 1 >>) AS c)) AS r",
            e2,
        ),
        // §7.1 SR 2)j): a column needs a name.
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (x) COLUMNS (x.owner, x.owner || '!')) AS r",
            "COLUMNS item 2 needs a name: write `<expression> AS <name>`",
        ),
        // §7.1 SR 2)m): column names are distinct.
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (x) -> (y) COLUMNS (x.owner, y.owner)) AS r",
            "COLUMNS has two columns named `owner`: rename one with AS",
        ),
        (
            r#"SELECT * FROM GRAPH_TABLE (g MATCH (x) COLUMNS (x.owner AS o, x.isBlocked AS "O")) AS r"#,
            "COLUMNS has two columns named `o` and `O`: rename one with AS",
        ),
        // COLUMNS belongs to GRAPH_TABLE.
        (
            "SELECT * FROM (g MATCH (x) COLUMNS (x.owner AS o))",
            "COLUMNS is only allowed in GRAPH_TABLE: write `GRAPH_TABLE (g MATCH ... COLUMNS (...))`",
        ),
        // §6.3 SR 2c: an aggregate in a graph pattern aggregates a group variable.
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (x) COLUMNS (COUNT(x.owner) AS c)) AS r",
            "an aggregate in a graph pattern must aggregate a variable declared under a quantifier, such as `COUNT(e.id)`",
        ),
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (x) COLUMNS ((SELECT VALUE x.owner FROM << 1 >>) AS c)) AS r",
            "Not yet implemented: element variables in a subquery",
        ),
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (x) -[e]-> (y) WHERE COUNT(e.amount) > 1 COLUMNS (x.owner AS o)) AS r",
            "an aggregate in a graph pattern must aggregate a variable declared under a quantifier, such as `COUNT(e.id)`",
        ),
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (x WHERE COUNT(x.owner) > 1) COLUMNS (x.owner AS o)) AS r",
            "an aggregate in a graph pattern must aggregate a variable declared under a quantifier, such as `COUNT(e.id)`",
        ),
        // §4.7.5: a group reference needs an aggregate.
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (x) -[e]->{1,2} (y) COLUMNS (e.amount AS a)) AS r",
            "variable `e` is declared under a quantifier, so it binds a list here; use it inside an aggregate, such as `COUNT(e.id)`",
        ),
        // §4.7.5: a WHERE inside the pattern reads no list from outside.
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (a) -[e]->{1,2} (b) -[f WHERE f.amount > e.amount]-> (c) COLUMNS (a.owner AS o)) AS r",
            "variable `e` is declared under a quantifier outside this WHERE, so it binds a list here, and a WHERE inside the pattern can read only single elements from outside; in GRAPH_TABLE, aggregate it in the WHERE after the whole pattern, such as `MAX(e.id)`",
        ),
        // Other rows clauses and EXPORT are not supported, in either form.
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (x) -[e]-> (y) ONE ROW PER STEP (x, e, y) COLUMNS (x.owner AS o)) AS r",
            "Not yet implemented: MATCH expression ROWS are not yet supported.",
        ),
        (
            "SELECT * FROM (g MATCH (x) -[e]-> (y) ONE ROW PER STEP (x, e, y))",
            "Not yet implemented: MATCH expression ROWS are not yet supported.",
        ),
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (x) COLUMNS (x.owner AS o) EXPORT ALL SINGLETONS) AS r",
            "Not yet implemented: MATCH expression EXPORT are not yet supported.",
        ),
        (
            "SELECT * FROM (g MATCH (x) EXPORT ALL SINGLETONS)",
            "Not yet implemented: MATCH expression EXPORT are not yet supported.",
        ),
    ];
    for strict in [false, true] {
        for (query, message) in cases {
            graph_error(contents, mode(strict), query, message);
        }
    }
}

const GPML: &str = include_str!("resources/gpml-paper-example.ion");

/// Asserts that `actual` prints as the PartiQL literal `expected`, as bags: the order of a
/// bag's elements in `expected` does not matter. Line breaks and indentation are ignored.
#[track_caller]
fn assert_rows(actual: String, expected: &str) {
    let flat = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let expected = run_query_over(Value::Missing, mode(true), expected)
        .unwrap_or_else(|e| panic!("expected rows `{expected}` do not evaluate: {e:?}"));
    assert_eq!(flat(&actual), flat(&expected.to_string()));
}

/// The rows of `query` over the GPML paper graph, the same in both modes.
#[track_caller]
fn gpml_rows(query: &str) -> String {
    let permissive = run_graph_query(GPML, mode(false), query).expect("permissive");
    let strict = run_graph_query(GPML, mode(true), query).expect("strict");
    assert_eq!(permissive, strict, "`{query}` differs between modes");
    permissive.to_string()
}

/// Asserts that `strict`, the result of `query` in Strict mode, is the error of a path step
/// that finds no value, as for a property that an element does not have (#874).
#[track_caller]
fn assert_path_step_error(query: &str, strict: Result<Value, Vec<String>>) {
    match strict {
        Ok(rows) => {
            panic!("`{query}` succeeded in Strict mode with {rows}; expected a path step error")
        }
        Err(errors) => assert!(
            errors
                .iter()
                .any(|e| e.starts_with("Illegal State: path step ")),
            "`{query}` failed in Strict mode with {errors:?}; expected a path step error"
        ),
    }
}

/// The rows of `query` over the GPML paper graph in Permissive mode, for a query that reads
/// an absent property. In Strict mode it is an error.
#[track_caller]
fn gpml_rows_absent(query: &str) -> String {
    assert_path_step_error(query, run_graph_query(GPML, mode(true), query));
    run_graph_query(GPML, mode(false), query)
        .expect("permissive")
        .to_string()
}

#[test]
fn graph_table_columns_one_row_per_match() {
    // §7.1: one row per match, with the COLUMNS in order, under the correlation name.
    let all = "<< { 'owner': 'Scott' }, { 'owner': 'Aretha' }, { 'owner': 'Mike' }, \
               { 'owner': 'Jay' }, { 'owner': 'Charles' }, { 'owner': 'Dave' } >>";
    let base = "GRAPH_TABLE (g MATCH (a:Account) COLUMNS (a.owner AS owner))";
    assert_rows(gpml_rows(&format!("SELECT r.owner FROM {base} AS r")), all);
    // §7.1: the correlation name without AS, and a generated one.
    assert_rows(gpml_rows(&format!("SELECT r.owner FROM {base} r")), all);
    assert_rows(gpml_rows(&format!("SELECT owner FROM {base}")), all);
    assert_rows(gpml_rows(&format!("SELECT * FROM {base} AS r")), all);
    // G903: ONE ROW PER MATCH may be written.
    assert_rows(
        gpml_rows(
            "SELECT r.owner FROM GRAPH_TABLE (g MATCH (a:Account) ONE ROW PER MATCH COLUMNS (a.owner AS owner)) AS r"
        ),
        all
    );
}

#[test]
fn graph_table_columns_values() {
    // §7.1 SR 2)j): a property reference names its column; WHERE clauses read element payloads.
    assert_rows(
        gpml_rows(
            "SELECT * FROM GRAPH_TABLE (g MATCH (a:Account WHERE a.owner = 'Jay') -[t:Transfer WHERE t.amount > 9000000]-> (b) \
             COLUMNS (a.owner, t.amount, b.owner AS dest, a.owner || '>' || b.owner AS hop)) AS r"
        ),
        "<< { 'owner': 'Jay', 'amount': 10000000.00, 'dest': 'Dave', 'hop': 'Jay>Dave' } >>"
    );
    // An absent property is MISSING, so the column is left out of the row, and in Strict mode
    // it is an error, as for PartiQL path access. SQL/PGQ §6.5 GR 2)b)i) gives NULL; MISSING
    // is a deliberate deviation.
    assert_rows(
        gpml_rows_absent(
            "SELECT * FROM GRAPH_TABLE (g MATCH (a:Account WHERE a.owner = 'Jay') COLUMNS (a.owner AS o, a.nope AS n)) AS r"
        ),
        "<< { 'o': 'Jay' } >>"
    );
    // §9.11: a match whose columns are all MISSING is still a row (these edges have no payload).
    assert_rows(
        gpml_rows_absent(
            "SELECT * FROM GRAPH_TABLE (g MATCH (a:Account WHERE a.owner = 'Scott') -[e:isLocatedIn]-> (c) COLUMNS (e.since AS since)) AS r"
        ),
        "<< {  } >>"
    );
    // §4.7.5: element variables are not visible outside, and neither is an unknown name. Each
    // reads as MISSING, so in Strict mode a path step on it is an error.
    assert_rows(
        gpml_rows_absent(
            "SELECT r.a FROM GRAPH_TABLE (g MATCH (a:Account WHERE a.owner = 'Scott') COLUMNS (a.owner AS o)) AS r"
        ),
        "<< {  } >>"
    );
    assert_rows(
        gpml_rows_absent(
            "SELECT * FROM GRAPH_TABLE (g MATCH (a:Account WHERE a.owner = 'Scott') COLUMNS (y.name AS n)) AS r"
        ),
        "<< {  } >>"
    );
}

#[test]
fn graph_pattern_where_on_one_node() {
    // §10.4 GR 9)b): the graph pattern WHERE applies when the pattern is one node (#869).
    let jay = "<< { 'o': 'Jay' } >>";
    assert_rows(
        gpml_rows(
            "SELECT * FROM GRAPH_TABLE (g MATCH (x:Account) WHERE x.owner = 'Jay' COLUMNS (x.owner AS o)) AS r",
        ),
        jay,
    );
    assert_rows(
        gpml_rows("SELECT x.owner AS o FROM (g MATCH (x:Account) WHERE x.owner = 'Jay')"),
        jay,
    );
    // The WHERE of a parenthesized path of one node applies too.
    assert_rows(
        gpml_rows(
            "SELECT * FROM GRAPH_TABLE (g MATCH ((x:Account) WHERE x.owner = 'Jay') COLUMNS (x.owner AS o)) AS r",
        ),
        jay,
    );
    // The node's own WHERE and the graph pattern WHERE both apply.
    let mike = "<< { 'o': 'Mike' } >>";
    assert_rows(
        gpml_rows(
            "SELECT * FROM GRAPH_TABLE (g MATCH (x:Account WHERE x.owner <> 'Jay') WHERE x.owner IN ('Jay', 'Mike') \
             COLUMNS (x.owner AS o)) AS r",
        ),
        mike,
    );
    assert_rows(
        gpml_rows(
            "SELECT x.owner AS o FROM (g MATCH (x:Account WHERE x.owner <> 'Jay') WHERE x.owner IN ('Jay', 'Mike'))",
        ),
        mike,
    );
}

#[test]
fn a_graph_match_inside_an_element_where() {
    // The node WHERE of `a` holds a match with WHERE clauses of its own, and the
    // pattern has filtered elements after it. Mike has phone 222 and is in Zembla; Aretha has
    // phone 222 but is in Ankh-Morpork.
    let mike = "<< { 'o': 'Mike' } >>";
    let inner = "a.owner IN (SELECT VALUE b.owner FROM (g MATCH (p:Phone WHERE p.number = '222') \
                 -[h]- (b WHERE b.owner <> 'Jay')))";
    assert_rows(
        gpml_rows(&format!(
            "SELECT * FROM GRAPH_TABLE (g MATCH (a:Account WHERE {inner}) -[l:isLocatedIn WHERE ELEMENT_ID(l) IS NOT NULL]-> \
             (c WHERE c.name = 'Zembla') COLUMNS (a.owner AS o)) AS r"
        )),
        mike,
    );
    assert_rows(
        gpml_rows(&format!(
            "SELECT a.owner AS o FROM (g MATCH (a:Account WHERE {inner}) -[l:isLocatedIn]-> \
             (c WHERE c.name = 'Zembla'))"
        )),
        mike,
    );
}

#[test]
fn graph_table_reads_earlier_from_items() {
    // §7.1 SR 1): the graph expression, the pattern's WHERE and COLUMNS can all read earlier
    // FROM items. An outer name in an element WHERE is not a pattern variable, so it is allowed.
    let graph = decode_ion_text(GPML, Encoding::PartiqlEncodedAsIon).expect("graph decode");
    for strict in [false, true] {
        let rows = run_query_over(
            graph.clone(),
            mode(strict),
            "SELECT r.o, r.want FROM << {'gr': g, 'o': 'Mike'} >> AS t, \
             GRAPH_TABLE (t.gr MATCH (x:Account WHERE x.owner = t.o) COLUMNS (x.owner AS o, t.o AS want)) AS r",
        )
        .expect("query");
        assert_rows(rows.to_string(), "<< { 'o': 'Mike', 'want': 'Mike' } >>");
        let rows = run_query_over(
            graph.clone(),
            mode(strict),
            "SELECT r.amount FROM << {'min': 10000000} >> AS t, \
             GRAPH_TABLE (g MATCH (a:Account WHERE a.owner = 'Jay') -[e:Transfer WHERE e.amount >= t.\"min\"]-> (b) COLUMNS (e.amount AS amount)) AS r",
        )
        .expect("query");
        assert_rows(rows.to_string(), "<< { 'amount': 10000000.00 } >>");
    }
}

#[test]
fn graph_table_null_property_and_payload() {
    // A NULL property stays NULL. A property of a NULL payload is NULL, as a key step on NULL is.
    let graph = Value::from(Graph::from(
        GraphBuilder::new()
            .node(
                "n1",
                ["A"],
                Some(Value::from(tuple![("p", Value::Null), ("q", 1)])),
            )
            .node("n2", ["A"], Some(Value::Null))
            .build()
            .expect("graph"),
    ));
    for strict in [false, true] {
        let rows = run_query_over(
            graph.clone(),
            mode(strict),
            "SELECT * FROM GRAPH_TABLE (g MATCH (x:A) COLUMNS (x.p AS p, x.q AS q)) AS r",
        )
        .expect("query");
        assert_rows(
            rows.to_string(),
            "<< { 'p': NULL, 'q': 1 }, { 'p': NULL, 'q': NULL } >>",
        );
    }
}

#[test]
fn graph_table_property_of_a_payload_that_is_not_a_struct() {
    // A payload that is not a struct has no properties: `x.p` is MISSING, and in Strict mode an
    // error, even under IS MISSING, as path access on a non-struct is elsewhere in PartiQL.
    let graph = Value::from(Graph::from(
        GraphBuilder::new()
            .node("d", ["A"], Some(Value::Integer(4)))
            .build()
            .expect("graph"),
    ));
    for query in [
        "SELECT * FROM GRAPH_TABLE (g MATCH (x:A) COLUMNS (x.p AS p)) AS r",
        "SELECT * FROM GRAPH_TABLE (g MATCH (x:A WHERE x.p IS MISSING) COLUMNS (x.p AS p)) AS r",
    ] {
        let rows = run_query_over(graph.clone(), mode(false), query).expect("query");
        assert_rows(rows.to_string(), "<< {  } >>");
        assert_path_step_error(query, run_query_over(graph.clone(), mode(true), query));
    }
}

#[test]
fn variables_differing_only_in_case_are_one_variable() {
    // Unquoted names ignore case, so `(x) -> (X)` declares `x` once and needs a self loop.
    assert_rows(
        gpml_rows("SELECT * FROM GRAPH_TABLE (g MATCH (x) -> (X) COLUMNS (x.owner AS o)) AS r"),
        "<<  >>",
    );
    // Two variables match edges, so the empty result above comes from the join.
    assert_ne!(
        gpml_rows("SELECT * FROM GRAPH_TABLE (g MATCH (x) -> (y) COLUMNS (x.owner AS o)) AS r"),
        "<<  >>"
    );
    // The same holds in the `(g MATCH ...)` form.
    assert_rows(gpml_rows("SELECT * FROM (g MATCH (x) -> (X))"), "<<  >>");
}

#[test]
fn match_reads_a_graph_from_an_earlier_from_item() {
    // The `(g MATCH ...)` form can match a graph that an earlier FROM item holds.
    let graph = decode_ion_text(GPML, Encoding::PartiqlEncodedAsIon).expect("graph decode");
    for strict in [false, true] {
        let rows = run_query_over(
            graph.clone(),
            mode(strict),
            "SELECT m.x.owner AS owner FROM << {'gr': g} >> AS t, (t.gr MATCH (x:Account WHERE x.owner = 'Mike')) AS m",
        )
        .expect("query");
        assert_rows(rows.to_string(), "<< { 'owner': 'Mike' } >>");
    }
}

const UNLABELED: &str = include_str!("resources/unlabeled-example.ion");

/// The rows of `query` over a graph with unlabeled nodes and edges, the same in both modes.
#[track_caller]
fn unlabeled_rows(query: &str) -> String {
    let permissive = run_graph_query(UNLABELED, mode(false), query).expect("permissive");
    let strict = run_graph_query(UNLABELED, mode(true), query).expect("strict");
    assert_eq!(permissive, strict, "`{query}` differs between modes");
    permissive.to_string()
}

#[test]
fn label_wildcard_needs_a_label() {
    // §9.4 SR 2)b), NOTE 58: `%` matches an element with a label; no label matches every element.
    let nodes = |label: &str| {
        unlabeled_rows(&format!(
            "SELECT VALUE r.n FROM GRAPH_TABLE (g MATCH (x{label}) COLUMNS (x.name AS n)) AS r"
        ))
    };
    assert_rows(nodes(""), "<< 'n1', 'n2', 'n3' >>");
    assert_rows(nodes(":%"), "<< 'n1', 'n3' >>");
    assert_rows(nodes(":!%"), "<< 'n2' >>");
    assert_rows(nodes(" IS % | B"), "<< 'n1', 'n3' >>");
    let edges = |label: &str| {
        unlabeled_rows(&format!(
            "SELECT VALUE r.n FROM GRAPH_TABLE (g MATCH () -[e{label}]- () COLUMNS (e.name AS n)) AS r"
        ))
    };
    assert_rows(edges(":%"), "<< 'e1', 'e1' >>");
    assert_rows(edges(":!%"), "<< 'e3', 'e3', 'e2', 'e2' >>");
    // The `(g MATCH ...)` form follows the same rule.
    assert_rows(
        unlabeled_rows("SELECT VALUE x.name FROM (g MATCH (x:%))"),
        "<< 'n1', 'n3' >>",
    );
}

#[test]
fn element_id_is_the_callers_id() {
    // §6.6, with the type STRING (IV120).
    assert_rows(
        gpml_rows(
            "SELECT VALUE r.id FROM GRAPH_TABLE (g MATCH (a:Account) COLUMNS (ELEMENT_ID(a) AS id)) AS r",
        ),
        "<< 'a1', 'a2', 'a3', 'a4', 'a5', 'a6' >>",
    );
    assert_rows(
        unlabeled_rows(
            "SELECT VALUE r.id FROM GRAPH_TABLE (g MATCH (x) -[e]-> (y) WHERE ELEMENT_ID(x) = 'n1' COLUMNS (ELEMENT_ID(e) AS id)) AS r",
        ),
        "<< 'e1' >>",
    );
}

#[test]
fn is_labeled() {
    // §8.3, with the label expressions of a pattern (§9.4).
    let labeled = |label: &str| {
        gpml_rows(&format!(
            "SELECT VALUE r.n FROM GRAPH_TABLE (g MATCH (x WHERE x IS LABELED {label}) COLUMNS (x.name AS n)) AS r"
        ))
    };
    assert_rows(labeled("City"), "<< 'Ankh-Morpork' >>");
    assert_rows(labeled("City & Country"), "<< 'Ankh-Morpork' >>");
    assert_rows(labeled("Country & !City"), "<< 'Zembla' >>");
    assert_rows(
        labeled("(City | Country)"),
        "<< 'Zembla', 'Ankh-Morpork' >>",
    );
    assert_rows(labeled("Nope"), "<< >>");
    // Label names compare as in a pattern.
    for label in ["city", "\"City\"", "\"city\""] {
        assert_eq!(
            labeled(label),
            gpml_rows(&format!(
                "SELECT VALUE r.n FROM GRAPH_TABLE (g MATCH (x:{label}) COLUMNS (x.name AS n)) AS r"
            )),
            "{label}"
        );
    }
    assert_rows(
        gpml_rows(
            "SELECT r.n, r.city, r.not_city, r.ip FROM GRAPH_TABLE (g MATCH (x:Country) \
             COLUMNS (x.name AS n, x IS LABELED City AS city, x IS NOT LABELED City AS not_city, \
             x IS LABELED City | IP AS ip)) AS r",
        ),
        "<< { 'n': 'Zembla', 'city': false, 'not_city': true, 'ip': false }, \
            { 'n': 'Ankh-Morpork', 'city': true, 'not_city': false, 'ip': true } >>",
    );
    // §9.4 NOTE 58: `%` needs a label.
    assert_rows(
        unlabeled_rows(
            "SELECT r.n, r.l, r.u FROM GRAPH_TABLE (g MATCH (x) \
             COLUMNS (x.name AS n, x IS LABELED % AS l, x IS LABELED !% AS u)) AS r",
        ),
        "<< { 'n': 'n1', 'l': true, 'u': false }, { 'n': 'n2', 'l': false, 'u': true }, \
            { 'n': 'n3', 'l': true, 'u': false } >>",
    );
    assert_rows(
        unlabeled_rows(
            "SELECT VALUE r.n FROM GRAPH_TABLE (g MATCH () -[e WHERE e IS LABELED %]-> () COLUMNS (e.name AS n)) AS r",
        ),
        "<< 'e1' >>",
    );
}

#[test]
fn same_and_all_different() {
    // §8.5 and §8.6. Under REPEATABLE ELEMENTS, the default match mode, a match may revisit an element; names are
    // unique, so comparing them is the oracle. A node is never the same element as an edge.
    let pattern = "(x) -[e]- (y) -[f]- (z)";
    let pairs = [
        ("SAME(x, z)", "x.name = z.name"),
        ("SAME(e, f)", "e.name = f.name"),
        (
            "ALL_DIFFERENT(x, y, z)",
            "x.name <> y.name AND y.name <> z.name AND x.name <> z.name",
        ),
        ("ALL_DIFFERENT(e, f, x)", "e.name <> f.name"),
        ("SAME(x, e, z)", "false"),
        (
            "ALL_DIFFERENT(x, e, y, f, z)",
            "x.name <> y.name AND y.name <> z.name AND x.name <> z.name AND e.name <> f.name",
        ),
    ];
    for (call, oracle) in pairs {
        let q = |cond: &str| {
            unlabeled_rows(&format!(
                "SELECT r.x, r.e, r.y, r.f, r.z FROM GRAPH_TABLE (g MATCH {pattern} WHERE {cond} \
                 COLUMNS (x.name AS x, e.name AS e, y.name AS y, f.name AS f, z.name AS z)) AS r"
            ))
        };
        assert_eq!(q(call), q(oracle), "{call}");
    }
    // At least one match revisits a node, so the comparisons are not vacuous.
    assert_ne!(
        unlabeled_rows(&format!(
            "SELECT VALUE 1 FROM GRAPH_TABLE (g MATCH {pattern} WHERE SAME(x, z) COLUMNS (x.name AS n))"
        )),
        "<<>>"
    );
}

#[test]
fn property_exists() {
    // §8.8 GR 2)b): the element has the property, whatever its value.
    assert_rows(
        gpml_rows(
            "SELECT VALUE r FROM GRAPH_TABLE (g MATCH (a:Account WHERE a.owner = 'Scott') \
             COLUMNS (PROPERTY_EXISTS(a, owner) AS o, PROPERTY_EXISTS(a, OWNER) AS u, \
             PROPERTY_EXISTS(a, \"Owner\") AS q, PROPERTY_EXISTS(a, name) AS n)) AS r",
        ),
        "<< { 'o': true, 'u': true, 'q': false, 'n': false } >>",
    );
    // An edge with no payload has no properties.
    assert_rows(
        gpml_rows(
            "SELECT VALUE r.p FROM GRAPH_TABLE (g MATCH (a:Account WHERE a.owner = 'Scott') -[e:isLocatedIn]-> (c) \
             COLUMNS (PROPERTY_EXISTS(e, name) AS p)) AS r",
        ),
        "<< false >>",
    );
    // A NULL property exists.
    assert_rows(
        unlabeled_rows(
            "SELECT VALUE r.n FROM GRAPH_TABLE (g MATCH (x WHERE PROPERTY_EXISTS(x, nothing)) COLUMNS (x.name AS n)) AS r",
        ),
        "<< 'n2' >>",
    );
}

#[test]
fn element_function_errors() {
    let outside_graph_table = |name: &str| {
        format!("{name} needs element variables, so it is only allowed inside GRAPH_TABLE: write `GRAPH_TABLE (g MATCH ... COLUMNS (...))`")
    };
    let cases = [
        // The (g MATCH ...) form binds payloads, not elements.
        (
            "SELECT * FROM (g MATCH (x WHERE ELEMENT_ID(x) = 'a1'))".to_string(),
            outside_graph_table("ELEMENT_ID"),
        ),
        (
            "SELECT * FROM (g MATCH (x) -> (y) WHERE x IS LABELED Account)".to_string(),
            outside_graph_table("IS LABELED"),
        ),
        // Outside any graph match.
        ("SELECT ELEMENT_ID(t) FROM << 1 >> AS t".to_string(), outside_graph_table("ELEMENT_ID")),
        ("SELECT SAME(a, b) FROM << 1 >> AS a, << 2 >> AS b".to_string(), outside_graph_table("SAME")),
        (
            "SELECT * FROM << {'x': 1} >> AS t WHERE t IS LABELED A".to_string(),
            outside_graph_table("IS LABELED"),
        ),
        // §10.10: an argument is an element variable.
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (x) COLUMNS (ELEMENT_ID(x.owner) AS i)) AS r".to_string(),
            "argument 1 of ELEMENT_ID must be an element variable, such as `x`, but it is a path".to_string(),
        ),
        (
            "SELECT * FROM << 1 >> AS t, GRAPH_TABLE (g MATCH (x) COLUMNS (SAME(x, t) AS s)) AS r".to_string(),
            "argument 2 of SAME must be an element variable, such as `x`, but it is `t`, which the pattern does not declare".to_string(),
        ),
        // §8.5, §8.6: two or more arguments.
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (x) COLUMNS (SAME(x) AS s)) AS r".to_string(),
            "Syntax Error: SAME needs at least two element variables at `(b48..b55)`".to_string(),
        ),
        // §6.6 SR 1: a single element.
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (a) -[e]->{1,2} (b) COLUMNS (ELEMENT_ID(e) AS i)) AS r".to_string(),
            "argument 1 of ELEMENT_ID must be a single element, but `e` is declared under a quantifier and binds a list here".to_string(),
        ),
    ];
    for strict in [false, true] {
        for (query, message) in &cases {
            graph_error(GPML, mode(strict), query, message);
        }
    }
}

/// Asserts that `query` and `oracle` give the same rows over the GPML paper graph, in both
/// modes.
#[track_caller]
fn same_rows(query: &str, oracle: &str) {
    assert_eq!(
        gpml_rows(query),
        gpml_rows(oracle),
        "`{query}` vs `{oracle}`"
    );
}

#[test]
fn consecutive_node_patterns_bind_one_node() {
    // §4.7.3 NOTE 17: two consecutive node patterns bind the same node, with both labels and
    // both WHERE clauses. Before, these panicked.
    let one = "SELECT x.owner AS o FROM (g MATCH (x:Account) -[e:Transfer]-> (y))";
    same_rows(
        "SELECT x.owner AS o FROM (g MATCH (x:Account)() -[e:Transfer]-> (y))",
        one,
    );
    same_rows(
        "SELECT x.owner AS o FROM (g MATCH ()(x:Account) -[e:Transfer]-> (y))",
        one,
    );
    same_rows(
        "SELECT x.owner AS o FROM (g MATCH (x)(x:Account) -[e:Transfer]-> (y))",
        one,
    );
    same_rows(
        "SELECT x.owner AS o FROM (g MATCH (x:Account) -[e:Transfer]-> (y)(WHERE y.owner = 'Mike'))",
        "SELECT x.owner AS o FROM (g MATCH (x:Account) -[e:Transfer]-> (y:Account WHERE y.owner = 'Mike'))",
    );
    assert_rows(
        gpml_rows("SELECT VALUE x.name FROM (g MATCH (x:Country)(:City))"),
        "<< 'Ankh-Morpork' >>",
    );
}

#[test]
fn consecutive_edge_patterns_have_a_node_between() {
    // §4.7.3 NOTE 17, G047: an implicit node between two edge patterns. Before, this panicked.
    same_rows(
        "SELECT x.owner AS a, z.owner AS b FROM (g MATCH (x) -[:Transfer]-> -[:Transfer]-> (z))",
        "SELECT x.owner AS a, z.owner AS b FROM (g MATCH (x) -[:Transfer]-> () -[:Transfer]-> (z))",
    );
}

#[test]
fn parenthesized_paths_join_their_neighbors() {
    // A parenthesized path after an edge starts at that edge's end. Before, debug builds
    // panicked and release builds dropped the parenthesized part.
    let path = "SELECT x.owner AS a, z.owner AS c FROM (g MATCH (x) -[e:Transfer]-> (y) -[f:Transfer]-> (z) WHERE x.owner = 'Scott')";
    same_rows(
        "SELECT x.owner AS a, z.owner AS c FROM (g MATCH (x) -[e:Transfer]-> ((y) -[f:Transfer]-> (z)) WHERE x.owner = 'Scott')",
        path,
    );
    same_rows(
        "SELECT x.owner AS a, z.owner AS c FROM (g MATCH (x)(() -[e:Transfer]-> (y2) -[f:Transfer]-> (z)) WHERE x.owner = 'Scott')",
        "SELECT x.owner AS a, z.owner AS c FROM (g MATCH (x) -[e:Transfer]-> (y2) -[f:Transfer]-> (z) WHERE x.owner = 'Scott')",
    )
}

#[test]
fn a_filtered_parenthesized_path_keeps_every_part() {
    // The WHERE of a parenthesized path applies to all of it. Before, release builds dropped
    // all but its first part.
    same_rows(
        "SELECT x.owner AS a, z.owner AS c FROM (g MATCH ((x) -[e:Transfer]-> ((y) -[f:Transfer]-> (z)) WHERE x.owner = 'Scott'))",
        "SELECT x.owner AS a, z.owner AS c FROM (g MATCH (x) -[e:Transfer]-> (y) -[f:Transfer]-> (z) WHERE x.owner = 'Scott')",
    );
    // Its own inner WHERE is kept too.
    same_rows(
        "SELECT x.owner AS a, z.owner AS c FROM (g MATCH (((x) -[e:Transfer]-> (y) WHERE y.owner = 'Mike') -[f:Transfer]-> (z) WHERE x.owner = 'Scott'))",
        "SELECT x.owner AS a, z.owner AS c FROM (g MATCH (x) -[e:Transfer]-> (y) -[f:Transfer]-> (z) WHERE x.owner = 'Scott' AND y.owner = 'Mike')",
    );
}

#[test]
fn path_shape_errors() {
    let adjacent = |a: &str, b: &str| {
        format!("Not yet implemented: two node patterns next to each other, here `{a}` and `{b}` (SQL/PGQ feature G046); put an edge pattern between them, or use one variable")
    };
    let cases = [
        ("SELECT * FROM (g MATCH (a)(b))", adjacent("a", "b")),
        (
            "SELECT * FROM (g MATCH (a) -[e]-> (b)(c))",
            adjacent("b", "c"),
        ),
        (
            "SELECT * FROM (g MATCH (a)((b) -[f]-> (c)))",
            adjacent("a", "b"),
        ),
        (
            "SELECT * FROM (g MATCH ((a)((b) -[f]-> (c)) WHERE a.owner = 'Scott'))",
            adjacent("a", "b"),
        ),
    ];
    for strict in [false, true] {
        for (query, message) in &cases {
            graph_error(GPML, mode(strict), query, message);
        }
    }
}

#[test]
fn a_variable_under_a_quantifier_cannot_join_path_patterns() {
    // §10.4 SR 3: a variable two path patterns share must be a single element in each.
    let message = "variable `e` joins path patterns 1 and 2, so it must be a single element in each, but path pattern 1 declares it under a quantifier";
    for strict in [false, true] {
        graph_error(
            GPML,
            mode(strict),
            "SELECT * FROM GRAPH_TABLE (g MATCH (a) -[e]->{1,3} (b), (c) -[e]-> (d) COLUMNS (a.owner AS o)) AS r",
            message,
        );
    }
}

#[test]
fn a_node_and_an_edge_cannot_share_a_name() {
    // §10.4 SR 5, in both forms. Before, `(x) -[x]-> (y)` returned rows binding `x` to a node.
    let clash = "variable `x` is declared as a node and as an edge: give the node variable and the edge variable different names";
    for strict in [false, true] {
        graph_error(
            GPML,
            mode(strict),
            "SELECT * FROM (g MATCH (x) -[x]-> (y))",
            clash,
        );
        graph_error(
            GPML,
            mode(strict),
            "SELECT * FROM GRAPH_TABLE (g MATCH (x) -[x]-> (y) COLUMNS (y.owner AS o)) AS r",
            clash,
        );
    }
    // Another graph pattern, at another depth, may use the name for the other kind.
    assert_rows(
        gpml_rows(
            "SELECT r.c FROM GRAPH_TABLE (g MATCH (x:Account WHERE x.owner = 'Scott') COLUMNS (x.owner AS c)) AS r, \
             GRAPH_TABLE (g MATCH () -[x:isLocatedIn]-> () COLUMNS (1 AS d)) AS s",
        ),
        "<< { 'c': 'Scott' }, { 'c': 'Scott' }, { 'c': 'Scott' }, { 'c': 'Scott' }, { 'c': 'Scott' } >>",
    );
    assert_rows(
        gpml_rows(
            "SELECT VALUE r.c FROM GRAPH_TABLE (g MATCH (x:Account WHERE x.owner = 'Scott') \
             COLUMNS ((SELECT VALUE COUNT(*) FROM GRAPH_TABLE (g MATCH () -[x:isLocatedIn]-> () COLUMNS (1 AS d)) AS s) AS c)) AS r",
        ),
        "<< << 5 >> >>",
    );
}

/// The number of rows `query` gives over the GPML paper graph, the same in both modes.
#[track_caller]
fn gpml_count(query: &str) -> usize {
    let permissive = run_graph_query(GPML, mode(false), query).expect("permissive");
    let strict = run_graph_query(GPML, mode(true), query).expect("strict");
    assert_eq!(permissive, strict, "`{query}` differs between modes");
    match permissive {
        Value::Bag(b) => b.len(),
        other => panic!("`{query}` gave {other}"),
    }
}

#[test]
fn path_patterns_join_on_shared_variables() {
    // §4.7.6: each path pattern is matched on its own, and the results are joined on the
    // variables they share.
    let path = "SELECT d.owner AS d, s.owner AS s FROM (g MATCH (d:Account) -[:Transfer]-> (f) -[:Transfer]-> (s))";
    same_rows(
        "SELECT d.owner AS d, s.owner AS s FROM (g MATCH (d:Account) -[:Transfer]-> (f), (f) -[:Transfer]-> (s))",
        path,
    );
    assert_eq!(gpml_count(path), 11);
    same_rows(
        "SELECT r.d, r.s FROM GRAPH_TABLE (g MATCH (d:Account) -[:Transfer]-> (f), (f) -[:Transfer]-> (s) COLUMNS (d.owner AS d, s.owner AS s)) AS r",
        "SELECT r.d, r.s FROM GRAPH_TABLE (g MATCH (d:Account) -[:Transfer]-> (f) -[:Transfer]-> (s) COLUMNS (d.owner AS d, s.owner AS s)) AS r",
    );
    // A shared edge variable: the same edge in both, so the same ends.
    assert_eq!(
        gpml_count("SELECT * FROM (g MATCH (a) -[e:Transfer]-> (b), (c) -[e]-> (d) WHERE a.owner = c.owner AND b.owner = d.owner)"),
        8
    );
    assert_eq!(
        gpml_count("SELECT * FROM (g MATCH (a) -[e:Transfer]-> (b), (c) -[e]-> (d))"),
        8
    );
    // A variable in three path patterns, and a variable shared by two of them.
    same_rows(
        "SELECT a.owner AS a FROM (g MATCH (a) -[:Transfer]-> (b), (a) -[:isLocatedIn]-> (c), (a) -[:hasPhone]- (p), (b) -[:hasPhone]- (q))",
        "SELECT a.owner AS a FROM (g MATCH (p) -[:hasPhone]- (a) -[:Transfer]-> (b) -[:hasPhone]- (q), (a) -[:isLocatedIn]-> (c))",
    );
    // Both labels apply to a shared node.
    assert_rows(
        gpml_rows("SELECT VALUE x.name FROM (g MATCH (x:City), (x:Country))"),
        "<< 'Ankh-Morpork' >>",
    );
    same_rows(
        "SELECT x.owner AS o FROM (g MATCH (x:Account), (x))",
        "SELECT x.owner AS o FROM (g MATCH (x:Account))",
    );
}

#[test]
fn path_patterns_with_no_shared_variable_cross() {
    // §4.7.6: with no shared variable, the result is the cross product.
    assert_eq!(
        gpml_count("SELECT * FROM (g MATCH (a:Account), (c:City))"),
        6
    );
    assert_eq!(
        gpml_count("SELECT * FROM (g MATCH (a:Account), (c:Country))"),
        12
    );
    assert_eq!(
        gpml_count("SELECT * FROM (g MATCH (a:Account), () -[:Transfer]-> ())"),
        48
    );
}

#[test]
fn the_graph_pattern_where_sees_every_variable() {
    // §10.4 GR 9b: the graph pattern's WHERE applies to the joined match.
    assert_rows(
        gpml_rows(
            "SELECT r.a, r.c FROM GRAPH_TABLE (g MATCH (a:Account) -[:Transfer]-> (b), (b) -[:Transfer]-> (c), \
             (c) -[:Transfer]-> (d) WHERE a.owner = d.owner COLUMNS (a.owner AS a, d.owner AS c)) AS r",
        ),
        "<< { 'a': 'Charles', 'c': 'Charles' }, { 'a': 'Scott', 'c': 'Scott' }, { 'a': 'Mike', 'c': 'Mike' } >>",
    );
    // Element functions across path patterns.
    assert_eq!(
        gpml_count("SELECT * FROM GRAPH_TABLE (g MATCH (a:Account), (b:Account) WHERE SAME(a, b) COLUMNS (a.owner AS a)) AS r"),
        6
    );
    assert_eq!(
        gpml_count("SELECT * FROM GRAPH_TABLE (g MATCH (a:Account), (b:Account) WHERE ALL_DIFFERENT(a, b) COLUMNS (a.owner AS a)) AS r"),
        30
    );
}

#[test]
fn an_element_where_reads_another_path_pattern() {
    // §10.4 GR 9a: an element WHERE is tested with the joined binding.
    for query in [
        "SELECT * FROM (g MATCH (a:Account WHERE a.owner = 'Scott'), (b:Account WHERE b.owner = a.owner))",
        "SELECT * FROM (g MATCH (a:Account WHERE a.owner = 'Scott'), (b:Account) WHERE b.owner = a.owner)",
    ] {
        assert_eq!(gpml_count(query), 1);
    }
}

#[test]
fn a_lateral_graph_table_with_two_path_patterns() {
    assert_rows(
        gpml_rows(
            "SELECT t.o, r.c FROM << {'o': 'Scott'}, {'o': 'Dave'} >> AS t, \
             GRAPH_TABLE (g MATCH (a:Account WHERE a.owner = t.o) -[:Transfer]-> (b), (b) -[:isLocatedIn]-> (c) \
             COLUMNS (c.name AS c)) AS r",
        ),
        "<< { 'o': 'Scott', 'c': 'Zembla' }, { 'o': 'Dave', 'c': 'Zembla' }, { 'o': 'Dave', 'c': 'Zembla' } >>",
    );
}

#[test]
fn different_edges() {
    // §10.4 GR 4 and 8, NOTE 123: no edge is bound at two positions of a match.
    let transfers = 8;
    assert_eq!(
        gpml_count("SELECT * FROM (g MATCH DIFFERENT EDGES () -[e:Transfer]-> (), () -[e]-> ())"),
        0
    );
    assert_eq!(
        gpml_count(
            "SELECT * FROM (g MATCH REPEATABLE ELEMENTS () -[e:Transfer]-> (), () -[e]-> ())"
        ),
        transfers
    );
    assert_eq!(
        gpml_count("SELECT * FROM (g MATCH () -[e:Transfer]-> (), () -[e]-> ())"),
        transfers
    );
    assert_eq!(
        gpml_count(
            "SELECT * FROM (g MATCH DIFFERENT EDGES () -[e:Transfer]-> (), () -[f:Transfer]-> ())"
        ),
        transfers * (transfers - 1)
    );
    assert_eq!(
        gpml_count("SELECT * FROM (g MATCH () -[e:Transfer]-> (), () -[f:Transfer]-> ())"),
        transfers * transfers
    );
    // Anonymous edges count too: an undirected path that goes back over its edge.
    let back_and_forth = "(a:Account) -[:hasPhone]- (p) -[:hasPhone]- (b:Account)";
    let all = gpml_count(&format!("SELECT * FROM (g MATCH {back_and_forth})"));
    let different = gpml_count(&format!(
        "SELECT * FROM (g MATCH DIFFERENT EDGES {back_and_forth})"
    ));
    assert_eq!(
        all - different,
        6,
        "each account goes back over its own phone edge"
    );
    assert_eq!(
        gpml_count(&format!(
            "SELECT * FROM (g MATCH {back_and_forth} WHERE a.owner <> b.owner)"
        )),
        different
    );
}

/// Runs `query` over the GPML paper graph with `max_graph_bindings` set to `limit`.
fn run_with_limit(mode: EvaluationMode, query: &str, limit: usize) -> Result<Value, Vec<String>> {
    use partiql_catalog::context::SystemContext;
    use partiql_eval::eval::BasicContext;
    use partiql_value::DateTime;
    let graph = decode_ion_text(GPML, Encoding::PartiqlEncodedAsIon).expect("graph decode");
    let errors = |e: &dyn std::fmt::Debug| vec![format!("{e:?}")];
    let parsed = parse(query).map_err(|e| errors(&e.errors))?;
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let lowered = lower(&catalog, &parsed).map_err(|e| errors(&e.errors))?;
    let plan = compile(mode, &catalog, lowered).map_err(|e| errors(&e.errors))?;
    let sys = SystemContext {
        now: DateTime::from_system_now_utc(),
    };
    let ctx = BasicContext::new(tuple![("g", graph)].into(), sys).with_max_graph_bindings(limit);
    plan.execute(&ctx)
        .map(|r| r.result)
        .map_err(|e| e.errors.iter().map(|e| e.to_string()).collect())
}

#[test]
fn the_graph_binding_limit_is_fatal_in_both_modes() {
    // Past max_graph_bindings, the query stops with an error, also in PERMISSIVE mode. Each
    // of the three path patterns costs 6 nodes tested, those with the label, and 6 paths, the
    // cross product of the first two 36 rows of width 3, past a limit of 80, and all of it
    // 36 + 108 + 648 = 792.
    let query = "SELECT * FROM (g MATCH (a:Account), (b:Account), (c:Account))";
    let limited = |pattern: usize, limit: usize| {
        vec![format!("the query's graph matching passed its limit of {limit} units of work (max_graph_bindings) at path pattern {pattern} of 3")]
    };
    for strict in [false, true] {
        assert_eq!(run_with_limit(mode(strict), query, 80), Err(limited(2, 80)));
        assert_eq!(run_with_limit(mode(strict), query, 30), Err(limited(3, 30)));
        let rows = run_with_limit(mode(strict), query, 792).expect("within the limit");
        assert!(matches!(rows, Value::Bag(b) if b.len() == 216));
        // `usize::MAX` is in effect no limit; `0` allows no work.
        assert!(run_with_limit(mode(strict), query, usize::MAX).is_ok());
        assert_eq!(run_with_limit(mode(strict), query, 0), Err(limited(1, 0)));
    }
    // Inside a subquery, through the subquery's own context.
    assert_eq!(
        run_with_limit(
            mode(false),
            "SELECT VALUE (SELECT VALUE COUNT(*) FROM (g MATCH (a:Account), (b:Account), (c:Account))) FROM << 1 >>",
            80,
        ),
        Err(limited(2, 80))
    );
    // One budget covers the query: a lateral match spends it across the outer rows. Each row
    // costs 2 * 12 for its patterns and 36 rows of width 2, so three rows cost 288.
    let lateral = "SELECT * FROM << 1, 2, 3 >> AS t, (g MATCH (a:Account), (b:Account))";
    assert!(run_with_limit(mode(false), lateral, 288).is_ok());
    assert_eq!(
        run_with_limit(mode(false), lateral, 287),
        Err(vec![
            "the query's graph matching passed its limit of 287 units of work (max_graph_bindings) at path pattern 2 of 2"
                .to_string()
        ])
    );
    assert!(run_with_limit(mode(false), lateral, 96).is_err());
    // So does a match in a subquery, evaluated once per outer row.
    let nested = "SELECT VALUE (SELECT VALUE COUNT(*) FROM (g MATCH (a:Account), (b:Account))) FROM << 1, 2, 3 >>";
    for strict in [false, true] {
        assert!(run_with_limit(mode(strict), nested, 288).is_ok());
        assert!(run_with_limit(mode(strict), nested, 287).is_err());
    }
    // Path expansion and hash joins stop partway in PERMISSIVE mode too.
    for (query, pattern, patterns) in [
        (
            "SELECT * FROM (g MATCH (a) -[:Transfer]-> (b) -[:Transfer]-> (c))",
            1,
            1,
        ),
        (
            "SELECT * FROM (g MATCH (a) -[:Transfer]-> (b), (b) -[:Transfer]-> (c))",
            2,
            2,
        ),
    ] {
        assert_eq!(
            run_with_limit(mode(false), query, 45),
            Err(vec![format!("the query's graph matching passed its limit of 45 units of work (max_graph_bindings) at path pattern {pattern} of {patterns}")]),
            "{query}"
        );
    }
}

/// A graph with a directed edge, an undirected edge, and a directed and an undirected
/// self-loop, all with ids for names.
fn edge_kinds() -> partiql_value::SimpleGraph {
    use partiql_value::EdgeDirection::{Directed, Undirected};
    let none = Vec::<String>::new;
    let id = |s: &str| Some(Value::from(tuple![("id", s)]));
    GraphBuilder::new()
        .node("a", none(), id("a"))
        .node("b", none(), id("b"))
        .edge("ab", "a", "b", none(), id("ab"), Directed)
        .edge("ba", "b", "a", none(), id("ba"), Undirected)
        .edge("aa", "a", "a", none(), id("aa"), Directed)
        .edge("bb", "b", "b", none(), id("bb"), Undirected)
        .build()
        .expect("graph")
}

/// The rows of `query` over the graph `graph` builds, the same in both modes.
#[track_caller]
fn rows_over(graph: impl Fn() -> partiql_value::SimpleGraph, query: &str) -> String {
    let value = || Value::from(Graph::from(graph()));
    let permissive = run_query_over(value(), mode(false), query).expect("permissive");
    let strict = run_query_over(value(), mode(true), query).expect("strict");
    assert_eq!(permissive, strict, "`{query}` differs between modes");
    permissive.to_string()
}

/// The rows of `query` over the graph `graph` builds in Permissive mode, for a query that
/// reads an absent property. In Strict mode it is an error.
#[track_caller]
fn rows_over_absent(graph: impl Fn() -> partiql_value::SimpleGraph, query: &str) -> String {
    let value = || Value::from(Graph::from(graph()));
    assert_path_step_error(query, run_query_over(value(), mode(true), query));
    run_query_over(value(), mode(false), query)
        .expect("permissive")
        .to_string()
}

#[test]
fn is_directed_is_source_of_is_destination_of() {
    // §8.2 and §8.4, on a directed edge, an undirected edge and self-loops of each kind, in
    // COLUMNS. An undirected edge has no source or destination; a directed self-loop has its
    // node as both (NOTE 14).
    let g = edge_kinds;
    let columns = "e IS DIRECTED AS d, e IS NOT DIRECTED AS nd, x IS SOURCE OF e AS s, \
                   x IS NOT SOURCE OF e AS ns, x IS DESTINATION OF e AS t, y IS DESTINATION OF e AS yt";
    assert_rows(
        rows_over(
            g,
            &format!("SELECT VALUE r FROM GRAPH_TABLE (g MATCH (x) -[e]-> (y) COLUMNS (e.id AS e, {columns})) AS r"),
        ),
        "<< { 'e': 'ab', 'd': true, 'nd': false, 's': true, 'ns': false, 't': false, 'yt': true }, \
            { 'e': 'aa', 'd': true, 'nd': false, 's': true, 'ns': false, 't': true, 'yt': true } >>",
    );
    assert_rows(
        rows_over(
            g,
            &format!("SELECT VALUE r FROM GRAPH_TABLE (g MATCH (x) ~[e]~ (y) COLUMNS (e.id AS e, {columns})) AS r"),
        ),
        "<< { 'e': 'ba', 'd': false, 'nd': true, 's': false, 'ns': true, 't': false, 'yt': false }, \
            { 'e': 'ba', 'd': false, 'nd': true, 's': false, 'ns': true, 't': false, 'yt': false }, \
            { 'e': 'bb', 'd': false, 'nd': true, 's': false, 'ns': true, 't': false, 'yt': false } >>",
    );
    assert_rows(
        rows_over(
            g,
            "SELECT VALUE r FROM GRAPH_TABLE (g MATCH (x) -[e]-> (y) COLUMNS (e.id AS e, x IS NOT DESTINATION OF e AS nt)) AS r",
        ),
        "<< { 'e': 'ab', 'nt': true }, { 'e': 'aa', 'nt': false } >>",
    );
    // In a pattern WHERE.
    assert_rows(
        rows_over(
            g,
            "SELECT VALUE r.e FROM GRAPH_TABLE (g MATCH (x) -[e WHERE e IS DIRECTED]- (y) WHERE x IS DESTINATION OF e COLUMNS (e.id AS e)) AS r",
        ),
        "<< 'ab', 'aa' >>",
    );
}

#[test]
fn edge_predicate_errors() {
    let cases = [
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (a) -[e]-> (b) COLUMNS (a IS DIRECTED AS d)) AS r",
            "argument 1 of IS DIRECTED must be an edge variable, but `a` is a node variable",
        ),
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (a) -[e]-> (b) COLUMNS (e IS SOURCE OF e AS s)) AS r",
            "argument 1 of IS SOURCE OF must be a node variable, but `e` is an edge variable",
        ),
        (
            "SELECT * FROM (g MATCH (a) -[e]-> (b) WHERE a IS DESTINATION OF e)",
            "IS DESTINATION OF needs element variables, so it is only allowed inside GRAPH_TABLE: write `GRAPH_TABLE (g MATCH ... COLUMNS (...))`",
        ),
    ];
    for strict in [false, true] {
        for (query, message) in cases {
            graph_error(GPML, mode(strict), query, message);
        }
    }
}

#[test]
fn a_plan_runs_again_after_it_passed_the_limit() {
    // The limit belongs to one evaluation: the same plan, run again with a higher limit,
    // gives its rows.
    use partiql_catalog::context::SystemContext;
    use partiql_eval::eval::BasicContext;
    use partiql_value::DateTime;
    let query = "SELECT * FROM (g MATCH (a:Account), (b:Account), (c:Account))";
    let parsed = parse(query).expect("parse");
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let limited = vec![
        "the query's graph matching passed its limit of 80 units of work (max_graph_bindings) at path pattern 2 of 3"
            .to_string(),
    ];
    for strict in [false, true] {
        let lowered = lower(&catalog, &parsed).expect("lower");
        let plan = compile(mode(strict), &catalog, lowered).expect("compile");
        let run = |limit: usize| {
            let graph = decode_ion_text(GPML, Encoding::PartiqlEncodedAsIon).expect("graph decode");
            let sys = SystemContext {
                now: DateTime::from_system_now_utc(),
            };
            let ctx =
                BasicContext::new(tuple![("g", graph)].into(), sys).with_max_graph_bindings(limit);
            plan.execute(&ctx)
                .map(|r| r.result)
                .map_err(|e| e.errors.iter().map(|e| e.to_string()).collect::<Vec<_>>())
        };
        assert_eq!(run(80), Err(limited.clone()));
        assert!(matches!(run(1_000), Ok(Value::Bag(b)) if b.len() == 216));
        assert_eq!(run(80), Err(limited.clone()));
    }
}

#[test]
fn path_modes_on_one_edge() {
    // §4.7.7: on a single edge, ACYCLIC drops a self-loop, which repeats its node; SIMPLE
    // keeps it, as its first and last node; TRAIL keeps it, as it repeats no edge.
    let count = |prefix: &str| {
        let rows = rows_over(
            edge_kinds,
            &format!("SELECT VALUE e.id FROM (g MATCH {prefix} (x) -[e]-> (y))"),
        );
        let ids = rows.matches('\'').count() / 2;
        let bag = run_query_over(
            Value::from(Graph::from(edge_kinds())),
            mode(false),
            &format!("SELECT VALUE e.id FROM (g MATCH {prefix} (x) -[e]-> (y))"),
        )
        .expect("rows");
        let Value::Bag(bag) = bag else {
            panic!("expected a bag")
        };
        assert_eq!(bag.len(), ids, "`{prefix}`: one row per edge id");
        bag.len()
    };
    assert_eq!(count(""), 2);
    assert_eq!(count("WALK"), 2);
    assert_eq!(count("TRAIL"), 2);
    assert_eq!(count("SIMPLE"), 2);
    assert_eq!(count("ACYCLIC"), 1);
}

/// A graph of `nodes` and directed `edges` `(id, from, to)`, each element with the payload
/// `{'id': id}`, and no labels.
fn graph_of(nodes: &[&str], edges: &[(&str, &str, &str)]) -> partiql_value::SimpleGraph {
    let none = Vec::<String>::new;
    let id = |s: &str| Some(Value::from(tuple![("id", s)]));
    let mut g = GraphBuilder::new();
    for n in nodes {
        g = g.node(*n, none(), id(n));
    }
    for (e, from, to) in edges {
        g = g.edge(
            *e,
            *from,
            *to,
            none(),
            id(e),
            partiql_value::EdgeDirection::Directed,
        );
    }
    g.build().expect("graph")
}

/// The ids of `b` for each match of `pattern` over the GPML paper graph, from Scott's account.
fn transfers_from_scott(pattern: &str) -> String {
    gpml_rows(&format!(
        "SELECT VALUE ELEMENT_ID_b FROM GRAPH_TABLE (g MATCH {pattern} COLUMNS (ELEMENT_ID(b) AS ELEMENT_ID_b)) AS r"
    ))
}

#[test]
fn a_path_mode_on_a_part_applies_to_that_part() {
    // §4.7.7, G049: on one edge, TRAIL restricts nothing, so the path with an inner TRAIL has
    // the matches of the path without it.
    let plain = gpml_rows("SELECT * FROM (g MATCH (a) -[e]-> (b) -[f]-> (c))");
    for pattern in [
        "(TRAIL (a) -[e]-> (b)) -[f]-> (c)",
        "(a) -[e]-> (TRAIL (b) -[f]-> (c))",
    ] {
        assert_eq!(
            gpml_rows(&format!("SELECT * FROM (g MATCH {pattern})")),
            plain,
            "`{pattern}`"
        );
    }
}

#[test]
fn quantified_edges() {
    // §10.7, G036: a quantified edge repeats `(() -[e]-> ())`; neighboring repetitions share a
    // node. From Scott (a1): t1 to a3, then t2 to a2 or t7 to a5, then t3 to a4 or t8 to a1.
    let scott = "(a:Account WHERE a.owner = 'Scott')";
    let cases = [
        ("-[e:Transfer]->{1,3}", "<<'a1', 'a2', 'a3', 'a4', 'a5'>>"),
        ("-[e:Transfer]->{2}", "<<'a2', 'a5'>>"),
        // `{,n}` is `{0,n}`: zero repetitions bind `a` and `b` to one node.
        ("-[e:Transfer]->{,1}", "<<'a1', 'a3'>>"),
        ("-[:Transfer]->{1,1}", "<<'a3'>>"),
    ];
    for (edge, expected) in cases {
        assert_rows(
            transfers_from_scott(&format!("{scott} {edge} (b)")),
            expected,
        );
    }
}

#[test]
fn zero_repetitions_join_the_nodes_around_a_quantifier() {
    // §9.6 GR 16b: with no edge between them, the nodes on both sides of a quantifier are one
    // node, so both node patterns' labels apply to it.
    let none = Vec::<String>::new;
    let g = || {
        GraphBuilder::new()
            .node("x", ["A", "B"], None)
            .node("y", ["A"], None)
            .edge(
                "xy",
                "x",
                "y",
                none(),
                None,
                partiql_value::EdgeDirection::Directed,
            )
            .build()
            .expect("graph")
    };
    assert_rows(
        rows_over(
            g,
            "SELECT VALUE [ELEMENT_ID_a, ELEMENT_ID_b] FROM GRAPH_TABLE (g MATCH (a:A) -[e]->{0,1} (b:B) COLUMNS (ELEMENT_ID(a) AS ELEMENT_ID_a, ELEMENT_ID(b) AS ELEMENT_ID_b)) AS r",
        ),
        "<<['x', 'x']>>",
    );
}

#[test]
fn quantified_parenthesized_paths() {
    // G035: a parenthesized path repeats with its WHERE checked on each repetition.
    assert_rows(
        transfers_from_scott(
            "(a:Account WHERE a.owner = 'Scott') ((x) -[t:Transfer]-> (y) WHERE t.amount > 7000000){1,3} (b)",
        ),
        "<<'a2', 'a3', 'a4'>>",
    );
    // A variable declared twice in one repetition joins within it: each repetition is a
    // round trip.
    let g = || {
        graph_of(
            &["n1", "n2", "n3"],
            &[
                ("e12", "n1", "n2"),
                ("e21", "n2", "n1"),
                ("e23", "n2", "n3"),
            ],
        )
    };
    assert_rows(
        rows_over(
            g,
            "SELECT VALUE ELEMENT_ID_b FROM GRAPH_TABLE (g MATCH (a WHERE a.id = 'n1') ((x) -[]-> (y) -[]-> (x)){1,2} (b) COLUMNS (ELEMENT_ID(b) AS ELEMENT_ID_b)) AS r",
        ),
        "<<'n1', 'n1'>>",
    );
}

#[test]
fn path_modes_on_quantified_paths() {
    // §4.7.7 NOTE 30: on two nodes and one undirected edge, SIMPLE finds the path that goes
    // there and back, as its first and last node; TRAIL does not, as it repeats the edge.
    let undirected = || {
        let none = Vec::<String>::new;
        GraphBuilder::new()
            .node("u", none(), None)
            .node("v", none(), None)
            .edge(
                "uv",
                "u",
                "v",
                none(),
                None,
                partiql_value::EdgeDirection::Undirected,
            )
            .build()
            .expect("graph")
    };
    let count = |mode: &str, quant: &str| {
        let rows = rows_over(
            undirected,
            &format!("SELECT VALUE 1 FROM (g MATCH {mode} (a) -[e]-{quant} (c))"),
        );
        rows.matches('1').count()
    };
    assert_eq!(count("SIMPLE", "{2}"), 2);
    assert_eq!(count("TRAIL", "{2}"), 0);
    assert_eq!(count("WALK", "{2}"), 2);
    assert_eq!(count("ACYCLIC", "{2}"), 0);
    // Under `*`, SIMPLE stops at the first repetition of the first node.
    assert_eq!(count("SIMPLE", "*"), 6);
    assert_eq!(count("TRAIL", "*"), 4);
    // NOTE 120: a repeated variable in an ACYCLIC path repeats a node, so `x` to `x` finds
    // nothing, even over a self-loop; WALK finds the self-loop.
    let looped = || graph_of(&["s"], &[("ss", "s", "s")]);
    let loops = |mode: &str| {
        rows_over(
            looped,
            &format!("SELECT VALUE 1 FROM (g MATCH {mode} (x) -[e]->{{1}} (x))"),
        )
        .matches('1')
        .count()
    };
    assert_eq!(loops("ACYCLIC"), 0);
    assert_eq!(loops("WALK"), 1);
    // A path mode on a part applies to that part: the inner ACYCLIC part may not revisit a
    // node, and the first edge outside it may.
    let cycle = || graph_of(&["p", "q"], &[("pq", "p", "q"), ("qp", "q", "p")]);
    assert_rows(
        rows_over(
            cycle,
            "SELECT VALUE [ELEMENT_ID_a, ELEMENT_ID_c] FROM GRAPH_TABLE (g MATCH (a) -[]-> (ACYCLIC (b) -[]->{1,3} (c)) COLUMNS (ELEMENT_ID(a) AS ELEMENT_ID_a, ELEMENT_ID(c) AS ELEMENT_ID_c)) AS r",
        ),
        "<<['p', 'p'], ['q', 'q']>>",
    );
    // §9.6 GR 16d: a path mode on a quantified part applies to each repetition. Each
    // repetition of two edges on the 2-cycle repeats no edge, but two repetitions do.
    let repetitions = |pattern: &str| {
        rows_over(cycle, &format!("SELECT VALUE 1 FROM (g MATCH {pattern})"))
            .matches('1')
            .count()
    };
    assert_eq!(repetitions("(x) (TRAIL () -[e]-> () -[f]-> ()){2} (y)"), 2);
    assert_eq!(repetitions("TRAIL (x) (() -[e]-> () -[f]-> ()){2} (y)"), 0);
}

#[test]
fn unbounded_quantifiers() {
    // G061, under a restrictive path mode or DIFFERENT EDGES (§10.4 SR 14). From Scott back to
    // Scott: no transfer, t1 t7 t8, and two longer trails.
    let scott = "(a:Account WHERE a.owner = 'Scott')";
    let back = "(b:Account WHERE b.owner = 'Scott')";
    let count = |pattern: &str| {
        gpml_rows(&format!("SELECT VALUE 1 FROM (g MATCH {pattern})"))
            .matches('1')
            .count()
    };
    assert_eq!(count(&format!("TRAIL {scott} -[e:Transfer]->* {back}")), 4);
    assert_eq!(count(&format!("TRAIL {scott} -[e:Transfer]->+ {back}")), 3);
    assert_eq!(
        count(&format!("TRAIL {scott} -[e:Transfer]->{{4,}} {back}")),
        2
    );
    assert_eq!(
        count(&format!("TRAIL {scott} -[e:Transfer]->{{,}} {back}")),
        4
    );
    assert_eq!(
        count(&format!("DIFFERENT EDGES {scott} -[e:Transfer]->* {back}")),
        4
    );
    assert_eq!(
        count(&format!("ACYCLIC {scott} -[e:Transfer]->* {back}")),
        1
    );
    assert_eq!(count(&format!("SIMPLE {scott} -[e:Transfer]->* {back}")), 3);
}

#[test]
fn reduced_matches_are_a_set() {
    // §4.7.6: a match is reduced and kept once, so a one-edge path that either quantifier
    // could take is one match, and a node with no edge taken is one match per node.
    let g = || graph_of(&["a", "b"], &[("ab", "a", "b")]);
    assert_rows(
        rows_over(
            g,
            "SELECT VALUE [ELEMENT_ID_x, ELEMENT_ID_y] FROM GRAPH_TABLE (g MATCH (x) -[]->{0,1} () -[]->{0,1} (y) COLUMNS (ELEMENT_ID(x) AS ELEMENT_ID_x, ELEMENT_ID(y) AS ELEMENT_ID_y)) AS r",
        ),
        "<<['a', 'a'], ['a', 'b'], ['b', 'b']>>",
    );
    // A directed self-loop under `<->` is one step.
    let looped = || graph_of(&["s"], &[("ss", "s", "s")]);
    assert_eq!(
        rows_over(looped, "SELECT VALUE 1 FROM (g MATCH (x) <-[e]->{1,2} (y))")
            .matches('1')
            .count(),
        2
    );
}

#[test]
fn a_group_variable_is_a_list_of_payloads() {
    // RFC-0033: in the (g MATCH ...) form, a group variable's attribute lists its elements'
    // payloads in path order, MISSING for an element with none, and is empty for no repetition.
    let none = Vec::<String>::new;
    let id = |s: &str| Some(Value::from(tuple![("id", s)]));
    let g = || {
        GraphBuilder::new()
            .node("n0", none(), id("n0"))
            .node("n1", none(), id("n1"))
            .node("n2", none(), id("n2"))
            .edge(
                "e1",
                "n0",
                "n1",
                none(),
                id("e1"),
                partiql_value::EdgeDirection::Directed,
            )
            .edge(
                "e2",
                "n1",
                "n2",
                none(),
                None,
                partiql_value::EdgeDirection::Directed,
            )
            .build()
            .expect("graph")
    };
    assert_rows(
        rows_over(
            g,
            "SELECT VALUE m.e FROM (g MATCH (a WHERE a.id = 'n0') -[e]->{0,2} (b)) AS m",
        ),
        "<<[], [{'id': 'e1'}], [{'id': 'e1'}, MISSING]>>",
    );
    // Across nested repetitions, in path order.
    assert_rows(
        rows_over(
            g,
            "SELECT VALUE m.y FROM (g MATCH (a WHERE a.id = 'n0') ((x) -[]-> (y)){2} (b)) AS m",
        ),
        "<<[{'id': 'n1'}, {'id': 'n2'}]>>",
    );
}

#[test]
fn quantified_path_patterns_join() {
    // A searched path pattern joins another one on a shared single variable.
    assert_rows(
        gpml_rows(
            "SELECT VALUE ELEMENT_ID_c FROM GRAPH_TABLE (g MATCH (a:Account WHERE a.owner = 'Scott') -[:Transfer]->{2} (b), (b) -[:isLocatedIn]-> (c) COLUMNS (ELEMENT_ID(c) AS ELEMENT_ID_c)) AS r",
        ),
        "<<'c1', 'c2'>>",
    );
}

#[test]
fn quantifier_errors_in_both_forms() {
    let unbounded = "the unbounded quantifier `*` could repeat without end: write TRAIL, ACYCLIC or SIMPLE before the path pattern or inside parentheses that contain `*`, use MATCH DIFFERENT EDGES, write ANY SHORTEST before the path pattern to keep one shortest path per pair of end nodes, or give an upper bound such as `{1,10}`";
    let cases = [
        (
            "(a) -[e]->{1,1001} (b)",
            "the graph pattern quantifier bound 1001 is above the limit of 1000",
        ),
        ("(a) -[e]->* (b)", unbounded),
        (
            "(a) -[e]->{1,2} (b) -[e]-> (c)",
            "variable `e` is declared under a quantifier and again elsewhere in path pattern 1; a variable under a quantifier binds a list and cannot join, so rename one",
        ),
        (
            "->*",
            "path pattern 1 can match an empty path: give its quantifier a lower bound of at least 1, or add a node pattern outside the quantifier",
        ),
        (
            "TRAIL (x) ((a))*",
            "the unbounded quantifier `*` repeats a path that can match no edge, so it could repeat without end: put an edge in it, or give an upper bound",
        ),
        ("(a) (b)? (c)", "Not yet implemented: questioned paths `?` (SQL/PGQ feature G037)"),
    ];
    for strict in [false, true] {
        for (pattern, message) in cases {
            graph_error(
                GPML,
                mode(strict),
                &format!("SELECT * FROM (g MATCH {pattern})"),
                message,
            );
            graph_error(
                GPML,
                mode(strict),
                &format!("SELECT * FROM GRAPH_TABLE (g MATCH {pattern} COLUMNS (1 AS c)) AS r"),
                message,
            );
        }
    }
}

#[test]
fn aggregates_over_group_variables() {
    // §4.7.5, §6.3 SR 2c: an aggregate over a group variable aggregates its list for each
    // match, in path order. From Scott, by transfers: t1 (8M) to Mike; t1, t2 (10M) to Aretha;
    // t1, t7 (6M) to Charles; t1, t2, t3 (10M) to Jay; t1, t7, t8 (9M) back to Scott.
    let scott = "(a:Account WHERE a.owner = 'Scott') -[e:Transfer]->{1,3} (b)";
    assert_rows(
        gpml_rows(&format!(
            "SELECT VALUE r FROM GRAPH_TABLE (g MATCH {scott} COLUMNS (b.owner AS b, COUNT(e.amount) AS n, SUM(e.amount) AS s, MIN(e.amount) AS lo, MAX(e.amount) AS hi, COUNT(DISTINCT e.amount) AS d)) AS r"
        )),
        "<<{'b': 'Mike', 'n': 1, 's': 8000000.00, 'lo': 8000000.00, 'hi': 8000000.00, 'd': 1},
           {'b': 'Aretha', 'n': 2, 's': 18000000.00, 'lo': 8000000.00, 'hi': 10000000.00, 'd': 2},
           {'b': 'Charles', 'n': 2, 's': 14000000.00, 'lo': 6000000.00, 'hi': 8000000.00, 'd': 2},
           {'b': 'Jay', 'n': 3, 's': 28000000.00, 'lo': 8000000.00, 'hi': 10000000.00, 'd': 2},
           {'b': 'Scott', 'n': 3, 's': 23000000.00, 'lo': 6000000.00, 'hi': 9000000.00, 'd': 3}>>",
    );
    // An absent property is not counted, and in Strict mode it is an error.
    assert_rows(
        gpml_rows_absent(&format!(
            "SELECT VALUE r.n FROM GRAPH_TABLE (g MATCH {scott} COLUMNS (COUNT(e.nope) AS n)) AS r"
        )),
        "<<0, 0, 0, 0, 0>>",
    );
    // NOTE 24: an aggregate in the graph pattern WHERE.
    assert_rows(
        gpml_rows(&format!(
            "SELECT VALUE r.b FROM GRAPH_TABLE (g MATCH {scott} WHERE SUM(e.amount) > 20000000 COLUMNS (b.owner AS b)) AS r"
        )),
        "<<'Jay', 'Scott'>>",
    );
    // An aggregate in a parenthesized WHERE sees that repetition only: each repetition of
    // two transfers must move more than 15M: t1 t2 (18M) to Aretha, then t3 t4 (20M) to Dave.
    assert_rows(
        gpml_rows(
            "SELECT VALUE r.b FROM GRAPH_TABLE (g MATCH (a:Account WHERE a.owner = 'Scott') (() -[e:Transfer]->{2} () WHERE SUM(e.amount) > 15000000){1,2} (b) COLUMNS (b.owner AS b)) AS r",
        ),
        "<<'Aretha', 'Dave'>>",
    );
}

#[test]
fn aggregates_over_no_repetition() {
    // Zero repetitions bind the empty list: COUNT is 0, SUM and MAX are NULL, as in SQL.
    assert_rows(
        gpml_rows(
            "SELECT VALUE r FROM GRAPH_TABLE (g MATCH (a:Account WHERE a.owner = 'Dave') -[e:Transfer]->{0,1} (b:Account WHERE b.owner = 'Dave') COLUMNS (COUNT(e.amount) AS n, SUM(e.amount) AS s, MAX(e.amount) AS m)) AS r",
        ),
        "<<{'n': 0, 's': NULL, 'm': NULL}>>",
    );
}

#[test]
fn an_edge_after_a_quantifier_compared_with_the_edges_under_it() {
    let pattern = "g MATCH (a:Account) -[e:Transfer]->{1,2} (b) -[f:Transfer]-> (c)";
    let inside = gpml_rows(&format!(
        "SELECT r.a, r.f, r.m FROM GRAPH_TABLE ({pattern} WHERE f.amount > MAX(e.amount) COLUMNS (a.owner AS a, f.amount AS f, MAX(e.amount) AS m)) AS r"
    ));
    assert!(inside.contains("'f'"), "{inside}");
    let after = gpml_rows(&format!(
        "SELECT r.a, r.f, r.m FROM GRAPH_TABLE ({pattern} COLUMNS (a.owner AS a, f.amount AS f, MAX(e.amount) AS m)) AS r WHERE r.f > r.m"
    ));
    assert_eq!(inside, after);
}

#[test]
fn a_chain_walked_with_a_bounded_quantifier() {
    // A TRAIL from the head of a 60-node SUPERSEDES chain, `{0,50}`, finds the head and each
    // of the 50 decisions after it, and counts the edges to each one.
    let chain = || {
        let id = |s: String| Some(Value::from(tuple![("id", s)]));
        let mut g = GraphBuilder::new();
        for i in 0..60 {
            g = g.node(format!("d{i}"), ["Decision"], id(format!("d{i}")));
        }
        for i in 0..59 {
            g = g.edge(
                format!("s{i}"),
                format!("d{i}"),
                format!("d{}", i + 1),
                ["SUPERSEDES"],
                Some(Value::from(tuple![("w", 1)])),
                partiql_value::EdgeDirection::Directed,
            );
        }
        g.build().expect("graph")
    };
    let rows = rows_over(
        chain,
        "SELECT VALUE r.hop FROM GRAPH_TABLE (g MATCH TRAIL (head:Decision WHERE head.id = 'd0') -[s:SUPERSEDES]->{0,50} (d:Decision) COLUMNS (d.id AS id, COUNT(s.w) AS hop)) AS r",
    );
    let hops: Vec<String> = (0..=50).map(|h| h.to_string()).collect();
    assert_rows(rows, &format!("<<{}>>", hops.join(", ")));
}

#[test]
fn aggregate_errors() {
    let cases = [
        (
            "SELECT * FROM (g MATCH (a) -[e]->{1,2} (b) WHERE COUNT(e.amount) > 1)",
            "Not yet implemented: aggregates in a WHERE clause of (g MATCH ...); write GRAPH_TABLE (g MATCH ... COLUMNS (...))",
        ),
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (a) -[e]->{1,2} (b) -[f]->{1,2} (c) COLUMNS (SUM(e.amount + f.amount) AS s)) AS r",
            "an aggregate in a graph pattern aggregates one variable declared under a quantifier, but this one aggregates `e` and `f`",
        ),
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (a) -[e]->{1,2} (b) COLUMNS (SUM(COUNT(e.amount)) AS s)) AS r",
            "an aggregate in a graph pattern cannot contain another aggregate",
        ),
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH DIFFERENT EDGES ((a) -[e]->* (b) WHERE SUM(e.amount) > 1) COLUMNS (a.owner AS o)) AS r",
            "variable `e` can repeat without end inside these parentheses, so an aggregate here cannot read it; move the condition to the graph pattern WHERE or to COLUMNS",
        ),
    ];
    for strict in [false, true] {
        for (query, message) in cases {
            graph_error(GPML, mode(strict), query, message);
        }
    }
}

#[test]
fn different_edges_over_groups() {
    // §10.4 GR 4: DIFFERENT EDGES compares every edge of a match, those a group variable binds
    // included. Each row pairs a path of one or two transfers from Scott with one transfer
    // that is not on it.
    let scott = "(a:Account WHERE a.owner = 'Scott')";
    let count = |mode: &str| {
        gpml_rows(&format!(
            "SELECT VALUE 1 FROM (g MATCH {mode} {scott} -[e:Transfer]->{{1,2}} (b), (c) -[f:Transfer]-> (d))"
        ))
        .matches('1')
        .count()
    };
    // Three paths (t1; t1 t2; t1 t7) and 8 transfers: 24 pairs, of which 5 reuse an edge.
    assert_eq!(count("REPEATABLE ELEMENTS"), 24);
    assert_eq!(count("DIFFERENT EDGES"), 19);
    // The check costs one unit per edge of each joined row: 8 rows with 2 edges and 16 with 3,
    // 64 in all. The 5 rows it drops no longer need building: 9 elements of `e` to list,
    // and 44 names and slots to read (8 for the row with one edge, 9 for each of the four with
    // two), so the match costs 11 more than without the check.
    let least = |mode_name: &str| {
        let query = format!(
            "SELECT VALUE 1 FROM (g MATCH {mode_name} {scott} -[e:Transfer]->{{1,2}} (b), (c) -[f:Transfer]-> (d))"
        );
        let (mut lo, mut hi) = (1usize, 100_000usize);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if run_with_limit(mode(false), &query, mid).is_ok() {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        lo
    };
    assert_eq!(
        least("DIFFERENT EDGES"),
        least("REPEATABLE ELEMENTS") + 64 - 9 - 44
    );
}

#[test]
fn a_variable_bound_in_each_repetition_is_listed_each_time() {
    // §9.6 GR 11 and GR 14: a variable bound at one vertex in two repetitions binds it twice.
    // On the 2-cycle v0 -> v1 -> v0, `x` is bound at the start and end of each of two
    // repetitions.
    let cycle = || graph_of(&["v0", "v1"], &[("a", "v0", "v1"), ("b", "v1", "v0")]);
    let pattern = "(s WHERE s.id = 'v0') ((x) -[]-> () -[]-> (x)){2} (t)";
    let count = |extra: &str| {
        rows_over(
            cycle,
            &format!("SELECT VALUE r.n FROM GRAPH_TABLE (g MATCH {pattern}{extra} COLUMNS (COUNT(x.id) AS n)) AS r"),
        )
    };
    assert_rows(count(""), "<<4>>");
    assert_rows(count(" WHERE COUNT(x.id) = 4"), "<<4>>");
    // A second path pattern, joined on `t`, changes nothing.
    assert_rows(count(", (t) WHERE COUNT(x.id) = 4"), "<<4>>");
    // So matches that differ only in how often a variable repeats are different matches.
    assert_rows(
        rows_over(
            cycle,
            "SELECT VALUE m.x FROM (g MATCH (s WHERE s.id = 'v0') ((x)){1,2} -[e]-> (t)) AS m",
        ),
        "<<[{'id': 'v0'}], [{'id': 'v0'}, {'id': 'v0'}]>>",
    );
}

#[test]
fn searches_with_long_paths_of_names_are_charged() {
    // Repetitions with no edge still bind names, and each stored path copies them: the copy is
    // charged, so a search over a one-node graph stops at the limit instead of growing memory.
    let one = || graph_of(&["n0"], &[]);
    let query = "SELECT VALUE 1 FROM (g MATCH (a) ((((x)) ((y))){1000}){5} (((z)) ((u))){0,1000} (((w)) ((v))){0,1000} (b)) AS m WHERE false";
    for strict in [false, true] {
        let errors = run_query_over(Value::from(Graph::from(one())), mode(strict), query)
            .expect_err("past the limit");
        assert_eq!(
            errors,
            vec!["the query's graph matching passed its limit of 1000000 units of work (max_graph_bindings) at path pattern 1 of 1".to_string()]
        );
    }
    // Each aggregate over a group reads its list again, and pays for it. Past the limit, the
    // aggregate reports it, and the row that the next match builds reports it too.
    let aggregates = (0..2_000)
        .map(|i| format!("COUNT(x.id) AS s{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let query = format!(
        "SELECT VALUE 1 FROM GRAPH_TABLE (g MATCH (a) ((((x)) ((y))){{1000}}) (((z)) ((u))){{0,400}} (b) COLUMNS ({aggregates})) AS r"
    );
    for strict in [false, true] {
        let errors = run_query_over(Value::from(Graph::from(one())), mode(strict), &query)
            .expect_err("past the limit");
        assert_eq!(
            errors,
            vec![
                "the query's graph matching passed its limit of 1000000 units of work (max_graph_bindings) in an aggregate over a group variable".to_string(),
                "the query's graph matching passed its limit of 1000000 units of work (max_graph_bindings) at path pattern 1 of 1".to_string(),
            ]
        );
    }
}

#[test]
fn a_hand_built_group_is_refused_before_it_is_searched() {
    // Evaluation planning checks every group again: a plan built without the planner, here an
    // empty group or an unbounded quantifier under WALK, is refused rather than searched.
    use partiql_logical::graph::PathElement;
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = parse("SELECT * FROM (g MATCH TRAIL (a) -[e]->{1,2} (b))").expect("parse");
    let edits: [(fn(&mut partiql_logical::graph::PathGroup), &str); 2] = [
        (|group| group.elements.clear(), "a group with no parts"),
        (
            |group| {
                if let PathElement::Group(inner) = &mut group.elements[0] {
                    inner.quantifier = Some(partiql_logical::graph::Quantifier::new(1, None));
                }
            },
            "an unbounded quantifier under WALK",
        ),
    ];
    for strict in [false, true] {
        for (edit, what) in &edits {
            let mut plan = lower(&catalog, &parsed).expect("lower");
            let ids: Vec<_> = plan.operators_by_id().map(|(id, _)| id).collect();
            let mut edited = false;
            for id in ids {
                let Some(BindingsOp::Scan(scan)) = plan.operator_as_mut(id) else {
                    continue;
                };
                let ValueExpr::GraphMatch(graph_match) = &mut scan.expr else {
                    continue;
                };
                let PathPatternMatch::Group(root) = &mut graph_match.pattern else {
                    continue;
                };
                // The quantified edge is the root's second part.
                if *what == "a group with no parts" {
                    if let PathElement::Group(inner) = &mut root.elements[1] {
                        edit(inner);
                    }
                } else {
                    root.mode = partiql_logical::graph::PathMode::Walk;
                    let mut wrapper = root.clone();
                    wrapper.elements = vec![root.elements[1].clone()];
                    edit(&mut wrapper);
                    root.elements[1] = wrapper.elements[0].clone();
                }
                edited = true;
            }
            assert!(edited, "{what}");
            let errors = compile(mode(strict), &catalog, plan)
                .map(|_| vec![])
                .unwrap_or_else(|e| e.errors.iter().map(|e| e.to_string()).collect::<Vec<_>>());
            assert_eq!(errors.len(), 1, "{what}: {errors:?}");
            assert!(
                errors[0].contains("invalid graph path plan: "),
                "{what}: {errors:?}"
            );
        }
    }
}

/// The errors of compiling `plan`, or none.
fn compile_errors(
    strict: bool,
    catalog: &dyn SharedCatalog,
    plan: LogicalPlan<BindingsOp>,
) -> Vec<String> {
    compile(mode(strict), catalog, plan)
        .map(|_| vec![])
        .unwrap_or_else(|e| e.errors.iter().map(|e| e.to_string()).collect())
}

/// Applies `edit` to the pattern of each graph match in `plan`, and returns whether it found one.
fn edit_graph_patterns(
    plan: &mut LogicalPlan<BindingsOp>,
    edit: &dyn Fn(&mut PathPatternMatch),
) -> bool {
    let ids: Vec<_> = plan.operators_by_id().map(|(id, _)| id).collect();
    let mut edited = false;
    for id in ids {
        if let Some(BindingsOp::Scan(scan)) = plan.operator_as_mut(id) {
            if let ValueExpr::GraphMatch(graph_match) = &mut scan.expr {
                edit(&mut graph_match.pattern);
                edited = true;
            }
        }
    }
    edited
}

#[test]
fn search_prefixes_compile() {
    // The planner plans every search prefix (G016 to G020), KEEP (G006, G007) and ALL (G015),
    // and evaluation planning accepts them; partiql/tests/graph_prefixes.rs runs them.
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    for query in [
        "SELECT * FROM (g MATCH ANY SHORTEST (a) -[e]->* (b))",
        "SELECT * FROM GRAPH_TABLE (g MATCH ALL SHORTEST (a) -[e]->+ (b) WHERE a.x = 1 COLUMNS (a.x AS x))",
        "SELECT * FROM GRAPH_TABLE (g MATCH p = SHORTEST 2 TRAIL GROUP (a) -[e]->* (b), (b) -> (c) COLUMNS (PATH_LENGTH(p) AS n))",
        "SELECT * FROM (g MATCH (a) -[e]->* (b) KEEP ANY 2)",
        "SELECT * FROM (g MATCH ALL TRAIL (a) -[e]->* (b))",
    ] {
        let parsed = parse(query).expect("parse");
        for strict in [false, true] {
            let plan = lower(&catalog, &parsed).expect("lower");
            assert_eq!(
                compile_errors(strict, &catalog, plan),
                Vec::<String>::new(),
                "`{query}`"
            );
        }
    }
}

/// `a` and `b` share an undirected edge, and `b` and `c` an edge each way: `a ~ b ~ a` is
/// simple and not a trail, and `a ~ b -> c -> b` is a trail and not simple.
fn trail_or_simple() -> partiql_value::SimpleGraph {
    use partiql_value::EdgeDirection::{Directed, Undirected};
    let none = Vec::<String>::new;
    let id = |s: &str| Some(Value::from(tuple![("id", s)]));
    GraphBuilder::new()
        .node("a", none(), id("a"))
        .node("b", none(), id("b"))
        .node("c", none(), id("c"))
        .edge("ab", "a", "b", none(), id("ab"), Undirected)
        .edge("bc", "b", "c", none(), id("bc"), Directed)
        .edge("cb", "c", "b", none(), id("cb"), Directed)
        .build()
        .expect("graph")
}

/// The rows of `query` over [`trail_or_simple`], each as text, sorted, the same in both
/// modes.
#[track_caller]
fn sorted_rows(query: &str) -> Vec<String> {
    let value = || Value::from(Graph::from(trail_or_simple()));
    let permissive = run_query_over(value(), mode(false), query).expect("permissive");
    let strict = run_query_over(value(), mode(true), query).expect("strict");
    assert_eq!(permissive, strict, "`{query}` differs between modes");
    let Value::Bag(bag) = permissive else {
        panic!("`{query}` gave {permissive}");
    };
    let mut rows: Vec<String> = bag.into_iter().map(|v| v.to_string()).collect();
    rows.sort();
    rows
}

#[test]
fn all_and_keep_with_path_modes() {
    // §10.5 SR 2 and §10.4 SR 6: `ALL TRAIL` is `TRAIL`, `KEEP TRAIL` gives each path pattern
    // TRAIL, and a path pattern's own mode still applies inside KEEP's.
    let q = |pattern: &str| format!("SELECT * FROM (g MATCH {pattern})");
    let path = "(x WHERE x.id = 'a') -[e]-{1,3} (y)";
    let trail = sorted_rows(&q(&format!("TRAIL {path}")));
    let simple = sorted_rows(&q(&format!("SIMPLE {path}")));
    assert_eq!(sorted_rows(&q(&format!("ALL TRAIL {path}"))), trail);
    assert_eq!(sorted_rows(&q(&format!("{path} KEEP TRAIL"))), trail);
    assert_eq!(
        sorted_rows(&q(&format!("SIMPLE {path} KEEP SIMPLE"))),
        simple
    );
    // Both modes hold: fewer rows than either alone, and exactly the rows both keep.
    let both = sorted_rows(&q(&format!("TRAIL {path} KEEP SIMPLE")));
    let common: Vec<String> = trail
        .iter()
        .filter(|r| simple.contains(r))
        .cloned()
        .collect();
    assert_eq!(both, common);
    assert!(
        both.len() < trail.len() && both.len() < simple.len(),
        "{both:?}"
    );
    assert_eq!(
        sorted_rows(&q(&format!("SIMPLE {path} KEEP TRAIL"))),
        common
    );
}

#[test]
fn a_hand_built_selective_plan_is_refused() {
    // Evaluation planning checks a selective path pattern too: one outside a graph pattern,
    // one whose unbounded quantifier repeats no edge, and one under DIFFERENT EDGES with
    // another path pattern are refused (§10.4 SR 12 and 14).
    use partiql_logical::graph::{MatchMode, PathElement};
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let selective = "SELECT * FROM (g MATCH ANY SHORTEST (a) -[e]->* (b))";
    let two = "SELECT * FROM (g MATCH ANY SHORTEST (a) -[e]->* (b), (b) -> (c))";
    type Edit = fn(&mut PathPatternMatch);
    let edits: [(&str, Edit, &str); 4] = [
        (
            selective,
            |p| {
                if let PathPatternMatch::Graph(g) = p {
                    *p = g.patterns.remove(0);
                }
            },
            "invalid graph path plan: a path pattern with a search prefix outside a graph pattern",
        ),
        (
            selective,
            |p| {
                if let PathPatternMatch::Graph(g) = p {
                    if let PathPatternMatch::Selective(_, root) = &mut g.patterns[0] {
                        if let PathElement::Group(inner) = &mut root.elements[1] {
                            inner.elements.retain(|e| matches!(e, PathElement::Node(_)));
                        }
                    }
                }
            },
            "invalid graph path plan: path pattern 1 has a search prefix and an unbounded quantifier that can repeat no edge",
        ),
        (
            two,
            |p| {
                if let PathPatternMatch::Graph(g) = p {
                    g.match_mode = MatchMode::DifferentEdges;
                }
            },
            "invalid graph path plan: path pattern 1 has a search prefix under DIFFERENT EDGES with other path patterns",
        ),
        (
            selective,
            |p| {
                if let PathPatternMatch::Graph(g) = p {
                    if let PathPatternMatch::Selective(_, root) = &mut g.patterns[0] {
                        // The graph pattern's WHERE, moved onto the root, would filter before
                        // selection.
                        root.filter = std::mem::take(&mut g.filter);
                        if matches!(root.filter, partiql_logical::graph::ValueFilter::Always) {
                            root.filter = partiql_logical::graph::ValueFilter::Filter(vec![]);
                        }
                    }
                }
            },
            "invalid graph path plan: path pattern 1 has a search prefix and a WHERE on its root",
        ),
    ];
    for strict in [false, true] {
        for (query, edit, message) in &edits {
            let parsed = parse(query).expect("parse");
            let mut plan = lower(&catalog, &parsed).expect("lower");
            assert!(edit_graph_patterns(&mut plan, edit), "{message}");
            assert_eq!(
                compile_errors(strict, &catalog, plan),
                vec![format!("Illegal State: {message}")],
            );
        }
    }
}

#[test]
fn a_nested_graph_table_shares_the_budget() {
    // A GRAPH_TABLE in a COLUMNS subquery runs once for each match of the outer one, and every
    // run spends the query's one budget.
    let query = "SELECT VALUE r.n FROM GRAPH_TABLE (g MATCH (a:Account) COLUMNS ((SELECT VALUE COUNT(*) FROM GRAPH_TABLE (g MATCH (x:Account), (y:Account) COLUMNS (1 AS c)) AS s) AS n)) AS r";
    let run = |strict: bool, limit: usize| {
        let graph = decode_ion_text(GPML, Encoding::PartiqlEncodedAsIon).expect("graph decode");
        let parsed = parse(query).expect("parse");
        let catalog = PartiqlCatalog::default().to_shared_catalog();
        let lowered = lower(&catalog, &parsed).expect("lower");
        let plan = compile(mode(strict), &catalog, lowered).expect("compile");
        let ctx = common::CountingContext::new(tuple![("g", graph)].into(), limit);
        let result = plan
            .execute(&ctx)
            .map(|r| r.result)
            .map_err(|e| e.errors.iter().map(|e| e.to_string()).collect::<Vec<_>>());
        (result, ctx.used())
    };
    for strict in [false, true] {
        let (rows, all) = run(strict, usize::MAX);
        assert!(matches!(rows, Ok(Value::Bag(b)) if b.len() == 6));
        assert!(run(strict, all).0.is_ok());
        let limit = all - 1;
        let (stopped, used) = run(strict, limit);
        assert_eq!(
            stopped,
            Err(vec![format!(
                "the query's graph matching passed its limit of {limit} units of work (max_graph_bindings) at path pattern 2 of 2"
            )])
        );
        // It stops on the charge that passes the limit, a joined row of width 2, or refuses a
        // cross product before building it, so it never spends more than 2 units past it.
        assert!(used <= limit + 2, "used {used} of {limit}");
    }
}

#[test]
fn aggregates_over_payloads_that_are_missing() {
    // An edge with no payload has no property, so COUNT skips it, and in Strict mode it is an
    // error; arithmetic over a group and a single variable runs per element.
    let none = Vec::<String>::new;
    let g = || {
        GraphBuilder::new()
            .node("n0", none(), Some(Value::from(tuple![("k", 3)])))
            .node("n1", none(), None)
            .node("n2", none(), None)
            .edge(
                "e1",
                "n0",
                "n1",
                none(),
                None,
                partiql_value::EdgeDirection::Directed,
            )
            .edge(
                "e2",
                "n1",
                "n2",
                none(),
                Some(Value::from(tuple![("w", 5)])),
                partiql_value::EdgeDirection::Directed,
            )
            .build()
            .expect("graph")
    };
    assert_rows(
        rows_over_absent(
            g,
            "SELECT VALUE r FROM GRAPH_TABLE (g MATCH (a WHERE a.k = 3) -[e]->{1,2} (b) COLUMNS (COUNT(e.w) AS n, MAX(e.w * a.k) AS m)) AS r",
        ),
        "<<{'n': 0, 'm': NULL}, {'n': 1, 'm': 15}>>",
    );
}

#[test]
fn aggregates_follow_the_mode() {
    // A group aggregate is a collection aggregate: over values of the wrong type it is an
    // error in STRICT mode and MISSING in PERMISSIVE mode. Transfer dates are not numbers.
    let query = "SELECT VALUE r FROM GRAPH_TABLE (g MATCH (a:Account WHERE a.owner = 'Scott') -[e:Transfer]->{1,1} (b) COLUMNS (SUM(e.\"date\") AS s)) AS r";
    assert_eq!(
        run_graph_query(GPML, mode(false), query).map(|v| v.to_string()),
        Ok("<< {  } >>".to_string())
    );
    assert!(run_graph_query(GPML, mode(true), query).is_err());
    // NULL and absent properties are both skipped. In Strict mode an absent one is an error.
    let none = Vec::<String>::new;
    let g = || {
        GraphBuilder::new()
            .node("n0", none(), None)
            .node("n1", none(), None)
            .node("n2", none(), None)
            .node("n3", none(), None)
            .edge(
                "e1",
                "n0",
                "n1",
                none(),
                Some(Value::from(tuple![("w", Value::Null)])),
                partiql_value::EdgeDirection::Directed,
            )
            .edge(
                "e2",
                "n1",
                "n2",
                none(),
                Some(Value::from(tuple![("w", 2)])),
                partiql_value::EdgeDirection::Directed,
            )
            .edge(
                "e3",
                "n2",
                "n3",
                none(),
                None,
                partiql_value::EdgeDirection::Directed,
            )
            .build()
            .expect("graph")
    };
    assert_rows(
        rows_over_absent(
            g,
            "SELECT VALUE r FROM GRAPH_TABLE (g MATCH (a) -[e]->{3} (b) COLUMNS (COUNT(e.w) AS n, SUM(e.w) AS s)) AS r",
        ),
        "<<{'n': 1, 's': 2}>>",
    );
}

#[test]
fn a_repeated_where_pays_for_the_part_it_reads() {
    // The WHERE of a quantified part reads that repetition's log, and pays for its length:
    // on a chain, 50 repetitions of one edge cost thousands of units more with the WHERE.
    let chain = || {
        let none = Vec::<String>::new;
        let mut g = GraphBuilder::new();
        for i in 0..60 {
            g = g.node(
                format!("d{i}"),
                none(),
                Some(Value::from(tuple![("id", i)])),
            );
        }
        for i in 0..59 {
            g = g.edge(
                format!("s{i}"),
                format!("d{i}"),
                format!("d{}", i + 1),
                none(),
                None,
                partiql_value::EdgeDirection::Directed,
            );
        }
        Value::from(Graph::from(g.build().expect("graph")))
    };
    let used = |part: &str| {
        let query = format!("SELECT VALUE 1 FROM (g MATCH (h WHERE h.id = 0) ({part}) (t))");
        let parsed = parse(&query).expect("parse");
        let catalog = PartiqlCatalog::default().to_shared_catalog();
        let lowered = lower(&catalog, &parsed).expect("lower");
        let plan = compile(mode(false), &catalog, lowered).expect("compile");
        let ctx = common::CountingContext::new(tuple![("g", chain())].into(), usize::MAX);
        plan.execute(&ctx).expect("rows");
        ctx.used()
    };
    let without = used("(() -[]-> ()){1,50} (x)");
    let with = used("(() -[]-> ()){1,50} (x) WHERE x.id >= 0");
    // Each path of k edges ends one repetition of the part, whose log holds 3k + 1 entries.
    assert!(with >= without + 3 * 1_275 + 50, "{with} vs {without}");
}

/// `SELECT VALUE r.n FROM GRAPH_TABLE (g MATCH <pattern> COLUMNS (PATH_LENGTH(p) AS n)) AS r`.
fn path_lengths(pattern: &str) -> String {
    gpml_rows(&format!(
        "SELECT VALUE r.n FROM GRAPH_TABLE (g MATCH {pattern} COLUMNS (PATH_LENGTH(p) AS n)) AS r"
    ))
}

#[test]
fn path_length_counts_edges() {
    // §6.10 GR 2 (G802): PATH_LENGTH is the number of edges of the path a path variable (G004)
    // binds. A path of one node has none: 0, not NULL.
    let scott = "(a:Account WHERE a.owner = 'Scott')";
    assert_rows(
        path_lengths(&format!(
            "p = {scott} -[e:Transfer]-> (b) -[f:Transfer]-> (c)"
        )),
        "<<2, 2>>",
    );
    assert_rows(path_lengths(&format!("p = {scott}")), "<<0>>");
    // §9.6 GR 14: anonymous elements are part of the path.
    assert_rows(
        path_lengths(&format!("p = {scott} -[:Transfer]-> () -[:Transfer]-> (b)")),
        "<<2, 2>>",
    );
    // An undirected edge counts once.
    assert_rows(
        path_lengths(&format!("p = {scott} -[:hasPhone]- (x)")),
        "<<1>>",
    );
}

#[test]
fn path_length_with_quantifiers() {
    // G004 with a quantifier: the path's length is the number of repetitions of a one-edge
    // body, so it equals the COUNT of the group variable; zero repetitions give 0.
    let rows = gpml_rows(
        "SELECT VALUE [r.n, r.c] FROM GRAPH_TABLE (g MATCH p = (a:Account WHERE a.owner = 'Scott') -[e:Transfer]->{0,2} (b) COLUMNS (PATH_LENGTH(p) AS n, COUNT(e.amount) AS c)) AS r",
    );
    assert_rows(rows, "<<[0, 0], [1, 1], [2, 2], [2, 2]>>");
    // Under a path mode prefix, which follows the declaration (§10.4).
    assert_rows(
        path_lengths("p = TRAIL (a:Account WHERE a.owner = 'Scott') -[e:Transfer]->{1,3} (b)"),
        "<<1, 2, 2, 3, 3>>",
    );
}

#[test]
fn a_path_variable_names_its_own_path_pattern() {
    // §10.4, §10.11 GR 2: each path variable binds the path of the path pattern that declares
    // it, and the patterns still join on `b`.
    let rows = gpml_rows(
        "SELECT VALUE [r.n, r.m] FROM GRAPH_TABLE (g MATCH p = (a:Account WHERE a.owner = 'Scott') -[:Transfer]-> (b), q = (b) -[:Transfer]->{1,2} (c) COLUMNS (PATH_LENGTH(p) AS n, PATH_LENGTH(q) AS m)) AS r",
    );
    assert_rows(rows, "<<[1, 1], [1, 1], [1, 2], [1, 2]>>");
    // A path variable on one of two patterns, under DIFFERENT EDGES.
    let rows = gpml_rows(
        "SELECT VALUE r.n FROM GRAPH_TABLE (g MATCH DIFFERENT EDGES (a:Account WHERE a.owner = 'Scott') -[e:Transfer]-> (b), p = (b) -[f:Transfer]-> (c) -[h:Transfer]-> (d) COLUMNS (PATH_LENGTH(p) AS n)) AS r",
    );
    assert_rows(rows, "<<2, 2>>");
}

#[test]
fn a_lateral_path_variable_is_per_outer_row() {
    // A lateral GRAPH_TABLE matches once per outer row, and its path variable binds each
    // row's paths.
    let rows = gpml_rows(
        "SELECT o.k AS k, r.n AS n FROM << {'k': 1}, {'k': 2} >> AS o, GRAPH_TABLE (g MATCH p = (a:Account WHERE a.owner = 'Scott') -[e:Transfer]->{1,2} (b) WHERE COUNT(e.amount) = o.k COLUMNS (PATH_LENGTH(p) AS n)) AS r",
    );
    assert_rows(
        rows,
        "<<{'k': 1, 'n': 1}, {'k': 2, 'n': 2}, {'k': 2, 'n': 2}>>",
    );
}

#[test]
fn a_chain_walked_with_a_path_variable() {
    // The chain walk of `a_chain_walked_with_a_bounded_quantifier`, with the hop count from
    // PATH_LENGTH: the head, then each of the 50 decisions after it.
    let chain = || {
        let id = |s: String| Some(Value::from(tuple![("id", s)]));
        let mut g = GraphBuilder::new();
        for i in 0..60 {
            g = g.node(format!("d{i}"), ["Decision"], id(format!("d{i}")));
        }
        for i in 0..59 {
            g = g.edge(
                format!("s{i}"),
                format!("d{i}"),
                format!("d{}", i + 1),
                ["SUPERSEDES"],
                None,
                partiql_value::EdgeDirection::Directed,
            );
        }
        g.build().expect("graph")
    };
    let rows = rows_over(
        chain,
        "SELECT VALUE r.hop FROM GRAPH_TABLE (g MATCH p = TRAIL (h:Decision WHERE h.id = 'd0') -[:SUPERSEDES]->{0,50} (d:Decision) COLUMNS (d.id AS id, PATH_LENGTH(p) AS hop)) AS r",
    );
    let hops: Vec<String> = (0..=50).map(|h| h.to_string()).collect();
    assert_rows(rows, &format!("<<{}>>", hops.join(", ")));
}

#[test]
fn path_variable_errors() {
    // In the (g MATCH ...) form a path variable is an error on its own, so the other path
    // variable errors are checked in GRAPH_TABLE.
    let gt = |pattern: &str, columns: &str| {
        format!("SELECT * FROM GRAPH_TABLE (g MATCH {pattern} COLUMNS ({columns})) AS r")
    };
    let cases = [
        (
            gt("p = (a), p = (b)", "a.owner AS o"),
            "path variable `p` is declared by path patterns 1 and 2; a path variable names one path pattern, so rename one".to_string(),
        ),
        (
            gt("p = (a) -[p]-> (b)", "a.owner AS o"),
            "variable `p` is declared as a path variable and as an edge variable: give them different names".to_string(),
        ),
        (
            gt("p = (a)", "p AS c"),
            "path variable `p` can only be used as the argument of PATH_LENGTH, such as `PATH_LENGTH(p)`".to_string(),
        ),
        (
            gt("p = (a) -[e]-> (b) WHERE PATH_LENGTH(p) > 1", "a.owner AS o"),
            "path variable `p` can only be used in COLUMNS: return `PATH_LENGTH(p) AS len` as a column and filter on `len` outside the GRAPH_TABLE".to_string(),
        ),
        (
            gt("p = (a) -[e]-> (b)", "PATH_LENGTH(e) AS n"),
            "the argument of PATH_LENGTH must be a path variable, declared as `p = ...` before a path pattern, but it is the edge variable `e`".to_string(),
        ),
        (
            "SELECT * FROM (g MATCH (q = (a) -[e]-> (b)))".to_string(),
            "Not yet implemented: subpath variables `(q = ...)` (SQL/PGQ feature G048)".to_string(),
        ),
        (
            "SELECT PATH_LENGTH(x) AS n FROM << 1 >> AS x".to_string(),
            "PATH_LENGTH needs a path variable, so it is only allowed in GRAPH_TABLE COLUMNS: write `GRAPH_TABLE (g MATCH p = ... COLUMNS (PATH_LENGTH(p) AS len))`".to_string(),
        ),
    ];
    for strict in [false, true] {
        for (query, message) in &cases {
            graph_error(GPML, mode(strict), query, message);
        }
    }
}

#[test]
fn a_hand_built_path_variable_is_refused() {
    // Evaluation planning checks each path variable and graph function argument, so a plan
    // built without the planner cannot read a path pattern the match does not have, or the
    // wrong kind of variable.
    use partiql_logical::{BindingsOp, GraphMatchOutput, ValueExpr};
    let query = "SELECT VALUE r FROM GRAPH_TABLE (g MATCH p = (a) -[e]-> (b) COLUMNS (PATH_LENGTH(p) AS n, ELEMENT_ID(e) AS i)) AS r";
    let parsed = parse(query).expect("parse");
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    type Edit = fn(&mut partiql_logical::GraphMatchExpr);
    let edits: [(Edit, &str); 5] = [
        (
            |m| {
                m.variables.push("q".into());
                m.paths
                    .push(partiql_logical::GraphPathVariable::new(4, 0));
            },
            "invalid graph plan: path variable `q` names path pattern 1, which an earlier path variable names or follows",
        ),
        (
            |m| m.paths[0].pattern = 1,
            "invalid graph plan: path variable `p` names path pattern 2, but the match has 1",
        ),
        (
            |m| m.paths[0].variable = 0,
            "invalid graph plan: path variable 0 is not at position 3, after the 3 element variables of the match",
        ),
        (
            |m| {
                if let GraphMatchOutput::Columns(columns) = &mut m.output {
                    if let ValueExpr::GraphElementCall(call) = &mut columns[0].expr {
                        call.args[0].index = 1;
                    }
                }
            },
            "invalid graph plan: argument 1 of PATH_LENGTH names `p`, which is not a path variable",
        ),
        (
            |m| {
                if let GraphMatchOutput::Columns(columns) = &mut m.output {
                    if let ValueExpr::GraphElementCall(call) = &mut columns[1].expr {
                        call.args[0].index = 3;
                    }
                }
            },
            "invalid graph plan: argument 1 of ELEMENT_ID names `e`, which is not an element variable",
        ),
    ];
    for strict in [false, true] {
        for (edit, message) in &edits {
            let mut plan = lower(&catalog, &parsed).expect("lower");
            let ids: Vec<_> = plan.operators_by_id().map(|(id, _)| id).collect();
            let mut edited = false;
            for id in ids {
                if let Some(BindingsOp::Scan(scan)) = plan.operator_as_mut(id) {
                    if let ValueExpr::GraphMatch(graph_match) = &mut scan.expr {
                        edit(graph_match);
                        edited = true;
                    }
                }
            }
            assert!(edited, "{message}");
            let errors = compile(mode(strict), &catalog, plan)
                .map(|_| vec![])
                .unwrap_or_else(|e| e.errors.iter().map(|e| e.to_string()).collect::<Vec<_>>());
            assert_eq!(
                errors,
                vec![format!("Illegal State: {message}")],
                "strict: {strict}"
            );
        }
    }
}

#[test]
fn an_absent_property_is_a_strict_error() {
    // A property reference is a PartiQL path step (#874): a property the element does not
    // have, or a property of an element with no payload, is MISSING in Permissive mode and an
    // error in Strict mode, even under IS MISSING. PROPERTY_EXISTS reads no property.
    for (query, rows) in [
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (a:Account WHERE a.owner = 'Jay') COLUMNS (a.owner AS o, a.nope AS n)) AS r",
            "<< { 'o': 'Jay' } >>",
        ),
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (a:Account WHERE a.nope IS MISSING) -[e:isLocatedIn]-> (c) COLUMNS (e.since IS MISSING AS m)) AS r",
            "<< { 'm': true }, { 'm': true }, { 'm': true }, { 'm': true }, { 'm': true } >>",
        ),
        (
            "SELECT x.owner AS o, x.nope AS n FROM (g MATCH (x:Account WHERE x.owner = 'Jay'))",
            "<< { 'o': 'Jay' } >>",
        ),
        (
            "SELECT e.since AS s FROM (g MATCH (a:Account WHERE a.owner = 'Scott') -[e:isLocatedIn]-> (c))",
            "<< {  } >>",
        ),
        (
            "SELECT m.c.name AS c FROM (g MATCH (a:Account WHERE a.owner = 'Scott') -[e:isLocatedIn WHERE e.since IS MISSING]-> (c)) AS m",
            "<< { 'c': 'Zembla' } >>",
        ),
    ] {
        assert_eq!(
            run_graph_query(GPML, mode(false), query).map(|v| v.to_string()),
            Ok(rows.to_string()),
            "{query}"
        );
        assert_path_step_error(query, run_graph_query(GPML, mode(true), query));
    }
    assert_rows(
        gpml_rows(
            "SELECT * FROM GRAPH_TABLE (g MATCH (a:Account WHERE a.owner = 'Scott') -[e:isLocatedIn]-> (c) COLUMNS (PROPERTY_EXISTS(e, since) AS p)) AS r",
        ),
        "<< { 'p': false } >>",
    );
}

#[test]
fn a_match_form_group_variable_lists_missing_for_an_element_with_no_payload() {
    // In the (g MATCH ...) form a group variable is the list of its payloads, MISSING for an
    // element with none, as a singleton variable reads.
    assert_eq!(
        gpml_rows(
            "SELECT VALUE m.e FROM (g MATCH (a:Account WHERE a.owner = 'Scott') -[e:isLocatedIn]->{1} (c)) AS m",
        ),
        "<< [ MISSING ] >>"
    );
}

#[test]
fn graph_pattern_where_on_one_node_in_other_shapes() {
    // #869: the graph pattern WHERE of a one-node path moves into the node's filter. It can
    // read an earlier FROM item, as the element WHERE can (#852).
    let scott = "<< { 'o': 'Scott' } >>";
    assert_rows(
        gpml_rows(
            "SELECT x.owner AS o FROM << {'o': 'Scott'} >> AS t, (g MATCH (x:Account) WHERE x.owner = t.o)",
        ),
        scott,
    );
    assert_rows(
        gpml_rows(
            "SELECT r.o FROM << {'o': 'Scott'} >> AS t, \
             GRAPH_TABLE (g MATCH (x:Account) WHERE x.owner = t.o COLUMNS (x.owner AS o)) AS r",
        ),
        scott,
    );
    // A predicate on an absent attribute keeps no node in Permissive mode and is an error in
    // Strict mode (#874).
    for query in [
        "SELECT * FROM GRAPH_TABLE (g MATCH (x) WHERE x.nope = 'Jay' COLUMNS (x.owner AS o)) AS r",
        "SELECT x.owner AS o FROM (g MATCH (x) WHERE x.nope = 'Jay')",
    ] {
        assert_rows(gpml_rows_absent(query), "<<  >>");
    }
    // A NULL predicate keeps no node either, in both modes.
    assert_rows(
        gpml_rows(
            "SELECT * FROM GRAPH_TABLE (g MATCH (x:Account) WHERE x.owner = NULL COLUMNS (x.owner AS o)) AS r",
        ),
        "<<  >>",
    );
    assert_rows(
        gpml_rows("SELECT x.owner AS o FROM (g MATCH (x:Account) WHERE x.owner = NULL)"),
        "<<  >>",
    );
    // Adjacent node patterns that fold into one node keep both filters and the WHERE.
    assert_rows(
        gpml_rows(
            "SELECT * FROM GRAPH_TABLE (g MATCH (x:Account)(x WHERE x.owner <> 'Jay') WHERE x.owner IN ('Jay', 'Mike') \
             COLUMNS (x.owner AS o)) AS r",
        ),
        "<< { 'o': 'Mike' } >>",
    );
    // A one-node path with a path mode keeps the WHERE.
    assert_rows(
        gpml_rows(
            "SELECT * FROM GRAPH_TABLE (g MATCH TRAIL (x:Account) WHERE x.owner = 'Jay' COLUMNS (x.owner AS o)) AS r",
        ),
        "<< { 'o': 'Jay' } >>",
    );
}

#[test]
fn a_name_is_resolved_alike_next_to_a_graph_match() {
    let graph = GraphBuilder::new()
        .node("x", ["N"], Some(Value::from(tuple![("n", 1), ("o", 5)])))
        .node("y", ["N"], Some(Value::from(tuple![("n", 2), ("o", 5)])))
        .build()
        .expect("graph");
    let graph = Value::from(Graph::from(graph));
    let t = "<< {'o': 1, 'x': {'n': 7}, 'k': 8} >> AS t";
    let table = |pattern: &str, column: &str| {
        format!("GRAPH_TABLE (g MATCH {pattern} COLUMNS ({column} AS k)) AS m")
    };
    for (query, expected) in [
        // A variable of the pattern is a name of its rows, whatever `t` has.
        (
            format!("SELECT VALUE x.n FROM {t}, (g MATCH (x) WHERE x.n = t.o)"),
            bag![1],
        ),
        (
            format!("SELECT VALUE X.n FROM (g MATCH (x) WHERE x.n = 2), {t}"),
            bag![2],
        ),
        (
            format!("SELECT VALUE x.n FROM {t}, (g MATCH (x WHERE x.n = 2)) AS m"),
            bag![2],
        ),
        // Any other name is not.
        (
            format!("SELECT VALUE k FROM {t}, (g MATCH (x WHERE x.n = 1))"),
            bag![8],
        ),
        // The columns of a GRAPH_TABLE are the names of its rows.
        (
            format!(
                "SELECT VALUE k FROM {t}, {}",
                table("(x WHERE x.n = 1)", "x.n")
            ),
            bag![1],
        ),
        (
            format!(
                "SELECT VALUE o FROM {t}, {}",
                table("(x WHERE x.n = 2)", "x.n")
            ),
            bag![1],
        ),
        // `o` is also a property of each element. A pattern reads it only as `x.o`.
        (
            format!(
                "SELECT VALUE m.k FROM {t}, {}",
                table("(x WHERE x.n = o)", "x.n")
            ),
            bag![1],
        ),
        (
            format!(
                "SELECT VALUE m.k FROM {t}, {}",
                table("(x WHERE x.n = 2)", "o")
            ),
            bag![1],
        ),
        (
            format!("SELECT VALUE x.n FROM {t}, (g MATCH (x WHERE x.n = o))"),
            bag![1],
        ),
        (
            format!(
                "SELECT VALUE t.k FROM {t} WHERE 1 IN (SELECT VALUE m.k FROM {})",
                table("(x WHERE x.n = o)", "x.n")
            ),
            bag![8],
        ),
        (
            format!(
                "SELECT VALUE x.n FROM {t}, \
                 (g MATCH (x WHERE EXISTS ((g MATCH (y WHERE y.n = o AND x.n = y.n)))))"
            ),
            bag![1],
        ),
    ] {
        for strict in [false, true] {
            let rows = run_query_over(graph.clone(), mode(strict), &query);
            assert_eq!(rows, Ok(Value::from(expected.clone())), "{query}, {strict}");
        }
    }
    // partiql-eval has no RIGHT JOIN.
    let columns = table("(x WHERE x.n = 2)", "x.n");
    let query = format!("SELECT VALUE o FROM {t} RIGHT JOIN {columns} ON true");
    let rows = vm_runner::run_vm(&graph, true, DEFAULT_MAX_GRAPH_BINDINGS, &query).result;
    assert_eq!(rows, Ok(Value::from(bag![1])));
}

#[test]
fn a_where_costs_one_unit_for_each_variable_it_reads() {
    let graph = GraphBuilder::new()
        .node("x", ["N"], Some(Value::from(tuple![("n", 1)])))
        .node("y", ["N"], Some(Value::from(tuple![("n", 2)])))
        .edge("xy", "x", "y", ["E"], None, EdgeDirection::Directed)
        .build()
        .expect("graph");
    let graph = Value::from(Graph::from(graph));
    let used = |filter: &str| {
        let query = format!(
            "SELECT t.k FROM << {{'k': 1}} >> AS t WHERE EXISTS \
             ((g MATCH (a) -[e]-> (b) WHERE {filter}))"
        );
        let (rows, used) = run_eval(graph.clone(), mode(false), &query, usize::MAX);
        let vm = vm_runner::run_vm(&graph, false, usize::MAX, &query);
        assert_eq!(rows, vm.result.map(sorted).map_err(|e| vec![e]), "{query}");
        assert!(rows.is_ok() && used == vm.used, "{query}: {rows:?}");
        used
    };
    // The one path is tested once, and a WHERE that reads nothing costs a unit.
    let rest = used("t.k = 1") - 1;
    for (filter, units) in [
        ("a.n = 1", 1),
        ("A.n = t.k AND a.n < 5", 1),
        ("a.n < b.n", 2),
        ("CASE WHEN a.n = 1 THEN b.n = 2 ELSE e.w END", 3),
        ("EXISTS (SELECT 1 FROM << 1, 2 >> AS v)", 1),
        ("EXISTS (SELECT 1 FROM << 1, 2 >> AS v WHERE v = b.n)", 1),
        (
            "a.n IN (SELECT VALUE v FROM << 1, 2 >> AS v WHERE v < b.n)",
            2,
        ),
        (
            "a.n = (SELECT MIN(v + b.n - 2) AS m FROM << 1, 2 >> AS v)",
            2,
        ),
    ] {
        assert_eq!(used(filter) - rest, units, "{filter}");
    }
}

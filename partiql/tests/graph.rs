use insta::assert_snapshot;
use partiql_catalog::catalog::PartiqlCatalog;
use partiql_eval::plan::EvaluationMode;
use partiql_extension_ion::decode::{IonDecodeResult, IonDecoderBuilder, IonDecoderConfig};

use crate::common::{compile, evaluate, lower, parse};
use partiql_extension_ion::Encoding;
use partiql_value::{tuple, Value};

mod common;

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
    let bindings = tuple![("g", graph)];

    let parsed =
        parse(query).map_err(|e| e.errors.iter().map(|e| e.to_string()).collect::<Vec<_>>())?;
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let lowered = lower(&catalog, &parsed)
        .map_err(|e| e.errors.iter().map(|e| e.to_string()).collect::<Vec<_>>())?;
    let plan = compile(mode, &catalog, lowered)
        .map_err(|e| e.errors.iter().map(|e| e.to_string()).collect::<Vec<_>>())?;
    let res = evaluate(plan, bindings.into())
        .map_err(|e| e.errors.iter().map(|e| e.to_string()).collect::<Vec<_>>())?;
    Ok(res.result)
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
            "Not yet implemented: MATCH pattern path variables are not yet supported.",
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
            "SELECT x.owner AS owner FROM << {'o': 'Scott'} >> AS t, (g MATCH (x WHERE x.owner = t.o))",
        )
        .expect("query");
        assert_eq!(rows.to_string(), "<< { 'owner': 'Scott' } >>");
        let correlated = run_graph_query(
            contents,
            mode(strict),
            "SELECT e.amount AS amount FROM << {'min': 10000000} >> AS t, (g MATCH (x) -[e WHERE e.amount >= t.\"min\"]-> (y))",
        )
        .expect("query");
        let literal = run_graph_query(
            contents,
            mode(strict),
            "SELECT e.amount AS amount FROM (g MATCH (x) -[e WHERE e.amount >= 10000000]-> (y))",
        )
        .expect("query");
        assert_eq!(correlated, literal);
        assert_ne!(correlated.to_string(), "<<  >>");
        // A pattern variable hides an earlier FROM item with the same name.
        let rows = run_graph_query(
            contents,
            mode(strict),
            "SELECT m.x.owner AS owner FROM << {'owner': 'nobody'} >> AS x, (g MATCH (x WHERE x.owner = 'Jay')) AS m",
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
}

/// The rules of GRAPH_TABLE that are checked before evaluation, each with its exact message.
#[test]
fn graph_table_errors() {
    let contents = include_str!("resources/gpml-paper-example.ion");
    let e2 = "element variable `x` can only be used in a property reference, such as `x.name`";
    let cases = [
        // G905 is not supported: COLUMNS is required.
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (x))",
            "GRAPH_TABLE needs a COLUMNS clause: add `COLUMNS (...)`, or write `(g MATCH ...)` without GRAPH_TABLE",
        ),
        (
            "SELECT x.owner FROM GRAPH_TABLE (g MATCH (x))",
            "GRAPH_TABLE needs a COLUMNS clause: add `COLUMNS (...)`, or write `(g MATCH ...)` without GRAPH_TABLE",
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
            "COLUMNS has two columns named `O`: rename one with AS",
        ),
        // COLUMNS belongs to GRAPH_TABLE.
        (
            "SELECT * FROM (g MATCH (x) COLUMNS (x.owner AS o))",
            "COLUMNS is only allowed in GRAPH_TABLE: write `GRAPH_TABLE (g MATCH ... COLUMNS (...))`",
        ),
        // Not yet implemented.
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (x) COLUMNS (COUNT(x.owner) AS c)) AS r",
            "Not yet implemented: aggregate functions in GRAPH_TABLE COLUMNS",
        ),
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (x) COLUMNS ((SELECT VALUE x.owner FROM << 1 >>) AS c)) AS r",
            "Not yet implemented: element variables in a subquery",
        ),
        // §4.7.5: a group reference needs an aggregate.
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (x) -[e]->{1,2} (y) COLUMNS (e.amount AS a)) AS r",
            "variable `e` is declared under a quantifier, so it binds a list here; use it inside an aggregate, such as `COUNT(e.id)`",
        ),
        // G041 is not supported: an element WHERE sees only its own element.
        (
            "SELECT * FROM GRAPH_TABLE (g MATCH (a) -[e WHERE e.amount > a.cap]-> (b) COLUMNS (e.amount AS a)) AS r",
            "this WHERE clause can only reference variables declared in its own pattern, and `a` is declared outside it; move the condition to the WHERE after the whole pattern",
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

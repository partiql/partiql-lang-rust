//! Queries from docs/graph-queries.md, run over the page's people graph, so that a change in
//! matching or in how work is charged fails a test instead of making the page wrong.

use partiql_catalog::catalog::PartiqlCatalog;
use partiql_catalog::context::SystemContext;
use partiql_eval::eval::BasicContext;
use partiql_eval::plan::EvaluationMode;
use partiql_value::{tuple, Bag, DateTime, EdgeDirection, Graph, GraphBuilder, Value};

use crate::common::{compile, lower, parse};

mod common;
mod vm_runner;

/// The graph of docs/graph-queries.md, as its `GraphBuilder` example builds it. Keep the two in
/// sync: a change to the example on the page does not change this copy.
fn people_graph() -> Value {
    use EdgeDirection::{Directed, Undirected};
    let props = |t| Some(Value::from(t));
    let graph = GraphBuilder::new()
        .node(
            "alice",
            ["Person"],
            props(tuple![("name", "Alice"), ("age", 34)]),
        )
        .node(
            "bob",
            ["Person"],
            props(tuple![("name", "Bob"), ("age", 29)]),
        )
        .node(
            "carol",
            ["Person", "Admin"],
            props(tuple![("name", "Carol")]),
        )
        .node("sea", ["City"], props(tuple![("name", "Seattle")]))
        .edge(
            "k1",
            "alice",
            "bob",
            ["Knows"],
            props(tuple![("since", 2019)]),
            Directed,
        )
        .edge(
            "k2",
            "bob",
            "carol",
            ["Knows"],
            props(tuple![("since", 2021)]),
            Directed,
        )
        .edge("f1", "alice", "carol", ["Friend"], None, Undirected)
        .edge("l1", "alice", "sea", ["LivesIn"], None, Directed)
        .edge("l2", "carol", "sea", ["LivesIn"], None, Directed)
        .edge("v1", "bob", "sea", Vec::<String>::new(), None, Directed)
        .build()
        .expect("a valid graph");
    Value::from(Graph::from(graph))
}

/// Runs `query` over the people graph, bound to `g`, with a graph budget of `limit`. On failure
/// returns the message of every error, from whichever stage failed first.
fn run(mode: EvaluationMode, query: &str, limit: usize) -> Result<Value, Vec<String>> {
    let strict = mode == EvaluationMode::Strict;
    let parsed = parse(query).map_err(|e| messages(&e.errors))?;
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let lowered = lower(&catalog, &parsed).map_err(|e| messages(&e.errors))?;
    let plan = compile(mode, &catalog, lowered).map_err(|e| messages(&e.errors))?;
    let sys = SystemContext {
        now: DateTime::from_system_now_utc(),
    };
    let ctx =
        BasicContext::new(tuple![("g", people_graph())].into(), sys).with_max_graph_bindings(limit);
    vm_runner::checked(
        &people_graph(),
        strict,
        limit,
        query,
        || {
            plan.execute(&ctx)
                .map(|r| sorted(r.result))
                .map_err(|e| messages(&e.errors))
        },
        |v| v,
    )
}

/// The message of each error.
fn messages(errors: &[impl ToString]) -> Vec<String> {
    errors.iter().map(ToString::to_string).collect()
}

/// `value` with the elements of a bag in `Value`'s total order. Bag equality already ignores
/// order, so this only makes a failing assertion's two sides easier to compare.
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

/// The result of `query` in both modes, with `limit`, which must be the same in each.
#[track_caller]
fn both_modes(query: &str, limit: usize) -> Result<Value, Vec<String>> {
    let permissive = run(EvaluationMode::Permissive, query, limit);
    let strict = run(EvaluationMode::Strict, query, limit);
    assert_eq!(permissive, strict, "`{query}` differs between modes");
    permissive
}

/// The rows of `query`, with the default budget.
#[track_caller]
fn rows(query: &str) -> Value {
    both_modes(query, partiql_eval::eval::DEFAULT_MAX_GRAPH_BINDINGS)
        .unwrap_or_else(|e| panic!("`{query}` failed: {e:?}"))
}

/// `expected`, a PartiQL literal, as a sorted value.
#[track_caller]
fn literal(expected: &str) -> Value {
    let parsed = parse(expected).expect("parse");
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let lowered = lower(&catalog, &parsed).expect("lower");
    let plan = compile(EvaluationMode::Strict, &catalog, lowered).expect("compile");
    let sys = SystemContext {
        now: DateTime::from_system_now_utc(),
    };
    let ctx = BasicContext::new(tuple![].into(), sys);
    sorted(plan.execute(&ctx).expect("evaluate").result)
}

/// Asserts that `query` returns the rows of the literal `expected`, the same in both modes.
#[track_caller]
fn assert_query_rows(query: &str, expected: &str) {
    assert_eq!(rows(query), literal(expected), "`{query}`");
}

#[test]
fn the_budget_example() {
    // "The work budget": with a budget of 40, two path patterns of people fit once, but not
    // once for each of three rows.
    let people = "GRAPH_TABLE (g MATCH (a:Person), (b:Person) COLUMNS (1 AS k)) AS r";
    let once = format!("SELECT COUNT(*) AS n FROM << 1 >> AS t, {people}");
    assert_eq!(both_modes(&once, 40), Ok(literal("<< { 'n': 9 } >>")));
    let three = format!("SELECT COUNT(*) AS n FROM << 1, 2, 3 >> AS t, {people}");
    assert_eq!(
        both_modes(&three, 40),
        Err(vec![
            "the query's graph matching passed its limit of 40 units of work (max_graph_bindings) at path pattern 2 of 2".to_string()
        ])
    );
    // The example before it: three path patterns pass a budget of 30, and fit in 1,000.
    let cross = "SELECT COUNT(*) AS n FROM GRAPH_TABLE (g MATCH (a:Person), (b:Person), (c:Person) COLUMNS (1 AS k)) AS r";
    assert_eq!(
        both_modes(cross, 30),
        Err(vec![
            "the query's graph matching passed its limit of 30 units of work (max_graph_bindings) at path pattern 2 of 3".to_string()
        ])
    );
    assert_eq!(both_modes(cross, 1_000), Ok(literal("<< { 'n': 27 } >>")));
}

#[test]
fn path_mode_counts() {
    // "Path modes": three steps from Alice along any edge. Ignoring direction, the graph is
    // complete on four nodes: WALK 3·3·3, TRAIL 3·2·2, ACYCLIC 3·2·1, SIMPLE 6 + 6.
    let count = |mode: &str| {
        rows(&format!(
            "SELECT VALUE COUNT(*) FROM GRAPH_TABLE (g MATCH {mode} (a WHERE a.name = 'Alice') - (b) - (c) - (d) COLUMNS (1 AS k)) AS r"
        ))
    };
    assert_eq!(count(""), literal("<< 27 >>"));
    assert_eq!(count("WALK"), literal("<< 27 >>"));
    assert_eq!(count("TRAIL"), literal("<< 12 >>"));
    assert_eq!(count("ACYCLIC"), literal("<< 6 >>"));
    assert_eq!(count("SIMPLE"), literal("<< 12 >>"));
    // The three-step paths back to Alice: TRAIL and SIMPLE keep the same six, ACYCLIC none.
    let back = |mode: &str| {
        rows(&format!(
            "SELECT * FROM GRAPH_TABLE (g MATCH {mode} (a WHERE a.name = 'Alice') - (b) - (c) - (d) WHERE SAME(a, d) COLUMNS (b.name AS b, c.name AS c)) AS r"
        ))
    };
    let six = "<< { 'b': 'Carol', 'c': 'Seattle' }, { 'b': 'Carol', 'c': 'Bob' }, \
               { 'b': 'Bob', 'c': 'Carol' }, { 'b': 'Bob', 'c': 'Seattle' }, \
               { 'b': 'Seattle', 'c': 'Carol' }, { 'b': 'Seattle', 'c': 'Bob' } >>";
    assert_eq!(back("TRAIL"), literal(six));
    assert_eq!(back("SIMPLE"), literal(six));
    assert_eq!(back("ACYCLIC"), literal("<<  >>"));
    // "Writing a path mode": the `(g MATCH ...)` form, with `a.name = d.name` for `SAME(a, d)`,
    // finds the same six.
    assert_eq!(
        rows("SELECT b.name AS b, c.name AS c FROM (g MATCH TRAIL (a WHERE a.name = 'Alice') - (b) - (c) - (d) WHERE a.name = d.name)"),
        literal(six)
    );
}

#[test]
fn simple_keeps_the_out_and_back_paths() {
    // "SIMPLE": the last node may be the first, and edges are not checked, so SIMPLE keeps the
    // three two-step paths that go out and back to Alice over one edge. TRAIL drops them.
    let out_and_back = |mode: &str| {
        rows(&format!(
            "SELECT * FROM GRAPH_TABLE (g MATCH {mode} (a WHERE a.name = 'Alice') -[e]- (b) -[f]- (c) WHERE SAME(a, c) COLUMNS (ELEMENT_ID(e) AS e, ELEMENT_ID(f) AS f)) AS r"
        ))
    };
    let three =
        "<< { 'e': 'f1', 'f': 'f1' }, { 'e': 'k1', 'f': 'k1' }, { 'e': 'l1', 'f': 'l1' } >>";
    assert_eq!(out_and_back("WALK"), literal(three));
    assert_eq!(out_and_back("SIMPLE"), literal(three));
    assert_eq!(out_and_back("TRAIL"), literal("<<  >>"));
    assert_eq!(out_and_back("ACYCLIC"), literal("<<  >>"));
}

#[test]
fn each_path_pattern_checks_its_own_mode() {
    // "Writing a path mode": in one ACYCLIC pattern two steps cannot return to Alice; split
    // into two ACYCLIC patterns, each step is checked on its own.
    assert_query_rows(
        "SELECT * FROM GRAPH_TABLE (g MATCH ACYCLIC (a WHERE a.name = 'Alice') - (b) - (c) WHERE SAME(a, c) COLUMNS (b.name AS b)) AS r",
        "<<  >>",
    );
    assert_query_rows(
        "SELECT * FROM GRAPH_TABLE (g MATCH ACYCLIC (a WHERE a.name = 'Alice') - (b), ACYCLIC (b) - (c) WHERE SAME(a, c) COLUMNS (b.name AS b)) AS r",
        "<< { 'b': 'Bob' }, { 'b': 'Carol' }, { 'b': 'Seattle' } >>",
    );
}

#[test]
fn quoted_and_unquoted_variable_names() {
    // "Common errors": today an unquoted name ignores case and a quoted one matches exactly,
    // and the later occurrence is compared with the earlier one as written. One variable needs a self loop, which this graph does not have;
    // two variables match the 5 directed edges.
    let count = |pattern: &str| {
        rows(&format!(
            "SELECT VALUE COUNT(*) FROM GRAPH_TABLE (g MATCH {pattern} COLUMNS (1 AS k)) AS r"
        ))
    };
    assert_eq!(count("(x) -> (X)"), literal("<< 0 >>"));
    assert_eq!(count("(x) -> (y)"), literal("<< 5 >>"));
    assert_eq!(count(r#"("x") -> ("X")"#), literal("<< 5 >>"));
    assert_eq!(count(r#"("x") -> (X)"#), literal("<< 0 >>"));
    assert_eq!(count(r#"(x) -> ("X")"#), literal("<< 5 >>"));
    assert_eq!(count(r#"(X) -> ("X")"#), literal("<< 0 >>"));
    assert_eq!(count(r#"(X) -> ("x")"#), literal("<< 5 >>"));
}

#[test]
fn path_length_inside_a_group_aggregate() {
    // PATH_LENGTH(p) inside an aggregate over a group variable reads the match's path: for
    // each element of `k`, its `since` plus the path's length.
    assert_query_rows(
        "SELECT * FROM GRAPH_TABLE (g MATCH p = (a WHERE a.name = 'Alice') -[k:Knows]->{1,2} (b) \
         COLUMNS (b.name AS b, SUM(k.since + PATH_LENGTH(p)) AS s)) AS r",
        "<< { 'b': 'Bob', 's': 2020 }, { 'b': 'Carol', 's': 4044 } >>",
    );
}

#[test]
fn planning_errors_in_the_common_errors_table() {
    let gt = |pattern: &str, columns: &str| {
        format!("SELECT * FROM GRAPH_TABLE (g MATCH {pattern} COLUMNS ({columns})) AS r")
    };
    let cases = [
        (
            gt("TRAIL (a) ((b))*", "a.name AS a"),
            "the unbounded quantifier `*` repeats a path that can match no edge, so it could repeat without end: put an edge in it, or give an upper bound",
        ),
        (
            gt("TRAIL -[:Knows]->*", "1 AS k"),
            "path pattern 1 can match an empty path: give its quantifier a lower bound of at least 1, or add a node pattern outside the quantifier",
        ),
        (
            gt("(a) (TRAIL () -[:Knows]-> ())* (b)", "b.name AS b"),
            "a path mode inside the repeated part applies to each repetition, so it does not bound `*`: put the mode around the quantified part, as in `TRAIL (a) (() -[e]-> ())* (b)`, write ANY SHORTEST before the path pattern to keep one shortest path per pair of end nodes, or give an upper bound such as `{1,10}`",
        ),
        (
            gt(
                "p = (a) -> (b)",
                "(SELECT VALUE PATH_LENGTH(p) FROM << 1 >> AS x) AS n",
            ),
            "Not yet implemented: path variables in a subquery",
        ),
    ];
    for (query, message) in &cases {
        assert_eq!(
            both_modes(query, 1_000),
            Err(vec![message.to_string()]),
            "`{query}`"
        );
    }
    // The fixes the table gives run.
    assert_query_rows(
        &gt(
            "TRAIL (a WHERE a.name = 'Alice') (-[:Knows]->)* (b)",
            "b.name AS b",
        ),
        "<< { 'b': 'Alice' }, { 'b': 'Bob' }, { 'b': 'Carol' } >>",
    );
    assert_query_rows(
        &gt(
            "TRAIL (a WHERE a.name = 'Alice') (() -[:Knows]-> ())* (b)",
            "b.name AS b",
        ),
        "<< { 'b': 'Alice' }, { 'b': 'Bob' }, { 'b': 'Carol' } >>",
    );
}

#[test]
fn an_absent_property_in_the_common_errors_table() {
    let query = "SELECT * FROM GRAPH_TABLE (g MATCH (p:Person) COLUMNS (p.age AS age)) AS r";
    let limit = partiql_eval::eval::DEFAULT_MAX_GRAPH_BINDINGS;
    assert_eq!(
        run(EvaluationMode::Strict, query, limit),
        Err(vec![
            "Illegal State: path step `.age` found no value in a value of type `STRUCT`"
                .to_string()
        ]),
    );
    assert_eq!(
        run(EvaluationMode::Permissive, query, limit),
        Ok(literal("<< { 'age': 34 }, { 'age': 29 }, {} >>")),
    );
    // The fix the table gives runs in both modes.
    assert_query_rows(
        "SELECT * FROM GRAPH_TABLE (g MATCH (p:Person WHERE PROPERTY_EXISTS(p, age)) COLUMNS (p.age AS age)) AS r",
        "<< { 'age': 34 }, { 'age': 29 } >>",
    );
}

#[test]
fn the_seeded_start_example_gives_the_documented_rows() {
    // "Finding the start of a path": this checks only the documented rows, which the scan also
    // gives. `graph_seed.rs` checks that the index is used and matches the scan.
    assert_query_rows(
        "SELECT t.n, r.knows FROM << {'n': 1}, {'n': 2} >> AS t, GRAPH_TABLE (g MATCH (a WHERE a.name = 'Alice') -[:Knows]-> (b) COLUMNS (b.name AS knows)) AS r",
        "<< { 'n': 1, 'knows': 'Bob' }, { 'n': 2, 'knows': 'Bob' } >>",
    );
}

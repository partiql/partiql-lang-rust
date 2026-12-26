//! When two names in a graph pattern are one variable: when they are equal ignoring case, unless
//! both are quoted, in any order. A name that would be two different variables is an error.

use partiql_catalog::catalog::PartiqlCatalog;
use partiql_eval::plan::EvaluationMode;
use partiql_value::{tuple, EdgeDirection, Graph, GraphBuilder, Value};

use crate::common::{compile, lower, parse, CountingContext};

mod common;
mod vm_runner;

const NAMES: [&str; 4] = ["x", "X", "\"x\"", "\"X\""];

/// The edges 1 -> 1, 1 -> 2 and 2 -> 3, each node with its number as `id`.
fn graph() -> Value {
    let mut g = GraphBuilder::new();
    for id in 1..=3 {
        g = g.node(id.to_string(), ["N"], Some(Value::from(tuple![("id", id)])));
    }
    for (i, (from, to)) in [("1", "1"), ("1", "2"), ("2", "3")].iter().enumerate() {
        let directed = EdgeDirection::Directed;
        g = g.edge(format!("e{i}"), *from, *to, ["E"], None, directed);
    }
    Value::from(Graph::from(g.build().expect("graph")))
}

/// How many rows `query` gives, or the error of planning it, the same in both modes and on both
/// engines.
fn count(query: &str) -> Result<usize, String> {
    let graph = graph();
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let lowered = match lower(&catalog, &parse(query).expect("parse")) {
        Ok(lowered) => lowered,
        Err(error) => {
            let vm = vm_runner::run_vm(&graph, false, 1_000, query);
            assert!(vm.result.is_err(), "{query}");
            return Err(error.errors[0].to_string());
        }
    };
    let [permissive, strict] = [
        (EvaluationMode::Permissive, false),
        (EvaluationMode::Strict, true),
    ]
    .map(|(mode, strict)| {
        let plan = compile(mode, &catalog, lowered.clone()).expect("compile");
        let ctx = CountingContext::new(tuple![("g", graph.clone())].into(), 1_000);
        let rows = plan.execute(&ctx).expect("result").result;
        let vm = vm_runner::run_vm(&graph, strict, 1_000, query);
        assert_eq!(rows, vm.result.expect("VM result"), "{query}");
        rows.into_iter().count()
    });
    assert_eq!(permissive, strict, "{query}");
    Ok(permissive)
}

/// How many matches `pattern` has, or the error of planning it, the same in both forms.
fn matches(pattern: &str) -> Result<usize, String> {
    let table = count(&format!(
        "SELECT 1 AS c FROM GRAPH_TABLE (g MATCH {pattern} COLUMNS (1 AS c)) AS r"
    ));
    assert_eq!(table, count_match_form(pattern), "{pattern}");
    table
}

fn count_match_form(pattern: &str) -> Result<usize, String> {
    count(&format!("SELECT 1 AS c FROM (g MATCH {pattern}) AS r"))
}

fn is_ambiguous(result: Result<usize, String>) -> bool {
    result.is_err_and(|e| e.contains("which are different variables"))
}

#[test]
fn two_names_are_one_variable_in_either_order() {
    for first in NAMES {
        for second in NAMES {
            let both_quoted = first.starts_with('"') && second.starts_with('"');
            let one = !both_quoted || first == second;
            // One variable matches only the edge from a node to itself.
            let expected = Ok(if one { 1 } else { 3 });
            assert_eq!(matches(&format!("({first}) -> ({second})")), expected);
            // In two path patterns, one variable joins them.
            let expected = Ok(if one { 3 } else { 9 });
            assert_eq!(matches(&format!("({first}), ({second})")), expected);
        }
    }
}

#[test]
fn a_reference_finds_every_spelling_of_its_variable() {
    for first in NAMES {
        for second in NAMES {
            let one = matches(&format!("({first}) -> ({second})")) == Ok(1);
            for name in NAMES {
                let quoted = name.starts_with('"');
                let pattern = format!("({first}) -> ({second}) WHERE {name}.id = 1");
                if one
                    && (!quoted
                        || [first, second]
                            .iter()
                            .any(|n| n.trim_matches('"') == name.trim_matches('"')))
                {
                    assert_eq!(matches(&pattern), Ok(1), "{pattern}");
                    let inside = format!("({first} WHERE {name}.id = 1) -> ({second})");
                    assert_eq!(matches(&inside), Ok(1), "{inside}");
                } else if !one && !quoted {
                    assert!(is_ambiguous(matches(&pattern)), "{pattern}");
                } else if !one {
                    // 1 -> 1 and 1 -> 2, or 1 -> 1
                    let expected = if name == first { 2 } else { 1 };
                    assert_eq!(count_match_form(&pattern), Ok(expected), "{pattern}");
                }
                // Left out: `(x) -> (x) WHERE "X".id = 1`. No spelling is `"X"`, so nothing declares
                // the name, and the engines do not treat such a name alike in any query (#1042).
            }
        }
    }
}

#[test]
fn a_name_of_two_variables_is_an_error_in_any_order() {
    let names = ["x", "\"x\"", "\"X\""];
    for [a, b, c] in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        let [a, b, c] = [names[a], names[b], names[c]];
        for pattern in [
            format!("({a}) -> ({b}) -> ({c})"),
            format!("({a}), ({b}), ({c})"),
        ] {
            assert!(is_ambiguous(matches(&pattern)), "{pattern}");
        }
    }
    assert_eq!(
        matches("(\"x\") -> (X) -> (\"X\")"),
        Err("variable `X` can be `\"x\"` or `\"X\"`, which are different variables: put the one you mean in quotes".to_string())
    );
}

/// A subquery finds the variable by any spelling too, and a name of its own hides it.
#[test]
fn a_subquery_reads_the_variable_by_any_spelling() {
    let graph = graph();
    for (pattern, name, expected) in [
        ("(x) -> (\"X\")", "\"X\"", vec!["{ 'i': 1 }"]),
        ("(\"X\") -> (x)", "\"x\"", vec!["{ 'i': 1 }"]),
        ("(\"X\") -> (x)", "x", vec!["{ 'i': 1 }"]),
    ] {
        let test = |own: &str| {
            format!("EXISTS(SELECT 1 FROM << {{'id': 7}} >> AS {own} WHERE {name}.id = 1)")
        };
        for (own, expected) in [("t", expected), (name, vec![])] {
            let query = format!(
                "SELECT VALUE {{'i': 1}} FROM (g MATCH {pattern} WHERE {}) AS r",
                test(own)
            );
            let vm = vm_runner::run_vm(&graph, false, 1_000, &query).result;
            let shown = |v: Value| v.into_iter().map(|v| v.to_string()).collect::<Vec<_>>();
            assert_eq!(vm.map(shown).expect("VM result"), expected, "{query}");
            let catalog = PartiqlCatalog::default().to_shared_catalog();
            let lowered = lower(&catalog, &parse(&query).expect("parse")).expect(&query);
            let plan = compile(EvaluationMode::Permissive, &catalog, lowered).expect("compile");
            let ctx = CountingContext::new(tuple![("g", graph.clone())].into(), 1_000);
            assert_eq!(
                shown(plan.execute(&ctx).expect("result").result),
                expected,
                "{query}"
            );
        }
    }
}

/// A subquery binds every variable of the pattern by its own name, also two that differ only in
/// case, and a list. A `SELECT *` in it lists none of them.
#[test]
fn a_subquery_next_to_names_that_differ_in_case() {
    // The edges are 1 to 1, 1 to 2 and 2 to 3.
    for (condition, expected) in [
        ("EXISTS (SELECT 1 FROM << 2 >> AS o WHERE \"X\".id = o)", 1),
        ("EXISTS (SELECT 1 FROM << 1 >> AS o WHERE \"x\".id = o)", 2),
        (
            "EXISTS (SELECT 1 FROM (SELECT * FROM << {'q': 1} >> AS o) AS u WHERE u = {'q': 1})",
            3,
        ),
    ] {
        for step in ["->", "-[e]->{1,1}"] {
            let pattern = format!("(\"x\") {step} (\"X\") WHERE {condition}");
            assert_eq!(count_match_form(&pattern), Ok(expected), "{pattern}");
        }
    }
}

//! Subqueries of an expression run where it reads them, so one in an operand that is skipped does
//! not run, and an error in it is not raised.

use partiql_catalog::catalog::PartiqlCatalog;
use partiql_eval::env::basic::MapBindings;
use partiql_eval::eval::DEFAULT_MAX_GRAPH_BINDINGS;
use partiql_eval::plan::EvaluationMode;
use partiql_value::{bag, list, tuple, Bag, Value};

mod common;
mod vm_runner;

/// The rows of `g`.
fn rows() -> Value {
    Value::from(list![
        tuple![("a", 1), ("b", 10)],
        tuple![("a", 2), ("b", 20)],
        tuple![("a", 3), ("b", 30)]
    ])
}

/// `query` gives `expected` on both engines, an error when `None`.
#[track_caller]
fn both(query: &str, strict: bool, expected: Option<Bag>) {
    let g = rows();
    let mode = match strict {
        true => EvaluationMode::Strict,
        false => EvaluationMode::Permissive,
    };
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = common::parse(query).expect("parse");
    let logical = common::lower(&catalog, &parsed).expect("lower");
    let plan = common::compile(mode, &catalog, logical).expect("plan");
    let bindings = MapBindings::from(tuple![("g", g.clone())]);
    let eval = common::evaluate(plan, bindings).map(|e| e.result);
    let vm = vm_runner::run_vm(&g, strict, DEFAULT_MAX_GRAPH_BINDINGS, query).result;
    let expected = expected.map(Value::from);
    assert_eq!(
        eval.ok(),
        expected,
        "partiql-eval, strict {strict}: `{query}`"
    );
    assert_eq!(
        vm.clone().ok(),
        expected,
        "partiql-vm, strict {strict}: `{query}`: {vm:?}"
    );
}

/// Subqueries that fail in strict mode, uncorrelated and correlated with `t`.
const FAILS: [&str; 6] = [
    "EXISTS(SELECT VALUE CAST('x' AS INT) FROM <<1>> AS q)",
    "EXISTS(SELECT VALUE CAST('x' AS INT) + t.a FROM <<1>> AS q)",
    "(SELECT CAST('x' AS INT) AS v FROM g AS u) = 1",
    "(SELECT CAST('x' AS INT) AS v FROM g AS u WHERE u.a = t.a) = 1",
    "t.a IN (SELECT CAST('x' AS INT) AS v FROM g AS u)",
    "t.a IN (SELECT VALUE CAST('x' AS INT) FROM g AS u WHERE u.a = t.a)",
];

#[test]
fn a_subquery_of_a_skipped_operand_does_not_run() {
    for fails in FAILS {
        // It fails when it runs
        both(
            &format!("SELECT VALUE t.b FROM g AS t WHERE {fails}"),
            true,
            None,
        );
        for (query, expected) in [
            (
                format!("SELECT VALUE t.b FROM g AS t WHERE t.a > 5 AND {fails}"),
                bag![],
            ),
            (
                format!("SELECT VALUE t.b FROM g AS t WHERE t.a < 5 OR {fails}"),
                bag![10, 20, 30],
            ),
            (
                format!("SELECT VALUE (t.a > 5 AND {fails}) FROM g AS t"),
                bag![false, false, false],
            ),
            (
                format!("SELECT VALUE NOT (t.a < 5 OR {fails}) FROM g AS t"),
                bag![false, false, false],
            ),
            (
                format!("SELECT VALUE [t.a, t.a > 5 AND {fails}, t.b] FROM g AS t WHERE t.a = 2"),
                bag![list![2, false, 20]],
            ),
            (
                format!("SELECT VALUE COALESCE(t.b, {fails}) FROM g AS t"),
                bag![10, 20, 30],
            ),
            (
                format!(
                    "SELECT VALUE t.b FROM <<1>> AS u INNER JOIN g AS t ON t.a > 5 AND {fails}"
                ),
                bag![],
            ),
            (
                format!("SELECT VALUE t.b FROM <<1>> AS u INNER JOIN g AS t ON t.a < 5 OR {fails}"),
                bag![10, 20, 30],
            ),
        ] {
            both(&query, true, Some(expected.clone()));
            both(&query, false, Some(expected));
        }
    }
}

#[test]
fn a_subquery_runs_for_the_rows_that_need_it() {
    let sum = "(SELECT SUM(u.b) AS s FROM g AS u WHERE u.a <= t.a)";
    for (expr, expected) in [
        (format!("t.a > 1 AND {sum} > 30"), bag![false, false, true]),
        (format!("t.a = 1 OR {sum} > 30"), bag![true, false, true]),
        (
            format!("COALESCE(NULLIF(t.a, 2), {sum} + 0)"),
            bag![1, 30, 3],
        ),
        // The operands around a subquery keep their values while it runs
        (
            format!("(t.a * 100 + {sum}) - (t.b * 2 + {sum})"),
            bag![80, 160, 240],
        ),
        (
            format!("[CAST(t.a AS STRING) || '<', {sum} + 0, 'b' || CAST(t.b AS STRING)]"),
            bag![
                list!["1<", 10, "b10"],
                list!["2<", 30, "b20"],
                list!["3<", 60, "b30"]
            ],
        ),
        (
            "t.b * 1000 + (SELECT MAX(u.a * 2 + (SELECT MIN(w.b * 3) AS m FROM g AS w \
             WHERE w.a >= t.a)) AS m FROM g AS u WHERE u.b + 1 > t.b)"
                .to_string(),
            bag![10036, 20066, 30096],
        ),
    ] {
        both(
            &format!("SELECT VALUE {expr} FROM g AS t"),
            false,
            Some(expected),
        );
    }
}

/// A catalog object read as a value is a subquery too, shared by every place that reads it, at any
/// depth.
#[test]
fn a_catalog_object_is_read_from_every_depth() {
    let query = "SELECT VALUE (t.a * 10 + COLL_COUNT(g)) + \
                 (SELECT MAX(u.a * 100 + COLL_COUNT(g) * 1000) AS m FROM g AS u WHERE u.a <= t.a) \
                 FROM g AS t WHERE t.a > 5 OR CARDINALITY(g) = 3";
    both(query, false, Some(bag![3113, 3223, 3333]));
    both(query, true, Some(bag![3113, 3223, 3333]));
}

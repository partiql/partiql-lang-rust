//! An expression that is a GROUP BY key reads the key in every clause after GROUP BY. The keys can be NULL or MISSING, which
//! `=` takes as equal, so these compare the printed values. Every expected value is what PartiQL Kotlin 1.9.0 gives, unless a
//! comment says otherwise.

use itertools::Itertools;
use partiql_eval::plan::EvaluationMode;
use partiql_value::Value;
use vm_runner::run_vm;

#[allow(dead_code)]
mod common;
use common::TestError;
#[allow(dead_code)]
mod vm_runner;

/// Whether to run in strict mode.
const BOTH: [bool; 2] = [false, true];

/// The results of `query` on partiql-eval and on partiql-vm, printed. The rows of a bag are sorted, as their order is open.
#[track_caller]
fn run(query: &str, strict: bool) -> [String; 2] {
    let mode = if strict {
        EvaluationMode::Strict
    } else {
        EvaluationMode::Permissive
    };
    let eval = match common::eval_query(query, mode).map(|evaluated| evaluated.result) {
        Ok(value) => print(&value),
        Err(TestError::Eval(_)) => "error".to_string(),
        Err(err) => panic!("{query}: {err}"),
    };
    let vm = run_vm(&Value::Missing, strict, usize::MAX, query).result;
    [
        eval,
        vm.map_or_else(|_| "error".to_string(), |value| print(&value)),
    ]
}

fn print(value: &Value) -> String {
    match value {
        Value::Bag(rows) => {
            let rows = rows.iter().map(|row| format!("{row:?}")).sorted();
            format!("<<{}>>", rows.format(", "))
        }
        value => format!("{value:?}"),
    }
}

#[track_caller]
fn assert_values(modes: &[bool], cases: &[(&str, &str)]) {
    for (query, expected) in cases {
        for &strict in modes {
            assert_eq!(
                run(query, strict),
                [*expected; 2],
                "{query}, strict {strict}"
            );
        }
    }
}

/// The query's clauses after GROUP BY read a key as it is in the group, where MISSING is NULL.
#[test]
fn a_path_that_is_a_group_key_reads_the_key() {
    let rows =
        "[{'k': 1, 'v': 10}, {'k': NULL, 'v': 20}, {'v': 30}, {'k': 2, 'v': NULL}, {'k': 2}, \
                {'k': NULL, 'v': NULL}, {}]";
    let cases = [
        ("SELECT VALUE v.k", "v.k", "<<1, 2, NULL>>"),
        ("SELECT VALUE [v.k]", "v.k", "<<[1], [2], [NULL]>>"),
        ("SELECT VALUE v.k + 1", "v.k", "<<2, 3, NULL>>"),
        ("SELECT VALUE v.k + 1", "v.k + 1", "<<2, 3, NULL>>"),
        ("SELECT VALUE v.k + 1 + 1", "v.k + 1", "<<3, 4, NULL>>"),
        (
            "SELECT VALUE v.k + v.v",
            "v.k, v.v",
            "<<11, NULL, NULL, NULL, NULL>>",
        ),
        ("SELECT VALUE v.k", "v.k AS v", "<<1, 2, NULL>>"),
        ("SELECT VALUE COUNT(*)", "v.k HAVING v.k IS MISSING", "<<>>"),
        ("SELECT VALUE COUNT(*)", "v.k HAVING v.k IS NULL", "<<4>>"),
        ("SELECT VALUE COUNT(*)", "v.k HAVING v.k = 1", "<<1>>"),
        (
            "SELECT VALUE COUNT(*)",
            "v.k HAVING v.k + 1 > 1",
            "<<1, 2>>",
        ),
        (
            "SELECT VALUE COUNT(*)",
            "v.k HAVING SUM(v.k) IS NULL",
            "<<4>>",
        ),
        (
            "SELECT VALUE v.k",
            "v.k + 1, v.k HAVING v.k + 1 = 2",
            "<<1>>",
        ),
        ("SELECT VALUE COUNT(*)", "v.k ORDER BY v.k", "[1, 2, 4]"),
        (
            "SELECT VALUE COUNT(*)",
            "v.k ORDER BY v.k DESC",
            "[4, 2, 1]",
        ),
        (
            "SELECT VALUE COUNT(*)",
            "v.k ORDER BY v.k + 1 DESC",
            "[4, 2, 1]",
        ),
        (
            "SELECT VALUE COUNT(*)",
            "v.k AS x ORDER BY v.k",
            "[1, 2, 4]",
        ),
        // The key `v.k` is NULL where it was MISSING, and the second key reads the first
        (
            "SELECT VALUE v.k IS MISSING",
            "v.k, v.k IS MISSING",
            "<<false, false, false, false>>",
        ),
        (
            "SELECT VALUE v.k IS MISSING",
            "v.k IS MISSING, v.k",
            "<<false, false, false, false>>",
        ),
        (
            "SELECT VALUE v.k IS MISSING",
            "v.k IS MISSING",
            "<<false, true>>",
        ),
        // As in SELECT, a key with an alias is a key (spec section 11.2.1). PartiQL Kotlin finds no such group
        ("SELECT VALUE x", "v.k AS x HAVING v.k = 2", "<<2>>"),
    ];
    for (select, keys, expected) in cases {
        let query = format!("{select} FROM {rows} AS v GROUP BY {keys}");
        assert_values(&[false], &[(&query, expected)]);
        assert_values(&[true], &[(&query, "error")]);
    }
    // Each path has a value, so strict mode gives no error
    let rows = "[{'k': 1, 's': {'a': 3}}, {'k': NULL, 's': {'a': 4}}]";
    let cases = [
        ("SELECT VALUE v.k + 1", "v.k", "<<2, NULL>>"),
        ("SELECT VALUE COUNT(*)", "v.k HAVING v.k IS NULL", "<<1>>"),
        ("SELECT VALUE v.s.a", "v.s.a HAVING v.s.a = 3", "<<3>>"),
        ("SELECT VALUE v.k", "v.k ORDER BY v.k DESC", "[NULL, 1]"),
        ("SELECT VALUE (v.s).a", "v.s", "<<3, 4>>"),
    ];
    for (select, keys, expected) in cases {
        let query = format!("{select} FROM {rows} AS v GROUP BY {keys}");
        assert_values(&BOTH, &[(&query, expected)]);
    }
}

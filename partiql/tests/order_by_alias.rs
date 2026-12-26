//! ORDER BY names a SELECT alias: both engines sort by the projected expression.

use crate::common::{eval_query, TestError};
use crate::vm_runner::run_vm;
use partiql_eval::plan::EvaluationMode;
use partiql_value::Value;

mod common;
mod vm_runner;

/// Sorted by `a`, by `s` or by `b.c`, these rows are in the order 2, 3, 1 of `id`.
const T: &str = "<< {'id': 1, 'a': 3, 'b': {'c': 3}, 's': 'c'},
                    {'id': 2, 'a': 1, 'b': {'c': 1}, 's': 'a'},
                    {'id': 3, 'a': 2, 'b': {'c': 2}, 's': 'b'} >> AS t";

/// Rows whose `a` is NULL or absent.
const N: &str = "<< {'id': 1, 'a': 3}, {'id': 2, 'a': NULL}, {'id': 3, 'a': 2}, {'id': 4} >> AS t";

/// `SUM(v)` per `k` is 40, 10, 50, 20, 60, 30 for `k` from 1 to 6: neither order of the sums is
/// an order of the keys.
const G: &str = "<< {'k': 1, 'v': 15}, {'k': 2, 'v': 10}, {'k': 3, 'v': 50}, {'k': 1, 'v': 25},
                    {'k': 4, 'v': 20}, {'k': 5, 'v': 60}, {'k': 6, 'v': 30} >> AS t";

/// Checks the rows of `query`, in order, on both engines and in both modes. `expected` is a
/// PartiQL list.
#[track_caller]
fn check(query: &str, expected: &str) {
    for (strict, mode) in [
        (false, EvaluationMode::Permissive),
        (true, EvaluationMode::Strict),
    ] {
        check_mode(query, expected, strict, mode);
    }
}

#[track_caller]
fn check_permissive(query: &str, expected: &str) {
    check_mode(query, expected, false, EvaluationMode::Permissive);
}

#[track_caller]
fn check_mode(query: &str, expected: &str, strict: bool, mode: EvaluationMode) {
    let expected = eval_query(expected, EvaluationMode::Permissive)
        .expect("a list")
        .result;
    let eval = eval_query(query, mode).expect("evaluates").result;
    assert_eq!(
        eval, expected,
        "partiql-eval, strict: {strict}, for `{query}`"
    );
    let vm = run_vm(&Value::Missing, strict, usize::MAX, query)
        .result
        .expect("runs");
    assert_eq!(vm, expected, "partiql-vm, strict: {strict}, for `{query}`");
}

#[test]
fn alias_of_a_path() {
    let rows = "[{'x': 1}, {'x': 2}, {'x': 3}]";
    check(&format!("SELECT t.a AS x FROM {T} ORDER BY x"), rows);
    check(&format!("SELECT a AS x FROM {T} ORDER BY X"), rows);
    check(&format!("SELECT t.b.c AS x FROM {T} ORDER BY x"), rows);
    check(
        &format!("SELECT t.a AS \"X\" FROM {T} ORDER BY \"X\""),
        "[{'X': 1}, {'X': 2}, {'X': 3}]",
    );
    // The path gives the item its alias, `c`.
    check(
        &format!("SELECT t.b.c FROM {T} ORDER BY c"),
        "[{'c': 1}, {'c': 2}, {'c': 3}]",
    );
    // `x` starts a path.
    check(
        &format!("SELECT t.b AS x FROM {T} ORDER BY x.c"),
        "[{'x': {'c': 1}}, {'x': {'c': 2}}, {'x': {'c': 3}}]",
    );
}

/// `"x"` is not the alias `X`, so it is an attribute that no row has: the rows keep their order.
#[test]
fn quoted_name_of_another_case_is_not_the_alias() {
    check_permissive(
        &format!("SELECT t.a AS \"X\" FROM {T} ORDER BY \"x\""),
        "[{'X': 3}, {'X': 1}, {'X': 2}]",
    );
}

#[test]
fn alias_of_a_computed_expression() {
    check(
        &format!("SELECT t.a * 10 AS x FROM {T} ORDER BY x"),
        "[{'x': 10}, {'x': 20}, {'x': 30}]",
    );
    check(
        &format!("SELECT UPPER(t.s) AS x FROM {T} ORDER BY x"),
        "[{'x': 'A'}, {'x': 'B'}, {'x': 'C'}]",
    );
    check(
        &format!("SELECT CASE WHEN t.a = 1 THEN 9 ELSE t.a END AS x FROM {T} ORDER BY x"),
        "[{'x': 2}, {'x': 3}, {'x': 9}]",
    );
    check(
        &format!("SELECT (SELECT u.a FROM [t] AS u) AS x FROM {T} ORDER BY x"),
        "[{'x': 1}, {'x': 2}, {'x': 3}]",
    );
    // A constant ties every row, so the second key orders them.
    check(
        &format!("SELECT 1 AS x, t.a AS y FROM {T} ORDER BY x, y"),
        "[{'x': 1, 'y': 1}, {'x': 1, 'y': 2}, {'x': 1, 'y': 3}]",
    );
}

#[test]
fn direction_nulls_and_limit() {
    check(
        &format!("SELECT t.a AS x FROM {T} ORDER BY x DESC"),
        "[{'x': 3}, {'x': 2}, {'x': 1}]",
    );
    check_permissive(
        &format!("SELECT t.id AS i, t.a AS x FROM {N} ORDER BY x NULLS FIRST, i"),
        "[{'i': 2, 'x': NULL}, {'i': 4}, {'i': 3, 'x': 2}, {'i': 1, 'x': 3}]",
    );
    check_permissive(
        &format!("SELECT t.id AS i, t.a AS x FROM {N} ORDER BY x DESC NULLS LAST, i"),
        "[{'i': 1, 'x': 3}, {'i': 3, 'x': 2}, {'i': 2, 'x': NULL}, {'i': 4}]",
    );
    check(
        &format!("SELECT t.a AS x FROM {T} ORDER BY x LIMIT 1 OFFSET 1"),
        "[{'x': 2}]",
    );
    check(
        &format!("SELECT DISTINCT t.a AS x FROM {T} ORDER BY x LIMIT 2"),
        "[{'x': 1}, {'x': 2}]",
    );
}

#[test]
fn alias_inside_a_larger_sort_key() {
    check(
        &format!("SELECT t.a AS x FROM {T} ORDER BY -x"),
        "[{'x': 3}, {'x': 2}, {'x': 1}]",
    );
    check(
        &format!("SELECT t.a AS x FROM {T} ORDER BY ABS(x - 2), x"),
        "[{'x': 2}, {'x': 1}, {'x': 3}]",
    );
}

#[test]
fn alias_over_a_group() {
    let keys = "[{'x': 1}, {'x': 2}, {'x': 3}, {'x': 4}, {'x': 5}, {'x': 6}]";
    for item in ["k", "t.k"] {
        check(
            &format!("SELECT {item} AS x FROM {G} GROUP BY t.k AS k ORDER BY x"),
            keys,
        );
    }
    check(
        &format!("SELECT -k AS x FROM {G} GROUP BY t.k AS k ORDER BY x LIMIT 3"),
        "[{'x': -6}, {'x': -5}, {'x': -4}]",
    );
    check(
        &format!("SELECT k, SUM(t.v) AS s FROM {G} GROUP BY t.k AS k ORDER BY s"),
        "[{'k': 2, 's': 10}, {'k': 4, 's': 20}, {'k': 6, 's': 30},
          {'k': 1, 's': 40}, {'k': 3, 's': 50}, {'k': 5, 's': 60}]",
    );
    check(
        &format!("SELECT k, SUM(t.v) + 1 AS s FROM {G} GROUP BY t.k AS k ORDER BY s DESC"),
        "[{'k': 5, 's': 61}, {'k': 3, 's': 51}, {'k': 1, 's': 41},
          {'k': 6, 's': 31}, {'k': 4, 's': 21}, {'k': 2, 's': 11}]",
    );
}

/// ORDER BY after a set operation reads the columns of its rows, not an operand's aliases.
#[test]
fn set_operation() {
    check(
        &format!(
            "(SELECT t.a AS x FROM {T} OUTER UNION ALL SELECT t.a + 3 AS x FROM {T})
             ORDER BY x DESC LIMIT 4"
        ),
        "[{'x': 6}, {'x': 5}, {'x': 4}, {'x': 3}]",
    );
}

/// SELECT VALUE has no aliases, whatever the attributes of its value.
#[test]
fn select_value() {
    check(
        &format!("SELECT VALUE {{'x': t.a}} FROM {T} ORDER BY t.a"),
        "[{'x': 1}, {'x': 2}, {'x': 3}]",
    );
    check_permissive(
        &format!("SELECT VALUE {{'x': t.a}} FROM {T} ORDER BY x"),
        "[{'x': 3}, {'x': 1}, {'x': 2}]",
    );
}

/// An alias that is the whole sort key wins over an attribute, a variable and a GROUP BY key of
/// the same name.
#[test]
fn alias_that_is_the_whole_key_wins() {
    check(
        &format!("SELECT -t.a AS a FROM {T} ORDER BY a"),
        "[{'a': -3}, {'a': -2}, {'a': -1}]",
    );
    check(
        "SELECT -t AS t FROM << 1, 3, 2 >> AS t ORDER BY t",
        "[{'t': -3}, {'t': -2}, {'t': -1}]",
    );
    check(
        "SELECT -v AS v FROM << {'v': 1}, {'v': 3}, {'v': 2} >> AS t GROUP BY t.v ORDER BY v",
        "[{'v': -3}, {'v': -2}, {'v': -1}]",
    );
    check(
        &format!("SELECT SUM(t.v) AS k, k AS o FROM {G} GROUP BY t.k AS k ORDER BY k LIMIT 3"),
        "[{'k': 10, 'o': 2}, {'k': 20, 'o': 4}, {'k': 30, 'o': 6}]",
    );
    // `@t` is the variable. `@x` is the alias, since nothing else has the name.
    check(
        &format!("SELECT t.a AS x FROM {T} ORDER BY @x"),
        "[{'x': 1}, {'x': 2}, {'x': 3}]",
    );
    check(
        "SELECT -t AS t FROM << 1, 3, 2 >> AS t ORDER BY @t",
        "[{'t': -1}, {'t': -2}, {'t': -3}]",
    );
}

/// The first item without a name is `_1`, wherever it is, and ORDER BY can use that name.
#[test]
fn name_of_an_unnamed_item() {
    check(
        "SELECT t.a, -t.a FROM << {'a': 1, '_1': 1}, {'a': 2, '_1': 2} >> AS t ORDER BY _1",
        "[{'a': 2, '_1': -2}, {'a': 1, '_1': -1}]",
    );
    check(
        "SELECT -t.a, t.a, t.a + 1, t.a AS b, 'x' FROM << {'a': 1}, {'a': 2} >> AS t ORDER BY _2",
        "[{'_1': -1, 'a': 1, '_2': 2, 'b': 1, '_3': 'x'},
          {'_1': -2, 'a': 2, '_2': 3, 'b': 2, '_3': 'x'}]",
    );
    check(
        "SELECT t.a, COUNT(*) FROM << {'a': 1}, {'a': 1} >> AS t GROUP BY t.a ORDER BY _1",
        "[{'a': 1, '_1': 2}]",
    );
    // An item that is named `_1` does not count either, so two items have the name.
    check(
        "SELECT t.a AS _1, t.a + 1 FROM << {'a': 1}, {'a': 2} >> AS t ORDER BY _1 DESC",
        "[{'_1': 2, '_1': 3}, {'_1': 1, '_1': 2}]",
    );
    check(
        "SELECT t._1, t._1 + 1 FROM << {'_1': 1}, {'_1': 2} >> AS t ORDER BY _1 DESC",
        "[{'_1': 2, '_1': 3}, {'_1': 1, '_1': 2}]",
    );
}

/// Of two items with one alias, ORDER BY sorts by the first.
#[test]
fn first_of_two_items_with_one_alias() {
    check(
        "SELECT t AS x, -t AS x FROM << 2, 3, 1 >> AS t ORDER BY x",
        "[{'x': 1, 'x': -1}, {'x': 2, 'x': -2}, {'x': 3, 'x': -3}]",
    );
    check(
        "SELECT -t AS x, t AS x FROM << 2, 3, 1 >> AS t ORDER BY x",
        "[{'x': -3, 'x': 3}, {'x': -2, 'x': 2}, {'x': -1, 'x': 1}]",
    );
}

/// A row whose aliased expression is MISSING sorts as MISSING, not by the attribute `a`.
#[test]
fn missing_alias_does_not_read_the_attribute() {
    check_permissive(
        "SELECT t.b AS a, t.a AS z
         FROM << {'a': 1}, {'a': 2, 'b': 5}, {'a': 9, 'b': 3} >> AS t ORDER BY a",
        "[{'a': 3, 'z': 9}, {'a': 5, 'z': 2}, {'z': 1}]",
    );
}

/// Inside a larger sort key and at the start of a path, a variable or a GROUP BY key wins over
/// the alias.
#[test]
fn variable_or_group_key_wins_inside_a_sort_key() {
    check(
        "SELECT -t AS t FROM << 1, 3, 2 >> AS t ORDER BY t + 0",
        "[{'t': -1}, {'t': -2}, {'t': -3}]",
    );
    check(
        &format!("SELECT SUM(t.v) AS k, k AS o FROM {G} GROUP BY t.k AS k ORDER BY k + 0 LIMIT 3"),
        "[{'k': 40, 'o': 1}, {'k': 10, 'o': 2}, {'k': 50, 'o': 3}]",
    );
    check(
        &format!("SELECT t.b AS t FROM {T} ORDER BY t.a"),
        "[{'t': {'c': 1}}, {'t': {'c': 2}}, {'t': {'c': 3}}]",
    );
}

/// Without a schema, lowering does not know that `t` has an attribute `a`, so `a + 0` reads the
/// alias. `t.a + 0` reads the attribute.
#[test]
fn alias_wins_over_an_attribute_inside_a_sort_key() {
    check(
        &format!("SELECT -t.a AS a FROM {T} ORDER BY a + 0"),
        "[{'a': -3}, {'a': -2}, {'a': -1}]",
    );
    check(
        &format!("SELECT -t.a AS a FROM {T} ORDER BY t.a + 0"),
        "[{'a': -1}, {'a': -2}, {'a': -3}]",
    );
}

/// Keys that together copy too much of the SELECT list are a planning error on both engines.
#[test]
fn copies_past_the_limit_are_an_error() {
    let list = vec!["0"; 2_000].join(", ");
    let keys = vec!["x"; 1_000].join(", ");
    let query = format!("SELECT [{list}] AS x FROM << 1 >> AS t ORDER BY {keys}");
    let expected = "Limit exceeded: the ORDER BY keys repeat";
    let Err(TestError::Lower(e)) = eval_query(&query, EvaluationMode::Permissive) else {
        panic!("partiql-eval plans the query");
    };
    let eval = e.errors[0].to_string();
    assert!(eval.starts_with(expected), "partiql-eval: {eval}");
    let vm = run_vm(&Value::Missing, false, usize::MAX, &query)
        .result
        .expect_err("partiql-vm plans the query");
    assert!(vm.starts_with(expected), "partiql-vm: {vm}");
}

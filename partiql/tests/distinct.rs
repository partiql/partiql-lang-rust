//! `DISTINCT`, `GROUP BY` and the set operators over tuples, bags and lists tell values apart
//! with `eqg`: equal numbers of any type are one value, and a nested NULL is not a nested
//! MISSING.

use partiql_eval::plan::EvaluationMode;
use partiql_value::Value;

mod common;

/// Evaluates `query` in both modes, which must agree.
#[track_caller]
fn eval(query: &str) -> Value {
    let run = |mode| common::eval_query(query, mode).expect("eval").result;
    let (permissive, strict) = (run(EvaluationMode::Permissive), run(EvaluationMode::Strict));
    assert_eq!(
        format!("{permissive:?}"),
        format!("{strict:?}"),
        "{query}: modes differ"
    );
    permissive
}

#[track_caller]
fn assert_rows(query: &str, expected: usize) {
    match eval(query) {
        Value::Bag(b) => assert_eq!(b.len(), expected, "{query}: {b:?}"),
        Value::List(l) => assert_eq!(l.len(), expected, "{query}: {l:?}"),
        other => panic!("{query}: expected a collection, got {other:?}"),
    }
}

#[track_caller]
fn assert_eval(query: &str, expected: &str) {
    assert_eq!(format!("{:?}", eval(query)), expected, "{query}");
}

#[test]
fn distinct_tuples_with_equal_numbers() {
    // `1` is an integer, `1e0` a float, `1.0` and `1.00` decimals.
    assert_rows(
        "SELECT DISTINCT t.a FROM <<{'a': 1}, {'a': 1e0}, {'a': 1.0}, {'a': 1.00}>> t",
        1,
    );
    assert_rows(
        "SELECT DISTINCT t.a FROM <<{'a': 1}, {'a': 2e0}, {'a': 1.0}, {'a': 2}>> t",
        2,
    );
}

#[test]
fn distinct_nested_collections_with_equal_numbers() {
    assert_rows(
        "SELECT DISTINCT t.b FROM <<{'b': <<1, 2>>}, {'b': <<2e0, 1.0>>}, {'b': <<2.00, 1>>}>> t",
        1,
    );
    assert_rows(
        "SELECT DISTINCT VALUE t.b FROM <<{'b': [1, {'x': 2}]}, {'b': [1e0, {'x': 2.0}]}>> t",
        1,
    );
    assert_rows(
        "SELECT DISTINCT VALUE t.b FROM <<{'b': {'x': <<1>>}}, {'b': {'x': <<1.0>>}}>> t",
        1,
    );
}

#[test]
fn group_by_tuple_key_with_equal_numbers() {
    assert_eval(
        "SELECT COUNT(*) AS c FROM \
         <<{'k': {'x': 1}}, {'k': {'x': 1e0}}, {'k': {'x': 1.00}}>> t GROUP BY t.k",
        "<<{ 'c': 3 }>>",
    );
    assert_eval(
        "SELECT VALUE COUNT(*) FROM \
         <<{'k': <<1, 2>>}, {'k': <<2.0, 1e0>>}, {'k': <<1, 3>>}>> t GROUP BY t.k \
         ORDER BY COUNT(*)",
        "[1, 2]",
    );
}

/// Today a bare number at the top level is told apart by type, unlike a nested one. Spec
/// section 7.1.1 asks for one row and one group here; this pins the current behavior.
#[test]
fn top_level_numbers_still_compare_by_type() {
    assert_rows("SELECT DISTINCT VALUE x FROM <<1, 1e0>> x", 2);
    assert_rows(
        "SELECT t.a AS a, COUNT(*) AS c FROM <<{'a': 1}, {'a': 1e0}>> t GROUP BY t.a",
        2,
    );
}

#[test]
fn nested_null_and_missing_stay_apart() {
    assert_rows(
        "SELECT DISTINCT VALUE t.l FROM \
         <<{'l': [NULL]}, {'l': [MISSING]}, {'l': [NULL]}, {'l': [MISSING]}>> t",
        2,
    );
    assert_rows(
        "SELECT DISTINCT VALUE t.l FROM <<{'l': <<NULL>>}, {'l': <<MISSING>>}>> t",
        2,
    );
}

#[test]
fn set_operators_with_equal_numbers() {
    assert_rows("<<{'a': 1}>> OUTER UNION <<{'a': 1e0}, {'a': 1.0}>>", 1);
    assert_rows("<<{'a': 1}, {'a': 2}>> OUTER INTERSECT <<{'a': 1.00}>>", 1);
    assert_rows("<<{'a': 1}, {'a': 2}>> OUTER EXCEPT <<{'a': 1e0}>>", 1);
}

#[test]
fn distinct_tuples_with_nan() {
    // `inf - inf` is NaN. Under `eqg` a NaN equals a NaN.
    assert_rows(
        "SELECT DISTINCT t.a FROM <<{'a': 1e308 * 10e0 - 1e308 * 10e0}, \
         {'a': 1e308 * 10e0 - 1e308 * 10e0}, {'a': 1e308 * 10e0}>> t",
        2,
    );
}

/// An Ion value compares as the value it lowers to, after every other kind.
#[test]
fn distinct_tuples_with_ion_numbers() {
    assert_rows(
        "SELECT DISTINCT t.a FROM <<{'a': `1`}, {'a': `1e0`}, {'a': `1.00`}>> t",
        1,
    );
    assert_rows("SELECT DISTINCT t.a FROM <<{'a': `1`}, {'a': `2`}>> t", 2);
    assert_rows("SELECT DISTINCT t.a FROM <<{'a': `1`}, {'a': 1}>> t", 2);
}

/// An Ion container lowers to a list or tuple whose elements are Ion values again; each is
/// lowered once, all the way down.
#[test]
fn distinct_tuples_with_nested_ion_containers() {
    assert_rows(
        "SELECT DISTINCT t.a FROM <<{'a': `[1]`}, {'a': `[1e0]`}, {'a': `[1.00]`}>> t",
        1,
    );
    assert_rows(
        "SELECT DISTINCT t.a FROM <<{'a': `{b: [1, {c: 2}]}`}, {'a': `{b: [1e0, {c: 2.0}]}`}>> t",
        1,
    );
    assert_rows(
        "SELECT DISTINCT t.a FROM <<{'a': `[1]`}, {'a': `[2]`}>> t",
        2,
    );
}

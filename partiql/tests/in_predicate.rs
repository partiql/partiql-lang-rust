//! `x IN (e)`: a value written alone in parentheses on the right of `IN` is a list of that
//! value, so `x IN (t.arr)` tests `x` against the array itself and `x IN t.arr` against its
//! elements.

use crate::common::eval_query;
use partiql_eval::plan::EvaluationMode;
use partiql_value::{bag, Value};

mod common;

/// The result of `statement` in both modes, which must agree.
#[track_caller]
fn eval(statement: &str) -> Value {
    let permissive = eval_query(statement, EvaluationMode::Permissive)
        .unwrap_or_else(|e| panic!("{statement}: {e:?}"))
        .result;
    let strict = eval_query(statement, EvaluationMode::Strict)
        .unwrap_or_else(|e| panic!("{statement}: {e:?}"))
        .result;
    assert_eq!(permissive, strict, "{statement}");
    permissive
}

/// The value of `expr` for the one row `{'arr': [1, 2], 'n': 1}`.
#[track_caller]
fn of_row(expr: &str) -> Value {
    let q = format!("SELECT VALUE {expr} FROM <<{{'arr': [1, 2], 'n': 1}}>> AS t");
    match eval(&q) {
        Value::Bag(b) => b.iter().next().cloned().unwrap_or_else(|| panic!("{q}")),
        other => panic!("{q}: {other:?}"),
    }
}

#[test]
fn a_parenthesized_value_is_a_list_of_it() {
    // With parentheses, the array is the one value of the list.
    assert_eq!(of_row("1 IN (t.arr)"), Value::from(false));
    assert_eq!(of_row("[1, 2] IN (t.arr)"), Value::from(true));
    // Without, the array is the collection.
    assert_eq!(of_row("1 IN t.arr"), Value::from(true));
    assert_eq!(of_row("[1, 2] IN t.arr"), Value::from(false));
    // A scalar alone in parentheses.
    assert_eq!(of_row("t.n IN (1)"), Value::from(true));
    assert_eq!(of_row("t.n NOT IN (1)"), Value::from(false));
    assert_eq!(of_row("t.n IN (2)"), Value::from(false));
    // An array or a bag written as one is the collection; a row is a value.
    assert_eq!(of_row("1 IN ([1, 2])"), Value::from(true));
    assert_eq!(of_row("1 IN (<<1, 2>>)"), Value::from(true));
    assert_eq!(of_row("(1, 2) IN ((1, 2))"), Value::from(true));
    assert_eq!(of_row("(1, 2) IN ((1, 2), (3, 4))"), Value::from(true));
}

#[test]
fn a_parenthesized_null_or_missing_is_unknown() {
    for q in [
        "1 IN (NULL)",
        "1 NOT IN (NULL)",
        "1 IN (MISSING)",
        "1 NOT IN (MISSING)",
    ] {
        assert_eq!(of_row(q), Value::Null, "{q}");
    }
}

#[test]
fn a_query_in_parentheses_is_the_collection() {
    assert_eq!(
        eval("SELECT VALUE x FROM <<1, 2, 3>> AS x WHERE x IN (SELECT VALUE y FROM <<2, 3>> AS y)"),
        bag![2, 3].into()
    );
}

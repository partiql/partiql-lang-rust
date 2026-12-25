//! `x IN (e)`: a value written alone in parentheses on the right of `IN` is a list of that
//! value, so `x IN (t.arr)` tests `x` against the array itself and `x IN t.arr` against its
//! elements. `IN` over an empty collection is false, also for a NULL or MISSING `x`.

use crate::common::eval_query;
use partiql_eval::eval::DEFAULT_MAX_GRAPH_BINDINGS;
use partiql_eval::plan::EvaluationMode;
use partiql_value::{bag, Value};

mod common;
mod vm_runner;

/// The result of `statement` in both modes and on both engines, which must agree.
#[track_caller]
fn eval(statement: &str) -> Value {
    let permissive = eval_query(statement, EvaluationMode::Permissive)
        .unwrap_or_else(|e| panic!("{statement}: {e:?}"))
        .result;
    let strict = eval_query(statement, EvaluationMode::Strict)
        .unwrap_or_else(|e| panic!("{statement}: {e:?}"))
        .result;
    assert_eq!(permissive, strict, "{statement}");
    for strict in [false, true] {
        let vm = vm_runner::run_vm(&Value::Null, strict, DEFAULT_MAX_GRAPH_BINDINGS, statement)
            .result
            .unwrap_or_else(|e| panic!("partiql-vm, strict {strict}: {statement}: {e:?}"));
        assert_eq!(vm, permissive, "partiql-vm, strict {strict}: {statement}");
    }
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

#[test]
fn in_an_empty_collection_is_false() {
    let none = "(SELECT VALUE y FROM <<1>> AS y WHERE y > 1)";
    for x in ["NULL", "MISSING", "1", "t.n"] {
        for c in ["<<>>", "[]", none] {
            assert_eq!(
                of_row(&format!("{x} IN {c}")),
                Value::from(false),
                "{x} {c}"
            );
            assert_eq!(
                of_row(&format!("{x} NOT IN {c}")),
                Value::from(true),
                "{x} {c}"
            );
        }
    }
}

#[test]
fn an_unknown_in_a_collection_with_elements_is_unknown() {
    let some = "(SELECT VALUE y FROM <<1>> AS y)";
    for x in ["NULL", "MISSING"] {
        for c in ["<<1>>", "[NULL]", "<<MISSING>>", some] {
            assert_eq!(of_row(&format!("{x} IN {c}")), Value::Null, "{x} {c}");
            assert_eq!(of_row(&format!("{x} NOT IN {c}")), Value::Null, "{x} {c}");
        }
    }
    // What is no collection has no elements to count.
    for q in [
        "NULL IN NULL",
        "MISSING IN NULL",
        "NULL IN MISSING",
        "NULL IN 1",
    ] {
        assert_eq!(of_row(q), Value::Null, "{q}");
    }
}

#[test]
fn not_in_no_rows_keeps_every_row() {
    let ids = |keys: &str, op: &str| {
        eval(&format!(
            "SELECT VALUE t.id FROM <<{{'id': 1, 'x': 1}}, {{'id': 2, 'x': NULL}}>> AS t \
             WHERE t.x {op} (SELECT VALUE k FROM <<1, 2>> AS k WHERE {keys})"
        ))
    };
    assert_eq!(ids("k > 2", "NOT IN"), bag![1, 2].into());
    assert_eq!(ids("k > 2", "IN"), bag![].into());
    assert_eq!(ids("k = 2", "NOT IN"), bag![1].into());
    assert_eq!(ids("k = 1", "IN"), bag![1].into());
    // The collection depends on the row.
    assert_eq!(ids("k > t.id", "NOT IN"), bag![1, 2].into());
}

/// `x IN c` compares as `=` does, so `a IN <<b>>` is `a = b`, except that a comparison with MISSING
/// counts as unknown. Left out are the pairs for which the engines' `=` differ: a NULL against a
/// MISSING in a collection, an Ion number in a collection, which partiql-eval does not decode, and a number
/// with a float that is only close to it.
#[test]
fn in_compares_as_the_equality_operator_does() {
    const VALUES: &[&str] = &[
        "1",
        "1.0",
        "1.00",
        "`1e0`",
        "2",
        "0.1",
        "`nan`",
        "true",
        "'1'",
        "NULL",
        "`null`",
        "MISSING",
        "[]",
        "[1]",
        "[1.0]",
        "[`nan`]",
        "[NULL]",
        "[[1], {'a': 1}]",
        "[[1.0], {'a': 1.0}]",
        "<<1, 2>>",
        "<<2.0, 1.0>>",
        "<<NULL>>",
        "{'a': 1}",
        "{'a': 1.0}",
        "{'a': NULL}",
        "{'a': [NULL]}",
    ];
    for a in VALUES {
        let row = |op: &str| -> Vec<Value> {
            let q = VALUES.iter().map(|b| match op {
                "=" => format!("CASE WHEN ({a} = {b}) IS NULL THEN NULL ELSE {a} = {b} END"),
                _ => format!("{a} IN <<{b}>>"),
            });
            match of_row(&format!("[{}]", q.collect::<Vec<_>>().join(", "))) {
                Value::List(l) => l.iter().cloned().collect(),
                other => panic!("{a}: {other:?}"),
            }
        };
        for ((b, equal), found) in VALUES.iter().zip(row("=")).zip(row("IN")) {
            assert_eq!(found, equal, "{a} IN <<{b}>>");
        }
    }
    // NaN equals nothing, except inside a collection
    assert_eq!(of_row("`nan` = `nan`"), Value::from(false));
    assert_eq!(of_row("`nan` <> `nan`"), Value::from(true));
    assert_eq!(of_row("[`nan`] = [`nan`]"), Value::from(true));
    assert_eq!(of_row("1.0 = `nan`"), Value::from(false));
    // A match after a value that is not equal, and one after an unknown.
    assert_eq!(of_row("1.0 IN (2, 1)"), Value::from(true));
    assert_eq!(of_row("1.0 IN (NULL, 1)"), Value::from(true));
    assert_eq!(of_row("1.0 NOT IN (NULL, 1)"), Value::from(false));
    assert_eq!(of_row("1.0 IN (NULL, 2)"), Value::Null);
}

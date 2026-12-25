//! Lowering gives a binding that the query does not name a name `_1`, `_2`, ...; such a name never hides or
//! replaces a name of the query. Each case runs on both engines, in both modes.

use crate::common::eval_query;
use crate::vm_runner::run_vm;
use partiql_eval::plan::EvaluationMode;
use partiql_value::Value;

mod common;
mod vm_runner;

const R: &str = "<< {'_1': 7, 'a': 1, 'c': 1}, {'_1': 7, 'a': 2, 'c': 2} >>";

/// Checks the rows of `query`. `expected` is a PartiQL bag.
#[track_caller]
fn check(query: &str, expected: &str) {
    let value = eval_query(expected, EvaluationMode::Strict).expect("expected value");
    for (strict, mode) in [
        (false, EvaluationMode::Permissive),
        (true, EvaluationMode::Strict),
    ] {
        let eval = eval_query(query, mode)
            .unwrap_or_else(|e| panic!("partiql-eval, strict: {strict}, for `{query}`: {e:?}"));
        let vm = run_vm(&Value::Missing, strict, usize::MAX, query);
        assert_eq!(
            eval.result, value.result,
            "partiql-eval, strict: {strict}, for `{query}`"
        );
        assert_eq!(
            vm.result.as_ref(),
            Ok(&value.result),
            "partiql-vm, strict: {strict}, for `{query}`"
        );
    }
}

#[test]
fn unnamed_group_by_key() {
    for key in ["t._1", "_1", "t._1 AS _1", "t.\"_1\""] {
        check(
            &format!("SELECT t.c * 10 AS k, _1 AS o FROM {R} AS t GROUP BY t.c * 10, {key}"),
            "<< {'k': 10, 'o': 7}, {'k': 20, 'o': 7} >>",
        );
    }
    check(
        &format!("SELECT _1 AS o, t.c * 10 AS k FROM {R} AS t GROUP BY t.a AS _1, t.c * 10"),
        "<< {'o': 1, 'k': 10}, {'o': 2, 'k': 20} >>",
    );
    check(
        &format!(
            "SELECT t.c * 10 AS k, COLL_COUNT(_1) AS n FROM {R} AS t GROUP BY t.c * 10 GROUP AS _1"
        ),
        "<< {'k': 10, 'n': 1}, {'k': 20, 'n': 1} >>",
    );
    // A key can be read by its generated name, as in partiql-lang-kotlin.
    check(
        &format!("SELECT _1 AS o FROM {R} AS t GROUP BY t.c * 10"),
        "<< {'o': 10}, {'o': 20} >>",
    );
}

#[test]
fn unnamed_from_item() {
    // The column `_1`, not the row
    check(
        &format!("SELECT _1 AS o, a FROM {R}"),
        "<< {'o': 7, 'a': 1}, {'o': 7, 'a': 2} >>",
    );
    check(
        "SELECT _1 AS o FROM << 3 >> AS _1, << 1 >>",
        "<< {'o': 3} >>",
    );
    check(
        "SELECT (SELECT _2 FROM << 5 >>) AS o FROM << 3 >> AS _2, << 1 >>",
        "<< {'o': 3} >>",
    );
    check("SELECT * FROM << 1, 2 >>", "<< {'_1': 1}, {'_1': 2} >>");
    // `SELECT *` names a value `_1` itself, also when the statement reads a `_1`.
    check(
        "SELECT * FROM << 1 >> WHERE {'_1': 2}._1 = 2",
        "<< {'_1': 1} >>",
    );
    check(
        "SELECT * FROM << 1 >> WHERE 5 IN (SELECT _1 FROM << {'_1': 5} >> AS u)",
        "<< {'_1': 1} >>",
    );
}

/// ORDER BY reads the SELECT item `_1`, not the row.
#[test]
fn order_by_a_numbered_item() {
    check(
        "SELECT -a AS _1 FROM << {'a': 1}, {'a': 2} >> ORDER BY _1 + 0",
        "[ {'_1': -2}, {'_1': -1} ]",
    );
}

/// `_1` does not read the FROM item without a name. Permissive only: an absent name is an error in strict mode.
#[test]
fn generated_name_of_an_unnamed_from_item() {
    let query = "SELECT _1 AS o FROM << 1, 2 >>";
    let eval = eval_query(query, EvaluationMode::Permissive).expect("a value");
    let expected = eval_query("<< {}, {} >>", EvaluationMode::Strict).expect("a value");
    assert_eq!(eval.result, expected.result);
    let vm = run_vm(&Value::Missing, false, usize::MAX, query);
    assert_eq!(vm.result, Ok(expected.result));
}

//! `x IN (e)`: a value written alone in parentheses on the right of `IN` is a list of that
//! value, so `x IN (t.arr)` tests `x` against the array itself and `x IN t.arr` against its
//! elements. `IN` over an empty collection is false, also for a NULL or MISSING `x`.

use crate::common::eval_query;
use partiql_eval::eval::DEFAULT_MAX_GRAPH_BINDINGS;
use partiql_eval::plan::EvaluationMode;
use partiql_value::{bag, list, Value};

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
    // An unknown collection has no elements to count.
    for q in ["NULL IN NULL", "MISSING IN NULL", "NULL IN MISSING"] {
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
/// counts as unknown. `VALUES` leaves out the pairs for which the engines' `=` differ: a NULL against a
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
    // The columns of a row
    let nans = "(SELECT t.a, t.b FROM <<{'a': 1, 'b': `nan`}>> AS t)";
    assert_eq!(of_row(&format!("(1, `nan`) IN {nans}")), Value::from(false));
}

/// Nested collection pairs where canonical `eqg` keeps operands apart (issue #866). `IN` follows `=`.
#[test]
fn in_follows_the_equality_of_partiql_eval() {
    for (a, b) in [
        ("[NULL]", "[MISSING]"),
        ("<<[NULL]>>", "<<[MISSING]>>"),
        ("{'a': [NULL]}", "{'a': [MISSING]}"),
    ] {
        for mode in [EvaluationMode::Permissive, EvaluationMode::Strict] {
            let q = format!("[{a} = {b}, {a} IN <<{b}>>, {b} IN <<{a}>>]");
            let found = eval_query(&q, mode).expect("evaluate").result;
            assert_eq!(found, list![false, false, false].into(), "{q}");
        }
    }
    // Bare scalars still coerce across numeric types (issue #866 leaves top-level `=` unchanged).
    for mode in [EvaluationMode::Permissive, EvaluationMode::Strict] {
        let q = "[9007199254740993 = `9007199254740992e0`, \
                 9007199254740993 IN <<`9007199254740992e0`>>, \
                 `9007199254740992e0` IN <<9007199254740993>>]";
        let found = eval_query(q, mode).expect("evaluate").result;
        assert_eq!(found, list![true, true, true].into(), "{q}");
    }
}

/// The value of `expr` in permissive mode, on both engines.
#[track_caller]
fn permissive(expr: &str) -> Value {
    let q = format!("SELECT VALUE {expr} FROM <<0>> AS o");
    match rows(&q) {
        Value::Bag(b) => b.iter().next().cloned().unwrap_or_else(|| panic!("{q}")),
        other => panic!("{q}: {other:?}"),
    }
}

/// The result of the query `q` in permissive mode, on both engines.
#[track_caller]
fn rows(q: &str) -> Value {
    let eval = eval_query(q, EvaluationMode::Permissive)
        .unwrap_or_else(|e| panic!("{q}: {e:?}"))
        .result;
    let vm = vm_runner::run_vm(&Value::Null, false, DEFAULT_MAX_GRAPH_BINDINGS, q)
        .result
        .unwrap_or_else(|e| panic!("partiql-vm: {q}: {e:?}"));
    assert_eq!(vm, eval, "{q}");
    eval
}

/// `IN` and `NOT IN` of each pair of a left side and a right side. `None` is unknown.
#[track_caller]
fn check(cases: &[(&str, &str, Option<bool>)], eval: fn(&str) -> Value) {
    for &(x, rows, expected) in cases {
        let value = |b: Option<bool>| b.map_or(Value::Null, Value::from);
        assert_eq!(
            eval(&format!("{x} IN {rows}")),
            value(expected),
            "{x} {rows}"
        );
        let negated = value(expected.map(|b| !b));
        assert_eq!(
            eval(&format!("{x} NOT IN {rows}")),
            negated,
            "{x} NOT {rows}"
        );
    }
}

/// A SQL `SELECT` of one column gives `IN` the values of the column, not structs of them.
#[test]
fn a_select_of_one_column_is_its_values() {
    let a = "(SELECT t.a FROM <<{'a': 1}, {'a': 2}>> AS t)";
    let null = "(SELECT t.a FROM <<{'a': NULL}, {'a': 2}>> AS t)";
    let none = "(SELECT t.a FROM <<>> AS t)";
    let nested = "(SELECT t.a FROM <<{'a': [1]}, {'a': {'a': 1}}>> AS t)";
    check(
        &[
            ("1", a, Some(true)),
            ("3", a, Some(false)),
            ("NULL", a, None),
            ("MISSING", a, None),
            ("{'a': 1}", a, Some(false)),
            ("[1]", a, Some(false)),
            ("2", null, Some(true)),
            ("1", null, None),
            ("1", none, Some(false)),
            ("NULL", none, Some(false)),
            ("[1]", nested, Some(true)),
            ("{'a': 1}", nested, Some(true)),
            ("1", nested, Some(false)),
        ],
        of_row,
    );
}

/// The clauses of the subquery see the column by its name, and `IN` its value.
#[test]
fn a_select_of_one_column_keeps_its_clauses() {
    let t = "<<{'a': 1, 'b': 9}, {'a': 2, 'b': 8}, {'a': 2, 'b': 7}>> AS t";
    let rows = |select: &str, rest: &str| format!("({select} FROM {t} {rest})");
    for (rows, one, two) in [
        (rows("SELECT DISTINCT t.a", ""), true, true),
        (rows("SELECT t.a AS x", "WHERE t.b > 8"), true, false),
        (rows("SELECT t.a", "ORDER BY t.a LIMIT 1"), true, false),
        (rows("SELECT t.a", "ORDER BY t.b LIMIT 1"), false, true),
        (
            rows("SELECT t.a", "GROUP BY t.a HAVING COUNT(*) > 1"),
            false,
            true,
        ),
        (rows("SELECT COUNT(*) - 1", ""), false, true),
        (
            format!("(({}))", rows("SELECT t.a", "WHERE t.a = 1")),
            true,
            false,
        ),
        (
            "(SELECT q.a FROM (SELECT u.a FROM <<{'a': 1}>> AS u) AS q)".to_string(),
            true,
            false,
        ),
    ] {
        assert_eq!(
            of_row(&format!("1 IN {rows}")),
            Value::from(one),
            "1 IN {rows}"
        );
        assert_eq!(
            of_row(&format!("2 IN {rows}")),
            Value::from(two),
            "2 IN {rows}"
        );
    }
    // It reads the row around it
    assert_eq!(
        eval("SELECT VALUE x.i FROM <<{'i': 1, 'a': 5}, {'i': 2, 'a': 6}>> AS x \
              WHERE x.a NOT IN (SELECT y.a FROM <<{'i': 1, 'a': 5}, {'i': 1, 'a': 6}>> AS y WHERE y.i = x.i)"),
        bag![2].into()
    );
}

/// A `SELECT` of several columns, or of `*`, is compared with a row value by value. A row with
/// another number of values is not equal, as in PartiQL Kotlin: SQL refuses it by its types.
#[test]
fn a_select_of_several_columns_is_compared_by_value() {
    let ab = "(SELECT t.a, t.b FROM <<{'a': 1, 'b': 2}>> AS t)";
    let star = "(SELECT * FROM <<{'a': 1, 'b': 2}>> AS t)";
    let null = "(SELECT t.a, t.b FROM <<{'a': 1, 'b': NULL}>> AS t)";
    let nested = "(SELECT t.a, t.b FROM <<{'a': 1, 'b': [NULL]}>> AS t)";
    let two = "(SELECT * FROM <<{'a': 1, 'b': NULL}, {'a': 1, 'b': 2}>> AS t)";
    check(
        &[
            ("(1, 2)", ab, Some(true)),
            ("[1, 2]", ab, Some(true)),
            ("(1.0, 2e0)", ab, Some(true)),
            ("(1, 3)", ab, Some(false)),
            ("(1, NULL)", ab, None),
            ("(NULL, 3)", ab, Some(false)),
            ("(1, 2)", null, None),
            ("(1, NULL)", null, None),
            ("(5, 2)", null, Some(false)),
            ("(1, [NULL])", nested, Some(true)),
            ("(1, 2)", star, Some(true)),
            ("(1, 2)", two, Some(true)),
            ("(1, 3)", two, None),
            ("(1, 2, 3)", ab, Some(false)),
            ("1", ab, Some(false)),
            ("NULL", ab, Some(false)),
            ("MISSING", ab, Some(false)),
            ("(1, MISSING)", ab, None),
            ("{'a': 1, 'b': 2}", ab, Some(false)),
            ("{'a': 1, 'b': 2}", star, Some(false)),
            ("(1, 2)", "(SELECT t.a, t.b FROM <<>> AS t)", Some(false)),
            // Columns of one name are two columns
            (
                "(1, 2)",
                "(SELECT t.a AS x, t.b AS x FROM <<{'a': 1, 'b': 2}>> AS t)",
                Some(true),
            ),
            (
                "1",
                "(SELECT t.a AS x, t.b AS x FROM <<{'a': 1, 'b': 2}>> AS t)",
                Some(false),
            ),
        ],
        of_row,
    );
}

/// `SELECT *` whose rows have one value gives that value.
#[test]
fn a_select_star_of_one_column_is_its_values() {
    check(
        &[
            ("1", "(SELECT * FROM <<{'a': 1}>> AS t)", Some(true)),
            ("1", "(SELECT * FROM <<1, 2>> AS t)", Some(true)),
            ("3", "(SELECT * FROM <<1, 2>> AS t)", Some(false)),
            ("3", "(SELECT * FROM <<1, NULL>> AS t)", None),
            ("NULL", "(SELECT * FROM <<{'a': 1}>> AS t)", None),
            ("1", "(SELECT * FROM <<{}>> AS t)", Some(false)),
        ],
        of_row,
    );
}

/// A row without the column makes the comparison unknown, as one with a NULL does (SQL:2023 part 2,
/// 8.9 GR 2, which compares every row). PartiQL Kotlin skips such a row.
#[test]
fn a_row_without_the_column_is_unknown() {
    let a = "(SELECT t.a FROM <<{'b': 1}, {'a': 2}>> AS t)";
    let ab = "(SELECT t.a, t.b FROM <<{'a': 1}>> AS t)";
    check(
        &[
            ("1", a, None),
            ("2", a, Some(true)),
            ("(1, 2)", ab, None),
            ("(3, 2)", ab, Some(false)),
            (
                "(1, 2)",
                "(SELECT t.a, t.b FROM <<{'a': 1}, {'a': 3, 'b': 4}>> AS t)",
                None,
            ),
            (
                "(3, 2)",
                "(SELECT t.b, t.a FROM <<{'a': 1}>> AS t)",
                Some(false),
            ),
            ("(1, 1)", "(SELECT t.b, t.a FROM <<{'a': 1}>> AS t)", None),
            // The columns of `*` are those each row has
            ("(1, 2)", "(SELECT * FROM <<{'a': 1}>> AS t)", Some(false)),
        ],
        permissive,
    );
    let q = "SELECT VALUE x FROM <<1>> AS x WHERE x NOT IN (SELECT t.a FROM <<{'b': 1}, {'a': 2}>> AS t)";
    assert_eq!(rows(q), bag![].into());
    // In strict mode the path `t.a` fails on such a row, as it does outside `IN`
    for rows in [a, ab] {
        let q = format!("(1, 2) IN {rows}");
        assert!(eval_query(&q, EvaluationMode::Strict).is_err(), "{q}");
        let vm = vm_runner::run_vm(&Value::Null, true, DEFAULT_MAX_GRAPH_BINDINGS, &q);
        assert!(vm.result.is_err(), "partiql-vm: {q}");
    }
}

/// A row of several columns is compared by position, so a bag, which has no order, equals none. The
/// values of `SELECT *` are in the order that the row stores them.
#[test]
fn rows_compare_by_position() {
    let ab = "(SELECT t.a, t.b FROM <<{'a': 1, 'b': 2}>> AS t)";
    let star = "(SELECT * FROM <<{'b': 2, 'a': 1}>> AS t)";
    check(
        &[
            ("(1, 2)", ab, Some(true)),
            ("[1, 2]", ab, Some(true)),
            ("`[1, 2]`", ab, Some(true)),
            ("<<1, 2>>", ab, Some(false)),
            ("<<1, 2>>", star, Some(false)),
            ("(2, 1)", star, Some(true)),
            (
                "(1, 2)",
                "(SELECT * FROM `[{a: 1, b: 2}]` AS t)",
                Some(true),
            ),
            ("(1, 2)", star, Some(false)),
        ],
        of_row,
    );
}

/// JSON does not compare, so a row that holds it is an error, unless the value beside it is unknown.
#[test]
fn a_row_with_json_is_refused() {
    let ab = "(SELECT t.a, t.b FROM <<{'a': 1, 'b': JSON('2')}>> AS t)";
    check(
        &[("(1, NULL)", ab, None), ("(3, 2)", ab, Some(false))],
        of_row,
    );
    let q = format!("(1, 2) IN {ab}");
    for mode in [EvaluationMode::Permissive, EvaluationMode::Strict] {
        assert!(eval_query(&q, mode).is_err(), "{q}");
    }
    for strict in [false, true] {
        let vm = vm_runner::run_vm(&Value::Null, strict, DEFAULT_MAX_GRAPH_BINDINGS, &q);
        assert!(vm.result.is_err(), "partiql-vm, strict {strict}: {q}");
    }
}

/// `OUTER UNION` and the like combine whole rows, so their rows stay structs, as in PartiQL Kotlin.
#[test]
fn an_outer_set_operation_gives_whole_rows() {
    let union = "(SELECT t.a FROM <<{'a': 1}>> AS t OUTER UNION SELECT u.a FROM <<{'a': 2}>> AS u)";
    check(
        &[("{'a': 1}", union, Some(true)), ("1", union, Some(false))],
        of_row,
    );
}

/// `SELECT VALUE` gives whole rows, as before.
#[test]
fn a_select_value_is_not_changed() {
    let rows = "(SELECT VALUE t FROM <<{'a': 1}>> AS t)";
    check(
        &[("{'a': 1}", rows, Some(true)), ("1", rows, Some(false))],
        of_row,
    );
}

/// A SQL `SELECT` on the left is its single value.
#[test]
fn a_select_on_the_left_is_its_value() {
    let x = "(SELECT t.a FROM <<{'a': 1}>> AS t)";
    let a = "(SELECT t.a FROM <<{'a': 1}, {'a': 2}>> AS t)";
    check(
        &[
            (x, "<<1>>", Some(true)),
            (x, "<<2>>", Some(false)),
            (x, a, Some(true)),
        ],
        of_row,
    );
}

/// A literal list is indexed after the first rows, and one from a column is read element by element. Both give the same
/// results and errors, on lists of these values, for each value on the left.
#[test]
fn a_literal_list_gives_what_a_column_gives() {
    const VALUES: &[&str] = &[
        "0",
        "1",
        "2",
        "-7",
        "-1.0",
        "+2.5",
        "-0.0",
        "-9223372036854775808",
        "1.0",
        "1.00",
        "2.5",
        "0.1",
        "`1e0`",
        "`-0e0`",
        "`2.5e0`",
        "`0.1e0`",
        "`0.10000000000000002e0`",
        "`1.0000000000000002e0`",
        "`1e-40`",
        "`1e300`",
        "`nan`",
        "`+inf`",
        "`-inf`",
        "9007199254740992",
        "9007199254740993",
        "9007199254740993.0",
        "`9007199254740992e0`",
        "999999999999999",
        "`999999999999999e0`",
        "1000000000000000",
        "`1e15`",
        "1000000000000000.5",
        "9007199254740993e0",
        "123456789012345678901234567.8",
        "`1.234567890123456789012345678e26`",
        "123456789012345680000000000",
        "`123456789012345680000000000e0`",
        "0.30000000000000004",
        "`0.30000000000000004e0`",
        "0.3",
        "`0.3e0`",
        "0.0",
        "`0e0`",
        "9223372036854775807",
        "9223372036854775807.0",
        "9223372036854775808",
        "`9223372036854775808e0`",
        "true",
        "false",
        "''",
        "'a'",
        "'1'",
        "`'a'`",
        "`{{aGk=}}`",
        "`2024-01-02T00:00Z`",
        "`null.int`",
        "NULL",
        "MISSING",
        "DATE '2024-01-02'",
        "DATE '2024-01-03'",
        "TIMESTAMP '2024-01-02 00:00:00'",
        "TIMESTAMP WITH TIME ZONE '2024-01-02 00:00:00+00:00'",
        "`2024-01-02T02:00+02:00`",
        "`2024-01-02T`",
        "`2024-01-02T00:00-00:00`",
        "TIME '10:00:00.000'",
        "TIME '10:00:00'",
        "TIME WITH TIME ZONE '10:00:00+00:00'",
        "TIME WITH TIME ZONE '12:00:00+02:00'",
        "TIMESTAMP WITH TIME ZONE '2024-01-02 02:00:00+02:00'",
        "INTERVAL '1' DAY",
        "INTERVAL '24' HOUR",
        "INTERVAL '12' MONTH",
        "INTERVAL '1' YEAR",
        "[]",
        "[1]",
        "[1.0]",
        "[`1e0`]",
        "[`nan`]",
        "[NULL]",
        "[MISSING]",
        "[1, 2]",
        "[2, 1]",
        "<<1, 2>>",
        "<<2, 1>>",
        "<<1, 1, 2>>",
        "<<2.0, 1.0>>",
        "<<NULL>>",
        "{}",
        "{'a': 1}",
        "{'a': 1.0}",
        "{'a': NULL}",
        "{'a': MISSING}",
        "{'a': 1, 'b': 2}",
        "{'b': 2, 'a': 1}",
        "[[1], {'a': <<`nan`>>}]",
    ];
    let json = ["JSON('1')", "[JSON('1')]"];
    let mut seed = 7_u64;
    let mut random = |below: usize| {
        // The generator of Knuth's MMIX
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (seed >> 33) as usize % below
    };
    let outcomes = |query: &str| {
        let mut outcomes = vec![];
        for (mode, strict) in [
            (EvaluationMode::Permissive, false),
            (EvaluationMode::Strict, true),
        ] {
            outcomes.push(
                eval_query(query, mode)
                    .map(|r| r.result)
                    .map_err(|e| format!("{e:?}")),
            );
            outcomes.push(
                vm_runner::run_vm(&Value::Null, strict, DEFAULT_MAX_GRAPH_BINDINGS, query).result,
            );
        }
        outcomes
    };
    // Each value with three that equal none, so that each pair of values is compared, and random lists. Some of those have
    // few kinds of values, so that a value is often in no list
    let mut lists: Vec<_> = VALUES
        .iter()
        .map(|v| format!("['x', {v}, 'y', 'z']"))
        .collect();
    let scalars = VALUES.iter().position(|v| *v == "[]").unwrap();
    for round in 0..40 {
        // partiql-eval makes no index of a list with a collection in it
        let values = &VALUES[..[scalars, VALUES.len()][round / 2 % 2]];
        let kinds: Vec<_> = (0..1 + random(30))
            .map(|_| values[random(values.len())])
            .collect();
        let elements: Vec<_> = (0..random(40))
            .map(|_| kinds[random(kinds.len())])
            .collect();
        lists.push(match round % 2 {
            0 => format!("[{}]", elements.join(", ")),
            _ => format!("<<{}>>", elements.join(", ")),
        });
    }
    for list in lists {
        // The first rows are in no list, so that the index is made
        let query = |lefts: &[&str], right: &str| {
            let first = ["'none'"; 3];
            format!(
                "SELECT VALUE [i, v IN {right}] FROM [{}, {}] AS v AT i, <<{{'c': {list}}}>> AS t",
                first.join(", "),
                lefts.join(", ")
            )
        };
        // A value of type JSON is refused, so each of those has a query of its own
        for lefts in [VALUES, &json[..1], &json[1..]] {
            let indexed = outcomes(&query(lefts, &list));
            assert_eq!(indexed, outcomes(&query(lefts, "t.c")), "{lefts:?} {list}");
            assert!(
                lefts.len() == 1 || indexed.iter().all(Result::is_ok),
                "{indexed:?}"
            );
        }
    }
}

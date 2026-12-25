//! GROUP BY names a SELECT alias: both engines group by the aliased expression when the query is
//! not valid without the alias, and by the column of that name when it is.

use crate::common::eval_query;
use crate::vm_runner::run_vm;
use partiql_eval::plan::EvaluationMode;
use partiql_value::Value;

mod common;
mod vm_runner;

/// Rows with an attribute `b`.
const R: &str =
    "<< {'a': 1, 'b': 10, 'c': 1}, {'a': 1, 'b': 20, 'c': 1}, {'a': 2, 'b': 10, 'c': 2} >> AS t";

/// Rows without one.
const N: &str = "<< {'a': 1, 'c': 1}, {'a': 1, 'c': 1}, {'a': 2, 'c': 2} >> AS t";

/// The rows of `query` on partiql-eval and on partiql-vm; `None` for an error.
fn run(query: &str, strict: bool) -> [Option<Value>; 2] {
    let mode = if strict {
        EvaluationMode::Strict
    } else {
        EvaluationMode::Permissive
    };
    let eval = eval_query(query, mode).ok().map(|e| e.result);
    let vm = run_vm(&Value::Missing, strict, usize::MAX, query);
    [eval, vm.result.ok()]
}

/// Checks the rows of `query` on both engines in one mode. `expected` is a PartiQL bag, or a list if
/// the query has an ORDER BY.
#[track_caller]
fn check_mode(query: &str, strict: bool, expected: &str) {
    let [value, _] = run(expected, false);
    assert!(value.is_some(), "no value for the expected `{expected}`");
    let expected = value;
    let [eval, vm] = run(query, strict);
    assert_eq!(
        eval, expected,
        "partiql-eval, strict: {strict}, for `{query}`"
    );
    assert_eq!(vm, expected, "partiql-vm, strict: {strict}, for `{query}`");
}

/// As [`check_mode`], in both modes.
#[track_caller]
fn check(query: &str, expected: &str) {
    check_mode(query, false, expected);
    check_mode(query, true, expected);
}

/// As [`check_mode`] in permissive mode, for a query that reads an attribute that a row does not have:
/// that is an error in strict mode.
#[track_caller]
fn check_permissive(query: &str, expected: &str) {
    check_mode(query, false, expected);
    assert_eq!(run(query, true), [None, None], "strict, for `{query}`");
}

#[test]
fn alias_of_an_expression() {
    let counts = "<< {'b': 1, 'n': 2}, {'b': 2, 'n': 1} >>";
    // The rows have an attribute `b` or not: `a` is not a key, so `b` can only be the alias.
    for t in [R, N] {
        for item in ["a AS b", "t.a AS b", "t.a + 0 AS b"] {
            check(
                &format!("SELECT {item}, COUNT(*) AS n FROM {t} GROUP BY b"),
                counts,
            );
        }
    }
    check(
        &format!("SELECT t.a AS b, COUNT(*) AS n FROM {N} GROUP BY B, b"),
        counts,
    );
    check(
        &format!("SELECT CASE WHEN t.a = 1 THEN 'one' ELSE 'other' END AS x, COUNT(*) AS n FROM {N} GROUP BY x"),
        "<< {'x': 'one', 'n': 2}, {'x': 'other', 'n': 1} >>",
    );
    check(
        &format!("SELECT (SELECT u.v FROM << {{'v': t.a}} >> AS u) AS b, COUNT(*) AS n FROM {R} GROUP BY b"),
        counts,
    );
    // The first subquery has its own `t`. The second reads the outer one.
    check(
        &format!("SELECT (SELECT x FROM << 0 >> AS t, << 0 >> AS x) + (SELECT u.v FROM << {{'v': t.a}} >> AS u) AS b, COUNT(*) AS n FROM {R} GROUP BY b"),
        counts,
    );
    // These read the outer `t` before they bind their own.
    for subquery in [
        "SELECT t.v FROM << {'v': t.a} >> AS t",
        "SELECT t FROM << 1, 2 >> AS u WHERE u = t.a GROUP BY u AS t",
        "SELECT t FROM << 0 >> AS u GROUP BY u + t.a AS t",
    ] {
        check(
            &format!("SELECT ({subquery}) AS b, COUNT(*) AS n FROM {R} GROUP BY b"),
            counts,
        );
    }
    check(
        "SELECT (SELECT t FROM t.vs AS t) AS b, COUNT(*) AS n
         FROM << {'vs': [1], 'b': 5}, {'vs': [1], 'b': 6}, {'vs': [2], 'b': 5} >> AS t GROUP BY b",
        counts,
    );
    // No table is named `t`, so the subquery reads the row.
    check(
        "SELECT (SELECT COUNT(*) FROM t AS u) AS b, COUNT(*) AS n
         FROM << [1, 2], [3, 4], [5] >> AS t GROUP BY b",
        "<< {'b': 2, 'n': 2}, {'b': 1, 'n': 1} >>",
    );
    // Rows where the expression is NULL or MISSING are one group.
    check_permissive(
        "SELECT t.a AS b, COUNT(*) AS n FROM << {'a': 1}, {'c': 1}, {'a': NULL} >> AS t GROUP BY b",
        "<< {'b': 1, 'n': 1}, {'b': NULL, 'n': 2} >>",
    );
    // The item reads `b` and a column that is not a key.
    check(
        &format!("SELECT b + a AS b, COUNT(*) AS n FROM {R} GROUP BY b"),
        "<< {'b': 11, 'n': 1}, {'b': 21, 'n': 1}, {'b': 12, 'n': 1} >>",
    );
}

#[test]
fn several_aliases() {
    check(
        &format!("SELECT t.a AS x, t.c * 10 AS y, COUNT(*) AS n FROM {R} GROUP BY y, x"),
        "<< {'x': 1, 'y': 10, 'n': 2}, {'x': 2, 'y': 20, 'n': 1} >>",
    );
    // `x` needs its alias, so `b` is an alias too.
    check(
        &format!("SELECT 1 AS b, t.a AS x, COUNT(*) AS n FROM {R} GROUP BY x, b"),
        "<< {'b': 1, 'x': 1, 'n': 2}, {'b': 1, 'x': 2, 'n': 1} >>",
    );
    // Two tables: a bare name is an attribute of neither.
    check(
        &format!("SELECT t.a AS a, u.d AS d, COUNT(*) AS n FROM {R}, << {{'d': 5}} >> AS u GROUP BY a, d"),
        "<< {'a': 1, 'd': 5, 'n': 2}, {'a': 2, 'd': 5, 'n': 1} >>",
    );
}

/// Items without a name are `_1`, `_2`, ... An item that a key names has a name, so it does not count.
#[test]
fn unnamed_items_beside_an_alias() {
    check(
        &format!(
            "SELECT t.c * 10, t.a + 1 AS x, COUNT(*) FROM {R} GROUP BY t.c * 10, x ORDER BY _1"
        ),
        "[ {'_1': 10, 'x': 2, '_2': 2}, {'_1': 20, 'x': 3, '_2': 1} ]",
    );
    check(
        &format!("SELECT COUNT(*), t.a AS x, SUM(t.b), t.c AS y FROM {R} GROUP BY y, x ORDER BY x"),
        "[ {'_1': 2, 'x': 1, '_2': 30, 'y': 1}, {'_1': 1, 'x': 2, '_2': 10, 'y': 2} ]",
    );
}

#[test]
fn clauses_after_group_by() {
    check(
        &format!("SELECT t.a AS b, SUM(t.c) AS s FROM {R} GROUP BY b HAVING b > 1"),
        "<< {'b': 2, 's': 2} >>",
    );
    check(
        &format!("SELECT t.a AS b, SUM(t.c) AS s FROM {R} GROUP BY b ORDER BY b DESC"),
        "[ {'b': 2, 's': 2}, {'b': 1, 's': 2} ]",
    );
    check(
        &format!("SELECT t.a AS b, (SELECT VALUE x.t.c FROM members AS x) AS cs FROM {N} GROUP BY b GROUP AS members"),
        "<< {'b': 1, 'cs': << 1, 1 >>}, {'b': 2, 'cs': << 2 >>} >>",
    );
}

/// Valid SQL without the alias: SQL:2023 groups by the column `b`.
#[test]
fn column_of_the_same_name() {
    // An alias would give one group of 3 rows.
    check(
        &format!("SELECT 1 AS b, COUNT(*) AS n FROM {R} GROUP BY b"),
        "<< {'b': 1, 'n': 2}, {'b': 1, 'n': 1} >>",
    );
    check(
        &format!("SELECT (SELECT u.v FROM << {{'v': 5}} >> AS u) AS b, COUNT(*) AS n FROM {R} GROUP BY b"),
        "<< {'b': 5, 'n': 2}, {'b': 5, 'n': 1} >>",
    );
    // The `t` that the subquery reads is its own: a key, a group or the item that it sorts by.
    for subquery in [
        "SELECT t FROM << {'v': 5} >> AS u GROUP BY u.v AS t",
        "SELECT t FROM << {'t': 5} >> AS u GROUP BY u.t",
        "SELECT u.v AS t FROM << {'v': 5} >> AS u ORDER BY t",
        "SELECT u.v AS t FROM << {'v': 5} >> AS u GROUP BY t",
        "SELECT COLL_COUNT(t) + 4 FROM << {'v': 5} >> AS u GROUP BY u.v GROUP AS t",
    ] {
        check(
            &format!("SELECT ({subquery}) AS b, COUNT(*) AS n FROM {R} GROUP BY b"),
            "<< {'b': 5, 'n': 2}, {'b': 5, 'n': 1} >>",
        );
    }
    // An alias would give two groups, one per `c`.
    for keys in ["c, b", "b, c", "t.c, b", "t.c AS c, b"] {
        check(
            &format!("SELECT c AS b, COUNT(*) AS n FROM {R} GROUP BY {keys}"),
            "<< {'b': 1, 'n': 1}, {'b': 1, 'n': 1}, {'b': 2, 'n': 1} >>",
        );
    }
    check(
        &format!("SELECT a + 1 AS b, COUNT(*) AS n FROM {R} GROUP BY a, b"),
        "<< {'b': 2, 'n': 1}, {'b': 2, 'n': 1}, {'b': 3, 'n': 1} >>",
    );
    check(
        &format!("SELECT t.a + 1 AS b, COUNT(*) AS n FROM {R} GROUP BY t.a + 1, b"),
        "<< {'b': 2, 'n': 1}, {'b': 2, 'n': 1}, {'b': 3, 'n': 1} >>",
    );
    let subquery = "(SELECT u.v FROM << {'v': t.a} >> AS u)";
    check(
        &format!("SELECT {subquery} AS b, COUNT(*) AS n FROM {R} GROUP BY {subquery}, b"),
        "<< {'b': 1, 'n': 1}, {'b': 1, 'n': 1}, {'b': 2, 'n': 1} >>",
    );
    // The key is the single value of the subquery.
    check(
        &format!("SELECT g, COUNT(*) AS n FROM {R} GROUP BY {subquery} AS g"),
        "<< {'g': 1, 'n': 2}, {'g': 2, 'n': 1} >>",
    );
    check(
        &format!("SELECT b + 1 AS b, COUNT(*) AS n FROM {R} GROUP BY b"),
        "<< {'b': 11, 'n': 2}, {'b': 21, 'n': 1} >>",
    );
    check(
        &format!("SELECT t.b AS b, COUNT(*) AS n FROM {R} GROUP BY b"),
        "<< {'b': 10, 'n': 2}, {'b': 20, 'n': 1} >>",
    );
}

/// A variable of an enclosing query is the same for every row, so SQL has it in a grouped query.
#[test]
fn variable_of_an_enclosing_query() {
    check(
        &format!("SELECT VALUE (SELECT o.x AS b, COUNT(*) AS n FROM {R} GROUP BY b) FROM << {{'x': 7}} >> AS o"),
        "<< << {'b': 7, 'n': 2}, {'b': 7, 'n': 1} >> >>",
    );
    // It is not a key either, although it has the name of one.
    check(
        &format!("SELECT VALUE (SELECT t.a AS o, COUNT(*) AS n FROM {R} GROUP BY o) FROM << {{'x': 7}} >> AS o"),
        "<< << {'o': 1, 'n': 2}, {'o': 2, 'n': 1} >> >>",
    );
}

/// Without a schema, nothing says that the rows lack `b`, so it is the column.
#[test]
fn column_that_no_row_has() {
    // In strict mode, partiql-vm has an error for the absent column, and partiql-eval does not yet.
    let query = format!("SELECT 1 AS b, COUNT(*) AS n FROM {N} GROUP BY b");
    check_mode(&query, false, "<< {'b': 1, 'n': 3} >>");
    assert_eq!(run(&query, true)[1], None);
}

/// An aggregate cannot be a key, and a variable or a key with `AS` is not the alias.
#[test]
fn names_that_are_not_the_alias() {
    check(
        &format!("SELECT COUNT(*) AS b FROM {R} GROUP BY b"),
        "<< {'b': 2}, {'b': 1} >>",
    );
    check(
        &format!("SELECT a AS t, COUNT(*) AS n FROM {R} GROUP BY t"),
        "<< {'t': 1, 'n': 1}, {'t': 1, 'n': 1}, {'t': 2, 'n': 1} >>",
    );
    check(
        &format!("SELECT 1 AS b, COUNT(*) AS n FROM {R} GROUP BY b AS k"),
        "<< {'b': 1, 'n': 2}, {'b': 1, 'n': 1} >>",
    );
}

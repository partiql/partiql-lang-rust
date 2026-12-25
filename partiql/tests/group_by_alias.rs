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

/// Checks the rows of `query` on both engines and in both modes. `expected` is a PartiQL bag, or a
/// list if the query has an ORDER BY.
#[track_caller]
fn check(query: &str, expected: &str) {
    for (strict, mode) in [
        (false, EvaluationMode::Permissive),
        (true, EvaluationMode::Strict),
    ] {
        let expected = eval_query(expected, EvaluationMode::Permissive)
            .expect("a collection")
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
    check(
        &format!("SELECT b + 1 AS b, COUNT(*) AS n FROM {R} GROUP BY b"),
        "<< {'b': 11, 'n': 2}, {'b': 21, 'n': 1} >>",
    );
    check(
        &format!("SELECT t.b AS b, COUNT(*) AS n FROM {R} GROUP BY b"),
        "<< {'b': 10, 'n': 2}, {'b': 20, 'n': 1} >>",
    );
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

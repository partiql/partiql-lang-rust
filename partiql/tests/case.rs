//! `CASE`, on both engines and in both modes.

use partiql_catalog::catalog::PartiqlCatalog;
use partiql_eval::env::basic::MapBindings;
use partiql_eval::plan::EvaluationMode;
use partiql_value::Value;

mod common;
mod vm_runner;

fn legacy(query: &str, strict: bool) -> Result<Value, String> {
    let mode = match strict {
        true => EvaluationMode::Strict,
        false => EvaluationMode::Permissive,
    };
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = common::parse(query).expect("parse");
    let logical = common::lower(&catalog, &parsed).expect("lower");
    let plan = common::compile(mode, &catalog, logical).map_err(|e| format!("{e:?}"))?;
    let evaluated = common::evaluate(plan, MapBindings::default()).map_err(|e| format!("{e:?}"))?;
    Ok(evaluated.result)
}

fn vm(query: &str, strict: bool) -> Result<Value, String> {
    vm_runner::run_vm(&Value::Null, strict, 1_000, query).result
}

/// `query` gives what `expected`, a query without CASE, gives.
#[track_caller]
fn check(query: &str, expected: &str) {
    for strict in [false, true] {
        let want = legacy(expected, strict).expect(expected);
        let results = [legacy(query, strict), vm(query, strict)];
        assert_eq!(
            results,
            [Ok(want.clone()), Ok(want)],
            "strict {strict}: {query}"
        );
    }
}

/// As [`check`], for an expression in a SELECT VALUE over one row.
#[track_caller]
fn check_expr(expr: &str, expected: &str) {
    let select = |e: &str| format!("SELECT VALUE {e} FROM <<0>> AS z");
    check(&select(expr), &select(expected));
}

#[test]
fn searched_case() {
    check_expr("CASE WHEN true THEN 'a' ELSE 'b' END", "'a'");
    check_expr("CASE WHEN false THEN 'a' ELSE 'b' END", "'b'");
    check_expr(
        "CASE WHEN 1 = 2 THEN 'a' WHEN 1 = 1 THEN 'b' WHEN true THEN 'c' END",
        "'b'",
    );
    // With no ELSE, NULL
    check_expr("CASE WHEN false THEN 'a' END", "NULL");
    // Only true takes a branch
    for condition in ["NULL", "MISSING", "NULL = 1", "1", "'x'", "JSON('true')"] {
        check_expr(
            &format!("CASE WHEN {condition} THEN 'a' ELSE 'b' END"),
            "'b'",
        );
    }
    check_expr("CASE WHEN `true` THEN 'a' ELSE 'b' END", "'a'");
}

#[test]
fn simple_case() {
    check_expr("CASE 2 WHEN 1 THEN 'a' WHEN 2 THEN 'b' ELSE 'c' END", "'b'");
    check_expr("CASE 3 WHEN 1 THEN 'a' WHEN 2 THEN 'b' ELSE 'c' END", "'c'");
    check_expr("CASE 3 WHEN 1 THEN 'a' END", "NULL");
    check_expr("CASE 2.0 WHEN 2 THEN 'a' ELSE 'b' END", "'a'");
    // NULL equals nothing
    check_expr("CASE NULL WHEN NULL THEN 'a' ELSE 'b' END", "'b'");
    check_expr("CASE MISSING WHEN MISSING THEN 'a' ELSE 'b' END", "'b'");
    check_expr(
        "CASE [1, 2] WHEN [1] THEN 'a' WHEN [1, 2] THEN 'b' END",
        "'b'",
    );
}

#[test]
fn a_result_is_passed_on_as_it_is() {
    for value in [
        "MISSING",
        "NULL",
        "[1, {'a': 2}]",
        "<<1>>",
        "JSON('{\"a\": [1]}')",
        "1.50",
        "`{a: 1}`",
    ] {
        check_expr(&format!("CASE WHEN true THEN {value} ELSE 0 END"), value);
        check_expr(&format!("CASE WHEN false THEN 0 ELSE {value} END"), value);
    }
}

// A branch that is not taken does not run, so its error is not raised, and neither is that of a later WHEN.
#[test]
fn a_branch_that_is_not_reached_does_not_run() {
    check_expr("CASE WHEN true THEN 1 ELSE 1 / 0 END", "1");
    check_expr("CASE WHEN true THEN 1 WHEN 1 / 0 = 1 THEN 2 END", "1");
    check_expr(
        "CASE 1 WHEN 1 THEN 1 WHEN 1 / 0 THEN 2 ELSE CAST('a' AS INT) END",
        "1",
    );
    check_expr("CASE WHEN false THEN {'a': 1}.b ELSE 2 END", "2");
    for query in [
        "SELECT VALUE CASE WHEN true THEN {'a': 1}.b END FROM <<0>> AS z",
        "SELECT VALUE CASE WHEN {'a': 1}.b THEN 1 END FROM <<0>> AS z",
    ] {
        for result in [legacy(query, true), vm(query, true)] {
            let error = result.expect_err(query);
            assert!(error.contains("found no value"), "{query}: {error}");
        }
    }
}

#[test]
fn nested_and_per_row() {
    let rows = "<<{'k': 1, 'v': 'a'}, {'k': 2, 'v': 'b'}, {'k': 3, 'v': 'c'}>> AS t";
    check(
        &format!(
            "SELECT VALUE CASE t.k WHEN 1 THEN CASE WHEN t.v = 'a' THEN 'one' ELSE 'x' END WHEN 2 THEN t.v || '!' ELSE t.v \
             END FROM {rows}"
        ),
        "SELECT VALUE x FROM <<'one', 'b!', 'c'>> AS x",
    );
    check(
        &format!(
            "SELECT VALUE t.k FROM {rows} WHERE CASE WHEN t.k > 1 THEN t.v = 'c' ELSE true END"
        ),
        "SELECT VALUE x FROM <<1, 3>> AS x",
    );
    check(
        &format!("SELECT SUM(CASE WHEN t.k > 1 THEN t.k ELSE 0 END) AS s FROM {rows}"),
        "SELECT 5 AS s FROM <<0>> AS z",
    );
    check(
        &format!(
            "SELECT CASE WHEN t.k = 2 THEN 'even' ELSE 'odd' END AS p, COUNT(*) AS n FROM {rows} \
             GROUP BY CASE WHEN t.k = 2 THEN 'even' ELSE 'odd' END AS p"
        ),
        "SELECT x.p AS p, x.n AS n FROM <<{'p': 'odd', 'n': 2}, {'p': 'even', 'n': 1}>> AS x",
    );
    check(
        &format!("SELECT VALUE CASE WHEN EXISTS(SELECT VALUE y FROM <<1, 2>> AS y WHERE y = t.k) THEN t.k ELSE 0 END FROM {rows}"),
        "SELECT VALUE x FROM <<1, 2, 0>> AS x",
    );
}

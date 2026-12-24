//! SUM, AVG, ANY, EVERY and arithmetic over a value they do not take, on both engines: an error in strict mode, and
//! MISSING in permissive mode.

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

fn both(query: &str, strict: bool) -> [Result<Value, String>; 2] {
    [legacy(query, strict), vm(query, strict)]
}

/// The aggregate `name` over `rows`, in SQL and `COLL_*` form, plain, with DISTINCT and with a GROUP BY.
fn queries(name: &str, rows: &str) -> [String; 5] {
    [
        format!("SELECT {name}(v) AS r FROM {rows} AS v"),
        format!("SELECT {name}(DISTINCT v) AS r FROM {rows} AS v"),
        format!("SELECT {name}(v) AS r FROM {rows} AS v GROUP BY 1"),
        format!("SELECT COLL_{name}({rows}) AS r FROM <<0>> AS z"),
        format!("SELECT COLL_{name}(DISTINCT {rows}) AS r FROM <<0>> AS z"),
    ]
}

#[test]
fn a_value_of_the_wrong_type_is_refused() {
    let want = legacy("<<{}>>", false).unwrap();
    for (name, all_rows) in [
        (
            "SUM",
            ["<<'a'>>", "<<1, 'a'>>", "<<'a', 1>>", "<<1, true, NULL>>"],
        ),
        (
            "AVG",
            ["<<'a'>>", "<<1, 'a'>>", "<<'a', 1>>", "<<1, true, NULL>>"],
        ),
        (
            "ANY",
            ["<<1>>", "<<true, 1>>", "<<1, true>>", "<<true, 'a', NULL>>"],
        ),
        (
            "EVERY",
            ["<<1>>", "<<true, 1>>", "<<1, true>>", "<<true, 'a', NULL>>"],
        ),
    ] {
        for rows in all_rows {
            for query in queries(name, rows) {
                assert_eq!(
                    both(&query, false),
                    [Ok(want.clone()), Ok(want.clone())],
                    "{query}"
                );
                for result in both(&query, true) {
                    let error = result.expect_err(&query);
                    // `COLL_*` in partiql-eval checks the type of its argument first
                    let names_type =
                        error.contains("a value of type") || error.contains("expected `(");
                    assert!(names_type, "{query}: {error}");
                }
            }
        }
    }
}

#[test]
fn null_and_missing_are_skipped() {
    for strict in [false, true] {
        for (name, rows, want) in [
            ("SUM", "<<1, NULL, 2>>", "3"),
            ("AVG", "<<1, NULL, 2>>", "1.5"),
            ("ANY", "<<false, NULL, true>>", "true"),
            ("EVERY", "<<false, NULL, true>>", "false"),
            ("SUM", "<<NULL>>", "NULL"),
            // An Ion value is the value it holds
            ("SUM", "<<`1`, `null.int`, 2>>", "3"),
            ("AVG", "<<`1`, `2`>>", "1.5"),
            ("ANY", "<<`false`, `null.bool`, `true`>>", "true"),
            ("EVERY", "<<`true`, false>>", "false"),
            // These take any value
            ("COUNT", "<<'a', NULL, 1>>", "2"),
            ("MIN", "<<'a', NULL, 1>>", "1"),
            ("MAX", "<<'a', NULL, 1>>", "'a'"),
        ] {
            for query in queries(name, rows) {
                let want = legacy(&format!("<<{{'r': {want}}}>>"), false).unwrap();
                assert_eq!(
                    both(&query, strict),
                    [Ok(want.clone()), Ok(want)],
                    "{query}"
                );
            }
        }
    }
}

/// An operand that is no number is a mismatch beside NULL and MISSING too. partiql-eval has no
/// `^`.
#[test]
fn arithmetic_refuses_a_value_that_is_not_a_number() {
    let missing = legacy("<<MISSING>>", false).unwrap();
    for wrong in ["'a'", "true", "[1]", "`\"a\"`"] {
        for other in ["1", "NULL", "MISSING"] {
            for op in ["+", "-", "*", "/", "%"] {
                for expr in [
                    format!("{wrong} {op} {other}"),
                    format!("{other} {op} {wrong}"),
                ] {
                    let query = format!("SELECT VALUE {expr} FROM <<0>> AS z");
                    let want = [Ok(missing.clone()), Ok(missing.clone())];
                    assert_eq!(both(&query, false), want, "{expr}");
                    let [legacy, vm] = both(&query, true).map(|r| r.expect_err(&expr));
                    assert!(
                        legacy.contains("expected `("),
                        "partiql-eval: {expr}: {legacy}"
                    );
                    assert!(
                        vm.contains("arithmetic takes numbers"),
                        "partiql-vm: {expr}: {vm}"
                    );
                }
            }
        }
    }
}

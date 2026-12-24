//! SUM, AVG, ANY, EVERY and arithmetic over a value they do not take, on both engines: an error in strict mode, and
//! MISSING in permissive mode. Arithmetic with no result in range is an error in both modes.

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
                    for result in both(&query, true) {
                        let error = result.expect_err(&expr);
                        let mismatch = error.contains("arithmetic takes numbers")
                            || error.contains("expected `(");
                        assert!(mismatch, "{expr}: {error}");
                    }
                }
            }
        }
    }
}

const INT_MAX: &str = "9223372036854775807";
const INT_MIN: &str = "(-9223372036854775807 - 1)";
const DECIMAL_MAX: &str = "79228162514264337593543950335.";

/// Asserts that each engine refuses `query` with an arithmetic error, in both modes.
fn assert_arithmetic_error(query: &str) {
    for strict in [false, true] {
        let [legacy, vm] = both(query, strict).map(|r| r.expect_err(query));
        assert!(
            legacy.contains("[Arithmetic(") && !legacy.contains("), "),
            "partiql-eval: strict={strict}: {query}: {legacy}"
        );
        assert!(
            vm.contains("arithmetic error"),
            "partiql-vm: strict={strict}: {query}: {vm}"
        );
    }
}

#[test]
fn arithmetic_out_of_range_is_an_error() {
    for expr in [
        format!("{INT_MAX} + v"),
        format!("{INT_MIN} - v"),
        format!("{INT_MAX} * (v + 1)"),
        format!("{INT_MIN} / -v"),
        format!("-{INT_MIN}"),
        format!("ABS({INT_MIN})"),
        format!("{DECIMAL_MAX} + v"),
        format!("-{DECIMAL_MAX} - v"),
        format!("{DECIMAL_MAX} * 10.0"),
        format!("{DECIMAL_MAX} / 0.1"),
        format!("CAST({INT_MAX} + v AS STRING)"),
    ] {
        assert_arithmetic_error(&format!("SELECT VALUE {expr} FROM <<1, 1>> AS v"));
    }
}

#[test]
fn a_zero_divisor_is_an_error() {
    for expr in [
        "v / 0",
        "v % 0",
        "MOD(v, 0)",
        "v / 0.0",
        "v % 0.0",
        "1.5 / (v - 1)",
        "1.5 % (v - 1)",
        "MOD(1.5, 0)",
    ] {
        assert_arithmetic_error(&format!("SELECT VALUE {expr} FROM <<1, 1>> AS v"));
        assert_arithmetic_error(&format!(
            "SELECT VALUE v FROM <<1, 1>> AS v WHERE {expr} = 1"
        ));
    }
}

#[test]
fn arithmetic_at_the_ends_of_the_range_has_a_result() {
    for (expr, want) in [
        (format!("{INT_MAX} - 1 + v"), INT_MAX),
        (format!("{INT_MIN} + 1 - v"), "-9223372036854775808"),
        (format!("{INT_MIN} % -v"), "0"),
        (format!("MOD({INT_MIN}, -v)"), "0"),
        (format!("ABS({INT_MIN} + v)"), INT_MAX),
        (format!("{DECIMAL_MAX} - 1. + v"), DECIMAL_MAX),
        // An unknown or a value of the wrong type decides before the divisor does
        ("NULL / (v - 1)".to_string(), "NULL"),
        ("MOD(NULL, 0)".to_string(), "NULL"),
        ("MISSING / (v - 1)".to_string(), "MISSING"),
    ] {
        let query = format!("SELECT VALUE {expr} FROM <<1>> AS v");
        let want = legacy(&format!("<<{want}>>"), false).unwrap();
        for strict in [false, true] {
            assert_eq!(
                both(&query, strict),
                [Ok(want.clone()), Ok(want.clone())],
                "strict={strict}: {query}"
            );
        }
    }
}

/// An operand that is never evaluated raises no error.
#[test]
fn an_arithmetic_error_needs_an_evaluated_operand() {
    for expr in ["CASE WHEN true THEN 1 ELSE 1 / 0 END", "COALESCE(1, 1 / 0)"] {
        let query = format!("SELECT VALUE {expr} FROM <<0>> AS v");
        let want = legacy("<<1>>", false).unwrap();
        for strict in [false, true] {
            assert_eq!(
                both(&query, strict),
                [Ok(want.clone()), Ok(want.clone())],
                "{query}"
            );
        }
    }
}

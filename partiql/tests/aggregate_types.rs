//! SUM, AVG, ANY, EVERY and arithmetic over a value they do not take, on both engines: an error in strict mode, and
//! MISSING in permissive mode. Also the totals of SUM and AVG.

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

/// Without GROUP BY, partiql-vm aggregates each row as it reads it, and an error of an aggregate still waits for the
/// last row: an error in reading any row comes first. partiql-eval reports every error, so only the VM's is checked.
#[test]
fn an_error_in_a_row_comes_before_an_error_of_an_aggregate() {
    let not_a_number = "type error: CAST to INT: the text 'x' is not a number";
    let bad_row = "CASE WHEN v = 1 THEN 'a' ELSE CAST('x' AS INT) END";
    let any_first = "type error: ANY cannot aggregate a value of type INT";
    let sum = "type error: SUM or AVG cannot aggregate a value of type STRING";
    for (query, error) in [
        (format!("SUM({bad_row}) AS s FROM [1, 2] AS v"), not_a_number),
        (format!("ANY({bad_row}) AS s FROM [1, 2] AS v"), not_a_number),
        (
            format!("SUM(CASE WHEN v = 1 THEN CAST('x' AS INT) ELSE v END) AS s FROM [{DECIMAL_MAX}, 2, 1] AS v"),
            not_a_number,
        ),
        // Then the first row's error, and in one row the first aggregate's
        ("SUM(v) AS s, ANY(v) AS a FROM [1, true] AS v".to_string(), any_first),
        ("SUM(v) AS s, ANY(v) AS a FROM ['a', 1] AS v".to_string(), sum),
        (format!("SUM(v) AS s FROM [{DECIMAL_MAX}, 1, 'a'] AS v"), sum),
        // An aggregate inside a row has errors of its own
        (
            "SUM(v) AS s, COUNT((SELECT SUM(w) AS x FROM <<1>> AS w)) AS c FROM ['a', 1] AS v".to_string(),
            sum,
        ),
        (
            format!("SUM(v) AS s, COUNT((SELECT SUM(w + v) AS x FROM [{INT_MAX}] AS w)) AS c FROM [-1, true, 1] AS v"),
            "type error: arithmetic takes numbers, not INT and BOOL",
        ),
    ] {
        let query = format!("SELECT {query}");
        assert_eq!(vm(&query, true), Err(error.to_string()), "{query}");
    }
    // A total out of range is an error in permissive mode too
    let query = format!("SELECT AVG(v) AS s, COUNT(*) AS c FROM [{DECIMAL_MAX}, 1] AS v");
    assert_eq!(vm(&query, false), Err(TOTAL_OUT_OF_RANGE.to_string()));
}

#[test]
fn aggregates_without_group_by() {
    let all = "COUNT(*) AS n, COUNT(v) AS c, SUM(v) AS s, AVG(v) AS a, ANY(v) AS y, EVERY(v) AS e";
    let none = "'c': 0, 's': NULL, 'a': NULL, 'y': NULL, 'e': NULL";
    for (query, expected) in [
        (format!("SELECT {all} FROM <<>> AS v"), format!("<<{{'n': 0, {none}}}>>")),
        (format!("SELECT {all} FROM <<NULL, NULL>> AS v"), format!("<<{{'n': 2, {none}}}>>")),
        (format!("SELECT {all} FROM <<MISSING, MISSING>> AS v"), format!("<<{{'n': 2, {none}}}>>")),
        (
            "SELECT COUNT(*) AS n, COUNT(v) AS c, SUM(v) AS s FROM <<NULL, 1, MISSING, 2.5, 3e0>> AS v".to_string(),
            "<<{'n': 5, 'c': 3, 's': 6.5}>>".to_string(),
        ),
        // An Ion value counts as the value it holds
        (
            "SELECT COUNT(v) AS c, SUM(v) AS s, AVG(v) AS a FROM <<`1`, `null`, `2.5`, 4>> AS v".to_string(),
            "<<{'c': 3, 's': 7.5, 'a': 2.5}>>".to_string(),
        ),
        // Each run starts again
        (
            "SELECT VALUE COLL_SUM(SELECT VALUE x.s FROM (SELECT SUM(w) AS s FROM v AS w) AS x) \
             FROM [[1, 2], [], [4]] AS v"
                .to_string(),
            "<<3, NULL, 4>>".to_string(),
        ),
        // Beside an aggregate that needs the rows again
        (
            "SELECT COUNT(*) AS n, SUM(v) AS s, SUM(DISTINCT v) AS d, MAX(v) AS m FROM <<1, 2, 1>> AS v".to_string(),
            "<<{'n': 3, 's': 4, 'd': 3, 'm': 2}>>".to_string(),
        ),
        // Over other operators
        (
            "SELECT SUM(x.v) AS s FROM (SELECT v AS v FROM <<3, 1, 2>> AS v ORDER BY v LIMIT 2) AS x".to_string(),
            "<<{'s': 3}>>".to_string(),
        ),
        (
            "SELECT COUNT(b) AS c, COUNT(*) AS n FROM <<1, 2>> AS a LEFT JOIN <<2>> AS b ON a = b".to_string(),
            "<<{'c': 1, 'n': 2}>>".to_string(),
        ),
    ] {
        for strict in [false, true] {
            let want = legacy(&expected, false);
            assert_eq!(both(&query, strict), [want.clone(), want], "{query}, strict: {strict}");
        }
    }
}

const INT_MAX: &str = "9223372036854775807";
const INT_MIN: &str = "(-9223372036854775807 - 1)";
const DECIMAL_MAX: &str = "79228162514264337593543950335.";
const TOTAL_OUT_OF_RANGE: &str = "arithmetic error: the total is out of range";

#[test]
fn a_total_out_of_range_is_an_error() {
    for name in ["SUM", "AVG"] {
        for rows in [
            format!("<<{DECIMAL_MAX}, 1.0>>"),
            format!("<<{DECIMAL_MAX}, 1>>"),
            format!("<<1, {DECIMAL_MAX}>>"),
            format!("<<-{DECIMAL_MAX}, -1.0>>"),
        ] {
            for query in queries(name, &rows) {
                for strict in [false, true] {
                    let [legacy, vm] = both(&query, strict).map(|r| r.expect_err(&query));
                    assert!(legacy.contains("[TotalOutOfRange]"), "{query}: {legacy}");
                    assert_eq!(vm, TOTAL_OUT_OF_RANGE, "{query}");
                }
            }
        }
    }
}

/// The total doesn't matter then, on either side of the wrong value.
#[test]
fn a_value_of_the_wrong_type_decides_before_a_total_out_of_range() {
    let want = legacy("<<{}>>", false).unwrap();
    for name in ["SUM", "AVG"] {
        for rows in [
            format!("[{DECIMAL_MAX}, 1, 'a']"),
            format!("['a', {DECIMAL_MAX}, 1]"),
        ] {
            for query in queries(name, &rows) {
                let permissive = [Ok(want.clone()), Ok(want.clone())];
                assert_eq!(both(&query, false), permissive, "{query}");
                for error in both(&query, true).map(|r| r.expect_err(&query)) {
                    assert!(
                        !error.contains("out of range") && !error.contains("OutOfRange"),
                        "{query}: {error}"
                    );
                }
            }
        }
    }
}

/// The total of integers is exact in any order, and its type is INTEGER whenever it fits. The average of integers is a
/// DECIMAL, and of floats a float.
#[test]
fn a_total_of_integers_is_exact() {
    for (name, rows, want) in [
        ("SUM", format!("<<{INT_MAX}, 0>>"), INT_MAX),
        (
            "SUM",
            format!("<<{INT_MIN}, 1, -1>>"),
            "-9223372036854775808",
        ),
        ("SUM", format!("<<{INT_MAX}, 1>>"), "9223372036854775808."),
        ("SUM", format!("<<{INT_MIN}, -1>>"), "-9223372036854775809."),
        (
            "SUM",
            format!("<<{INT_MAX}, 1, -2>>"),
            "9223372036854775806",
        ),
        (
            "SUM",
            format!("<<{INT_MAX}, -2, 1>>"),
            "9223372036854775806",
        ),
        (
            "SUM",
            format!("<<{INT_MIN}, -1, 2>>"),
            "-9223372036854775807",
        ),
        (
            "SUM",
            format!("<<{INT_MAX}, 9223372036854775806, 9223372036854775805>>"),
            "27670116110564327418.",
        ),
        // The other type takes the exact total too
        (
            "SUM",
            format!("<<{INT_MAX}, 1, 0.5>>"),
            "9223372036854775808.5",
        ),
        (
            "SUM",
            format!("<<{INT_MAX}, 1, 0e0>>"),
            "9223372036854775808e0",
        ),
        ("SUM", format!("<<{DECIMAL_MAX}, 0>>"), DECIMAL_MAX),
        (
            "AVG",
            format!("<<{INT_MAX}, 0, NULL>>"),
            "4611686018427387903.5",
        ),
        ("AVG", format!("<<{INT_MAX}, 1>>"), "4611686018427387904."),
        ("AVG", format!("<<{INT_MIN}, -2>>"), "-4611686018427387905."),
        ("AVG", "<<1e0, 2e0>>".to_string(), "1.5e0"),
        ("COUNT", format!("<<{INT_MAX}, {INT_MIN}, 1>>"), "3"),
    ] {
        for query in queries(name, &rows) {
            let want = legacy(&format!("<<{{'r': {want}}}>>"), false).unwrap();
            for strict in [false, true] {
                // An INTEGER and a DECIMAL can be equal
                let types = |v: &Value| {
                    let text = format!("{v:?}");
                    ["Integer(", "Decimal(", "Real("].map(|name| text.contains(name))
                };
                for result in both(&query, strict).map(|r| r.expect(&query)) {
                    assert_eq!(result, want, "strict={strict}: {query}");
                    assert_eq!(types(&result), types(&want), "{query}: {result:?}");
                }
            }
        }
    }
}

/// Each group has its own total.
#[test]
fn a_total_starts_again_for_each_group() {
    let query = format!(
        "SELECT k, SUM(t.v) AS s, AVG(t.v) AS a FROM <<{{'k': 1, 'v': {INT_MAX}}}, {{'k': 1, 'v': 1}}, {{'k': 2, 'v': 1}}>> AS t GROUP BY t.k AS k ORDER BY k"
    );
    let want = "[{'k': 1, 's': 9223372036854775808., 'a': 4611686018427387904.}, {'k': 2, 's': 1, 'a': 1.}]";
    let want = legacy(want, false).unwrap();
    for strict in [false, true] {
        assert_eq!(both(&query, strict), [Ok(want.clone()), Ok(want.clone())]);
    }
}

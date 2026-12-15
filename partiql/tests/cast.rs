use crate::common::{eval_query, TestError};
use assert_matches::assert_matches;
use partiql_eval::plan::EvaluationMode;
use partiql_value::datum::DatumLower;
use partiql_value::Value;

mod common;

const PERMISSIVE: bool = false;
const STRICT: bool = true;

fn mode(strict: bool) -> EvaluationMode {
    if strict {
        EvaluationMode::Strict
    } else {
        EvaluationMode::Permissive
    }
}

#[track_caller]
fn value(statement: &str, strict: bool) -> Value {
    match eval_query(statement, mode(strict)) {
        Ok(evaluated) => evaluated.result,
        Err(err) => panic!("`{statement}` (strict: {strict}) failed: {err:?}"),
    }
}

/// Each `(cast, expected)`: the cast evaluates, in both modes unless `expected` is `MISSING`
/// (a cast that fails), to what the expression `expected` evaluates to.
#[track_caller]
fn assert_casts(cases: &[(&str, &str)]) {
    for (cast, expected) in cases {
        // An Ion literal in `expected` is compared as the value it holds.
        let want = value(expected, PERMISSIVE)
            .into_lower()
            .expect("the expected value");
        let modes: &[bool] = if want == Value::Missing {
            &[PERMISSIVE]
        } else {
            &[PERMISSIVE, STRICT]
        };
        for &strict in modes {
            assert_eq!(value(cast, strict), want, "`{cast}` (strict: {strict})");
        }
    }
}

#[test]
fn cast_to_numbers() {
    assert_casts(&[
        ("CAST(true AS INT)", "1"),
        ("CAST(false AS BIGINT)", "0"),
        ("CAST(1.5 AS INT)", "2"),
        ("CAST(0.5 AS INT)", "0"),
        ("CAST(-1.5 AS INT)", "-2"),
        ("CAST(`1.5e0` AS INT)", "2"),
        ("CAST(`-0.9e0` AS SMALLINT)", "-1"),
        ("CAST(32767 AS SMALLINT)", "32767"),
        ("CAST(32768 AS SMALLINT)", "MISSING"),
        ("CAST(2147483648 AS INTEGER)", "MISSING"),
        ("CAST(2147483648 AS BIGINT)", "2147483648"),
        ("CAST('01' AS INT)", "1"),
        ("CAST('-0x0A' AS INT)", "-10"),
        ("CAST('+0b10' AS INT4)", "2"),
        ("CAST(' 12 ' AS INT)", "12"),
        ("CAST('1_000' AS INT)", "1000"),
        ("CAST('2.5' AS INT)", "2"),
        ("CAST('2e10' AS INT)", "MISSING"),
        ("CAST('00xA' AS INT)", "MISSING"),
        ("CAST('hello' AS INT)", "MISSING"),
        ("CAST('' AS INT)", "MISSING"),
        ("CAST(5 AS DECIMAL)", "5."),
        // Without a precision and scale, DECIMAL and NUMERIC have scale 0.
        ("CAST('1.25' AS NUMERIC)", "1."),
        ("CAST(2.5 AS DECIMAL)", "3."),
        ("CAST(-2.5 AS DECIMAL)", "-3."),
        ("CAST(`2.5e0` AS DECIMAL)", "3."),
        ("CAST(true AS DEC)", "1."),
        ("CAST(2 AS DOUBLE PRECISION)", "`2e0`"),
        ("CAST('1.5' AS FLOAT)", "`1.5e0`"),
        ("CAST(1.5 AS REAL)", "`1.5e0`"),
        ("CAST(`1e300` AS REAL)", "MISSING"),
        ("CAST(`1e300` AS DOUBLE PRECISION)", "`1e300`"),
        // A huge exponent, and number text beyond the digits of a decimal, read as numbers.
        ("CAST('0d999999999999999999' AS INT)", "0"),
        ("CAST('0d-99999999' AS INT)", "0"),
        ("CAST('1d-99999999' AS INT)", "0"),
        ("CAST('1d30' AS INT)", "MISSING"),
        ("CAST('1d999999999999999999' AS INT)", "MISSING"),
        ("CAST('0.000000000000000000000000000001' AS INT)", "0"),
        (
            "CAST('3.14159265358979323846264338327950288' AS DOUBLE PRECISION)",
            "`3.141592653589793e0`",
        ),
        (
            "CAST('123456789012345678901234567890123456789' AS DOUBLE PRECISION)",
            "`1.2345678901234568e38`",
        ),
        ("CAST('1e400' AS DOUBLE PRECISION)", "MISSING"),
        ("CAST('1e400' AS INT)", "MISSING"),
        (
            "CAST(CAST(CAST('+inf' AS DOUBLE PRECISION) AS STRING) AS DOUBLE PRECISION)",
            "`+inf`",
        ),
        ("CAST(CAST('-inf' AS DOUBLE PRECISION) AS STRING)", "'-inf'"),
        // FLOAT is REAL.
        ("CAST(0.5 AS FLOAT)", "`0.5e0`"),
        ("CAST(`1e300` AS FLOAT)", "MISSING"),
        ("CAST([1] AS INT)", "MISSING"),
        ("CAST({'a': 1} AS INT)", "MISSING"),
        ("CAST(<<1>> AS INT)", "MISSING"),
    ]);
}

#[test]
fn cast_to_booleans() {
    assert_casts(&[
        ("CAST(0 AS BOOL)", "false"),
        ("CAST(-3 AS BOOLEAN)", "true"),
        ("CAST(0.0 AS BOOL)", "false"),
        ("CAST(`2e0` AS BOOL)", "true"),
        ("CAST(' TRUE ' AS BOOL)", "true"),
        ("CAST('false' AS BOOL)", "false"),
        ("CAST('yes' AS BOOL)", "MISSING"),
        // Only Ion's white space is trimmed, as for numbers.
        ("CAST('\u{a0}true' AS BOOL)", "MISSING"),
        ("CAST('\ttrue\n' AS BOOL)", "true"),
        ("CAST(true AS BOOL)", "true"),
    ]);
}

#[test]
fn cast_to_strings() {
    assert_casts(&[
        ("CAST(12 AS STRING)", "'12'"),
        ("CAST(1.25 AS STRING)", "'1.25'"),
        ("CAST(true AS STRING)", "'true'"),
        ("CAST('abc' AS VARCHAR(10))", "'abc'"),
        ("CAST('abc' AS VARCHAR(2))", "'ab'"),
        ("CAST(123 AS CHARACTER VARYING(2))", "'12'"),
        // Without a length, CHAR and VARCHAR have length 1.
        ("CAST('abc' AS VARCHAR)", "'a'"),
        ("CAST('abc' AS CHAR)", "'a'"),
        ("CAST('ab' AS CHAR(4))", "'ab  '"),
        ("CAST('abcd' AS CHARACTER(2))", "'ab'"),
        // A CHAR longer than 1048576 characters is not supported.
        ("CAST('a' AS CHAR(1048577))", "MISSING"),
        ("CAST('abc' AS VARCHAR(2147483647))", "'abc'"),
        ("CAST([1] AS STRING)", "MISSING"),
    ]);
}

#[test]
fn cast_of_null_and_missing() {
    assert_casts(&[
        ("CAST(NULL AS INT)", "NULL"),
        ("CAST(NULL AS VARCHAR(3))", "NULL"),
        ("CAST(NULL AS ANY)", "NULL"),
        ("CAST(MISSING AS INT)", "MISSING"),
        ("CAST(MISSING AS STRING)", "MISSING"),
    ]);
}

// The datetime conversions are tested in partiql-eval, on datetime values: the older planner
// does not lower datetime literals.
#[test]
fn text_and_numbers_do_not_cast_to_datetimes() {
    assert_casts(&[
        ("CAST('2020-01-02' AS DATE)", "MISSING"),
        ("CAST(1 AS DATE)", "MISSING"),
        ("CAST('03:04:05' AS TIME)", "MISSING"),
        ("CAST(true AS TIMESTAMP)", "MISSING"),
    ]);
}

#[test]
fn cast_of_collections_and_structs() {
    assert_casts(&[
        ("CAST([1, 2] AS BAG)", "<<1, 2>>"),
        ("CAST(<<1>> AS LIST)", "[1]"),
        ("CAST([1, 2] AS LIST)", "[1, 2]"),
        ("CAST({'a': 1} AS STRUCT)", "{'a': 1}"),
        ("CAST({'a': 1} AS TUPLE)", "{'a': 1}"),
        ("CAST([1] AS STRUCT)", "MISSING"),
        ("CAST({'a': 1} AS BAG)", "MISSING"),
        ("CAST('a' AS LIST)", "MISSING"),
    ]);
}

#[test]
fn cast_to_any_returns_the_operand() {
    assert_casts(&[
        ("CAST(1 AS ANY)", "1"),
        ("CAST('a' AS ANY)", "'a'"),
        ("CAST([1] AS ANY)", "[1]"),
    ]);
}

#[test]
fn a_failed_cast_is_an_error_in_strict_mode() {
    for cast in [
        "CAST('hello' AS INT)",
        "CAST(32768 AS SMALLINT)",
        "CAST([1] AS STRING)",
        "CAST('yes' AS BOOL)",
    ] {
        assert_matches!(
            eval_query(cast, mode(STRICT)),
            Err(TestError::Eval(_)),
            "{cast}"
        );
    }
}

#[test]
fn a_cast_to_null_or_missing_fails_in_both_modes() {
    for cast in [
        "CAST(NULL AS NULL)",
        "CAST(1 AS NULL)",
        "CAST(MISSING AS MISSING)",
    ] {
        for strict in [PERMISSIVE, STRICT] {
            assert_matches!(
                eval_query(cast, mode(strict)),
                Err(TestError::Plan(_)),
                "{cast} (strict: {strict})"
            );
        }
    }
}

#[test]
fn a_cast_over_rows() {
    let rows = value(
        "SELECT VALUE CAST(x AS INT) FROM <<'1', 2.5, 'x', NULL>> AS x",
        PERMISSIVE,
    );
    let want = value("<<1, 2, MISSING, NULL>>", PERMISSIVE);
    assert_eq!(rows, want);
}

use crate::common::{eval_query, TestError};
use assert_matches::assert_matches;
use partiql_eval::plan::EvaluationMode;
use partiql_value::datum::DatumLower;
use partiql_value::Value;

mod cast_cases;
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

/// Each `(cast, expected)` of [`cast_cases`]: the cast evaluates, in both modes, to what the
/// expression `expected` evaluates to, or, when that is MISSING and `fails` is set, is MISSING in
/// permissive mode and an evaluation error in strict mode.
#[track_caller]
fn assert_casts(cases: &[(&str, &str)], fails: bool) {
    for (cast, expected) in cases {
        // An Ion literal in `expected` is compared as the value it holds.
        let want = value(expected, PERMISSIVE)
            .into_lower()
            .expect("the expected value");
        assert_eq!(value(cast, PERMISSIVE), want, "`{cast}`");
        if want == Value::Missing && fails {
            let err = strict_error(cast);
            assert!(err.contains("CAST to "), "`{cast}` (strict): {err}");
        } else {
            assert_eq!(value(cast, STRICT), want, "`{cast}` (strict)");
        }
    }
}

#[test]
fn cast_cases() {
    for (_, cases) in cast_cases::ALL {
        assert_casts(cases, cases != cast_cases::NULL_AND_MISSING);
    }
}

/// The tree-walking evaluator keeps a datetime's nanoseconds (the VM keeps microseconds).
#[test]
fn a_datetime_keeps_its_nanoseconds() {
    assert_casts(
        &[(
            "CAST(`2017-01-02T03:04:05.123456789+01:00` AS STRING)",
            "'2017-01-02T03:04:05.123456789+01:00'",
        )],
        true,
    );
}

#[test]
fn a_failed_cast_is_an_error_in_strict_mode() {
    for cast in [
        (
            "CAST('hello' AS INT)",
            "CAST to INT: the text 'hello' is not a number",
        ),
        (
            "CAST(32768 AS SMALLINT)",
            "CAST to SMALLINT: the number is out of the range of the type",
        ),
        (
            "CAST([1] AS STRING)",
            "CAST to STRING: a list does not convert",
        ),
        (
            "CAST('yes' AS BOOL)",
            "CAST to BOOL: the text does not convert",
        ),
    ] {
        let (cast, message) = cast;
        let err = strict_error(cast);
        assert!(err.contains(message), "{cast}: {err}");
    }
}

/// The evaluation error of `cast` in strict mode, as text.
#[track_caller]
fn strict_error(cast: &str) -> String {
    match eval_query(cast, mode(STRICT)) {
        Err(TestError::Eval(err)) => format!("{err:?}"),
        other => panic!("`{cast}` (strict): expected an evaluation error, got {other:?}"),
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

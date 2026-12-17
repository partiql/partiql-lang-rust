use crate::common::{eval_query, TestError};
use partiql_eval::plan::EvaluationMode;
use partiql_value::Value;

mod common;
mod overlaps_cases;

#[track_caller]
fn value(statement: &str, mode: EvaluationMode) -> Value {
    match eval_query(statement, mode) {
        Ok(evaluated) => evaluated.result,
        Err(err) => panic!("`{statement}` failed: {err:?}"),
    }
}

/// Each case of [`overlaps_cases::VALUES`] has its expected value in both modes.
#[test]
fn overlaps_cases() {
    for (group, cases) in overlaps_cases::VALUES {
        for (query, expected) in cases {
            let want = value(expected, EvaluationMode::Permissive);
            for (mode, name) in [
                (EvaluationMode::Permissive, "permissive"),
                (EvaluationMode::Strict, "strict"),
            ] {
                assert_eq!(value(query, mode), want, "{group}: `{query}` ({name})");
            }
        }
    }
}

/// Each case of [`overlaps_cases::DATA_ERRORS`] is MISSING, and an error in strict mode.
#[test]
fn overlaps_data_errors() {
    for (query, _) in overlaps_cases::DATA_ERRORS {
        assert_eq!(
            value(query, EvaluationMode::Permissive),
            Value::Missing,
            "`{query}`"
        );
        match eval_query(query, EvaluationMode::Strict) {
            Err(TestError::Eval(err)) => {
                let err = format!("{err:?}");
                assert!(err.contains("OVERLAPS: "), "`{query}` (strict): {err}");
            }
            other => panic!("`{query}` (strict): expected an evaluation error, got {other:?}"),
        }
    }
}

/// Each case of [`overlaps_cases::MESSAGES`] is an error with its message in strict mode.
#[test]
fn overlaps_error_messages() {
    for (query, message) in overlaps_cases::MESSAGES {
        match eval_query(query, EvaluationMode::Strict) {
            Err(TestError::Eval(err)) => {
                let err = format!("{err:?}");
                assert!(err.contains(message), "`{query}` (strict): {err}");
            }
            other => panic!("`{query}` (strict): expected an evaluation error, got {other:?}"),
        }
    }
}

/// An interval literal is a value of its own: displayed as a literal that reads back, and
/// equal to another of the same kind and amount, as SQL compares intervals.
#[test]
fn interval_values() {
    let v = |q| value(q, EvaluationMode::Permissive);
    assert_eq!(
        v("INTERVAL '-999:59:59.123456789' HOUR(3) TO SECOND(9)").to_string(),
        "INTERVAL '-41 15:59:59.123456789' DAY TO SECOND(9)"
    );
    assert_eq!(v("INTERVAL '1' YEAR"), v("INTERVAL '12' MONTH"));
    assert_eq!(
        v("INTERVAL '1' DAY"),
        v("INTERVAL '24:00' HOUR(2) TO MINUTE")
    );
    assert_ne!(v("INTERVAL '0' DAY"), v("INTERVAL '0' MONTH"));
    assert_eq!(
        v("INTERVAL '1' DAY < INTERVAL '25' HOUR"),
        Value::Boolean(true)
    );
    // A year-month and a day-time interval do not compare.
    assert_eq!(v("INTERVAL '1' DAY < INTERVAL '1' MONTH"), Value::Missing);
    // Nested in tuples, equal intervals are one value to DISTINCT, however written.
    assert_eq!(
        v("SELECT DISTINCT VALUE t FROM << {'i': INTERVAL '1' YEAR}, {'i': INTERVAL '12' MONTH}, {'i': INTERVAL '1' DAY} >> AS t"),
        v("<< {'i': INTERVAL '1' YEAR}, {'i': INTERVAL '1' DAY} >>")
    );
    // ORDER BY: year-month intervals before day-time ones, each by amount (as the VM does).
    assert_eq!(
        v("SELECT VALUE i FROM << INTERVAL '1' DAY, INTERVAL '1' YEAR, INTERVAL '2' HOUR, INTERVAL '-1' MONTH >> AS i ORDER BY i"),
        v("[INTERVAL '-1' MONTH, INTERVAL '1' YEAR, INTERVAL '2' HOUR, INTERVAL '1' DAY]")
    );
    let printed = v("INTERVAL '2-6' YEAR TO MONTH").to_string();
    assert_eq!(v(&printed), v("INTERVAL '2-6' YEAR TO MONTH"), "{printed}");
}

/// Below a microsecond the tree-walking evaluator keeps nanoseconds, so its results differ from
/// the VM's (see [`overlaps_cases::SUB_MICROSECOND`], which the VM's tests run too).
#[test]
fn sub_microsecond_results() {
    for (query, tree_walking, _vm) in overlaps_cases::SUB_MICROSECOND {
        let want = value(tree_walking, EvaluationMode::Permissive);
        assert_eq!(value(query, EvaluationMode::Permissive), want, "`{query}`");
        assert_eq!(
            value(query, EvaluationMode::Strict),
            want,
            "`{query}` (strict)"
        );
    }
}

/// The legacy evaluator keeps nanoseconds: the first period ends 2 ns after it starts, so it
/// overlaps a period from 1 ns to 3 ns. With the interval's nanoseconds dropped it would end
/// as it starts, and the result would be false (the VM keeps microseconds, see its tests).
#[test]
fn a_period_keeps_its_nanoseconds() {
    assert_eq!(
        value(
            "(TIMESTAMP '2023-01-01 00:00:00', INTERVAL '0.000000002' SECOND(2, 9)) OVERLAPS (TIMESTAMP '2023-01-01 00:00:00.000000001', TIMESTAMP '2023-01-01 00:00:00.000000003')",
            EvaluationMode::Permissive
        ),
        Value::Boolean(true)
    );
}

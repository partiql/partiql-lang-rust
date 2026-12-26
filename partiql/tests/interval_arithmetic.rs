//! `+` and `-` with intervals (SQL:2023 part 2, 6.42 and 6.44). partiql-tests has the plain cases.
//! These are the edges: a day that a month does not have, the range of years, operands of the wrong
//! type and the digits of a second's fraction.

use crate::common::eval_query;
use partiql_eval::eval::DEFAULT_MAX_GRAPH_BINDINGS;
use partiql_eval::plan::EvaluationMode;
use partiql_value::{bag, Value};

mod common;
mod vm_runner;

/// The result of `statement` on both engines, which must agree; `None` for an error.
#[track_caller]
fn eval(statement: &str, strict: bool) -> Option<Value> {
    let mode = match strict {
        true => EvaluationMode::Strict,
        false => EvaluationMode::Permissive,
    };
    let result = eval_query(statement, mode).ok().map(|e| e.result);
    let vm = vm_runner::run_vm(&Value::Null, strict, DEFAULT_MAX_GRAPH_BINDINGS, statement)
        .result
        .ok();
    // As text: zoned datetimes with different offsets can be equal
    assert_eq!(
        format!("{vm:?}"),
        format!("{result:?}"),
        "strict {strict}: {statement}"
    );
    result
}

/// `expr` has the value of `expected` in both modes.
#[track_caller]
fn is(expr: &str, expected: &str) {
    for strict in [false, true] {
        let value = |e: &str| eval(&format!("SELECT VALUE {e} FROM <<1>>"), strict);
        let (value, expected) = (value(expr), value(expected));
        assert!(expected.is_some());
        assert_eq!(
            format!("{value:?}"),
            format!("{expected:?}"),
            "strict {strict}: {expr}"
        );
    }
}

/// `expr` has no value: MISSING, or an error in strict mode.
#[track_caller]
fn has_no_value(expr: &str) {
    let statement = format!("SELECT VALUE {expr} FROM <<1>>");
    assert_eq!(
        eval(&statement, false),
        Some(bag![Value::Missing].into()),
        "{expr}"
    );
    assert_eq!(eval(&statement, true), None, "{expr}");
}

#[test]
fn the_day_must_be_in_the_month() {
    // 22008: the DAY field stays as it is (6.42 GR 4), and the date must be valid (GR 6 b)
    has_no_value("DATE '2025-01-31' + INTERVAL '1' MONTH");
    has_no_value("INTERVAL '1' YEAR + DATE '2024-02-29'");
    has_no_value("DATE '2025-03-31' - INTERVAL '1' MONTH");
    has_no_value("TIMESTAMP '2025-01-31 01:02:03' + INTERVAL '1' MONTH");
    has_no_value("TIMESTAMP WITH TIME ZONE '2025-01-31 01:02:03+05:00' + INTERVAL '1' MONTH");
    is(
        "DATE '2025-01-31' + INTERVAL '2' MONTH",
        "DATE '2025-03-31'",
    );
    is("DATE '2024-02-29' + INTERVAL '4' YEAR", "DATE '2028-02-29'");
    is("DATE '2025-01-31' + INTERVAL '1' DAY", "DATE '2025-02-01'");
}

#[test]
fn the_year_must_be_1_to_9999() {
    is("DATE '9999-12-30' + INTERVAL '1' DAY", "DATE '9999-12-31'");
    is("DATE '0001-01-02' - INTERVAL '1' DAY", "DATE '0001-01-01'");
    has_no_value("DATE '9999-12-31' + INTERVAL '1' DAY");
    has_no_value("DATE '0001-01-01' - INTERVAL '1' DAY");
    has_no_value("DATE '9999-12-01' + INTERVAL '1' MONTH");
    has_no_value("TIMESTAMP '0001-01-01 00:00:00' - INTERVAL '0.1' SECOND");
    has_no_value("DATE '2025-01-01' + INTERVAL '999999999' DAY(9)");
}

#[test]
fn operands_of_other_types() {
    has_no_value("INTERVAL '1' DAY + INTERVAL '1' MONTH");
    has_no_value("INTERVAL '1' YEAR - INTERVAL '1' HOUR");
    has_no_value("INTERVAL '1' DAY - DATE '2025-01-01'");
    has_no_value("TIME '01:02:03' - INTERVAL '1' MONTH");
    has_no_value("DATE '2025-01-01' + 1");
    has_no_value("1 - INTERVAL '1' DAY");
    has_no_value("DATE '2025-01-01' + DATE '2025-01-01'");
    has_no_value("INTERVAL '1' DAY + 'a'");
    is("DATE '2025-01-01' + NULL", "NULL");
    is("NULL - INTERVAL '1' DAY", "NULL");
    is("INTERVAL '1' DAY + NULL", "NULL");
    for unknown in [
        "DATE '2025-01-01' + MISSING",
        "MISSING - INTERVAL '1' DAY",
        "INTERVAL '1' DAY + MISSING",
        "MISSING - DATE '2025-01-01'",
    ] {
        is(unknown, "MISSING");
    }
    is(
        "INTERVAL '1' DAY + INTERVAL '2' HOUR",
        "INTERVAL '1 02' DAY TO HOUR",
    );
}

#[test]
fn the_difference_of_datetimes() {
    is("DATE '2025-03-01' - DATE '2025-02-01'", "INTERVAL '28' DAY");
    is(
        "DATE '9999-12-31' - DATE '0001-01-01'",
        "INTERVAL '3652058' DAY(7)",
    );
    is(
        "TIMESTAMP '2025-01-01 00:00:00' - TIMESTAMP '2024-12-31 23:59:59.75'",
        "INTERVAL '0.25' SECOND",
    );
    // Values of different kinds that are equal have a difference of zero
    is(
        "TIMESTAMP '2025-01-02 00:00:00' - DATE '2025-01-02'",
        "INTERVAL '0' SECOND",
    );
    is(
        "DATE '2025-01-02' - TIMESTAMP WITH TIME ZONE '2025-01-02 00:00:00+01:00'",
        "INTERVAL '1' HOUR",
    );
    is(
        "TIME WITH TIME ZONE '23:30:00-02:00' - TIME '01:30:00'",
        "INTERVAL '0' SECOND",
    );
    // A time loses its offset without a wrap around midnight, up to 24 hours (6.44 GR 7 d)
    is(
        "TIME WITH TIME ZONE '01:00:00+05:00' - TIME '01:00:00'",
        "INTERVAL '-5' HOUR",
    );
    is(
        "TIME WITH TIME ZONE '23:00:00-12:00' - TIME WITH TIME ZONE '01:00:00+12:00'",
        "INTERVAL '22' HOUR",
    );
    is(
        "TIME WITH TIME ZONE '01:00:00+12:00' - TIME WITH TIME ZONE '23:00:00-12:00'",
        "INTERVAL '-22' HOUR",
    );
    has_no_value("DATE '2025-01-01' - TIME '01:00:00'");
    has_no_value("TIME '01:00:00' - TIMESTAMP '2025-01-01 01:00:00'");
    has_no_value("DATE '2025-01-01' - 1");
    is("DATE '2025-01-01' - NULL", "NULL");
}

#[test]
fn hours_and_fractions() {
    // A date takes the whole days of an interval, toward zero
    is(
        "DATE '2025-01-01' + INTERVAL '36' HOUR",
        "DATE '2025-01-02'",
    );
    is(
        "DATE '2025-01-02' - INTERVAL '36' HOUR",
        "DATE '2025-01-01'",
    );
    // A time of day wraps around midnight and keeps its time zone
    is("TIME '23:30:00' + INTERVAL '1' HOUR", "TIME '00:30:00'");
    is(
        "TIME WITH TIME ZONE '00:30:00-08:00' - INTERVAL '1' HOUR",
        "TIME WITH TIME ZONE '23:30:00-08:00'",
    );
    // As many digits as the operand with more
    is(
        "TIME '01:01:01.1' + INTERVAL '1.25' SECOND",
        "TIME '01:01:02.35'",
    );
    is(
        "CAST(TIMESTAMP '2025-01-01 00:00:00' + INTERVAL '0.5' SECOND AS STRING)",
        "CAST(TIMESTAMP '2025-01-01 00:00:00.5' AS STRING)",
    );
}

#[test]
fn values_of_rows() {
    let rows = "<<{'d': DATE '2025-01-31', 'i': INTERVAL '1' DAY}, {'d': DATE '2025-01-31', 'i': INTERVAL '1' MONTH}, {'d': 3, 'i': 1}>>";
    let want = eval("<<DATE '2025-02-01', MISSING, 4>>", false);
    assert_eq!(
        eval(&format!("SELECT VALUE t.d + t.i FROM {rows} AS t"), false),
        want
    );
}

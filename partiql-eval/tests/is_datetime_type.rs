//! `<expr> IS [NOT] DATE | TIME | TIMESTAMP`, typed datetime literals and `&`, from query text
//! to result, as the reference results have them.

use partiql_catalog::catalog::PartiqlCatalog;
use partiql_catalog::context::SystemContext;
use partiql_eval::env::basic::MapBindings;
use partiql_eval::eval::BasicContext;
use partiql_eval::plan::{EvaluationMode, EvaluatorPlanner};
use partiql_logical_planner::LogicalPlanner;
use partiql_value::{DateTime, Value};

/// The result of `query` in strict or permissive mode, or the errors of planning or evaluating
/// it.
fn eval(query: &str, strict: bool) -> Result<Value, String> {
    let mode = match strict {
        true => EvaluationMode::Strict,
        false => EvaluationMode::Permissive,
    };
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = partiql_parser::Parser::default()
        .parse(query)
        .expect("parse");
    let logical = LogicalPlanner::new(&catalog)
        .lower(&parsed)
        .map_err(|e| format!("{e:?}"))?;
    let plan = EvaluatorPlanner::new(mode, &catalog)
        .compile(&logical)
        .map_err(|e| format!("{e:?}"))?;
    let sys = SystemContext {
        now: DateTime::from_system_now_utc(),
    };
    let ctx = BasicContext::new(MapBindings::default(), sys);
    plan.execute(&ctx)
        .map(|e| e.result)
        .map_err(|e| format!("{e:?}"))
}

/// `query` gives `expected` in both modes.
#[track_caller]
fn both(query: &str, expected: Value) {
    for strict in [false, true] {
        assert_eq!(
            eval(query, strict),
            Ok(expected.clone()),
            "{query} (strict: {strict})"
        );
    }
}

#[test]
fn is_date() {
    both("DATE '2021-02-28' IS DATE", true.into());
    both("DATE '2021-02-28' IS NOT DATE", false.into());
    for query in [
        "TIME '12:30:45' IS DATE",
        "TIMESTAMP '2021-02-28 12:30:45' IS DATE",
        "TIMESTAMP WITH TIME ZONE '2021-02-28 12:30:45+05:00' IS DATE",
        "'2021-02-28' IS DATE",
        "20210228 IS DATE",
        "{'a': 1} IS DATE",
    ] {
        both(query, false.into());
    }
    both("[1, 2] IS NOT DATE", true.into());
}

// A TIME with a time zone is a TIME, and so is a literal with an offset and no WITH TIME ZONE.
#[test]
fn is_time() {
    for query in [
        "TIME '12:30:45' IS TIME",
        "TIME WITHOUT TIME ZONE '12:30:45' IS TIME",
        "TIME WITH TIME ZONE '12:30:45+05:00' IS TIME",
        "TIME '12:30:45+05:00' IS TIME",
        "TIME (3) '12:30:45.123' IS TIME",
        "TIME (3) WITH TIME ZONE '12:30:45.123+05:00' IS TIME WITHOUT TIME ZONE",
        "<<1, 2>> IS NOT TIME",
    ] {
        both(query, true.into());
    }
    for query in [
        "TIME WITH TIME ZONE '12:30:45+05:00' IS NOT TIME",
        "DATE '2021-02-28' IS TIME",
        "TIMESTAMP '2021-02-28 12:30:45' IS TIME",
        "'12:30:45' IS TIME",
        "12.5 IS TIME",
    ] {
        both(query, false.into());
    }
}

#[test]
fn is_timestamp() {
    for query in [
        "TIMESTAMP '2021-02-28 12:30:45' IS TIMESTAMP",
        "TIMESTAMP WITHOUT TIME ZONE '2021-02-28 12:30:45' IS TIMESTAMP",
        "TIMESTAMP WITH TIME ZONE '2021-02-28 12:30:45+05:00' IS TIMESTAMP",
        "TIMESTAMP '2021-02-28 12:30:45+05:00' IS TIMESTAMP",
        "TIMESTAMP (3) WITH TIME ZONE '2021-02-28 12:30:45.123+05:00' IS TIMESTAMP",
        "[1, 2] IS NOT TIMESTAMP",
    ] {
        both(query, true.into());
    }
    for query in [
        "TIMESTAMP '2021-02-28 12:30:45' IS NOT TIMESTAMP",
        "DATE '2021-02-28' IS TIMESTAMP",
        "TIME WITH TIME ZONE '12:30:45+05:00' IS TIMESTAMP",
        "'2021-02-28 12:30:45' IS TIMESTAMP",
        "false IS TIMESTAMP",
    ] {
        both(query, false.into());
    }
}

// NULL gives NULL for IS and IS NOT; MISSING gives MISSING for IS, and NULL for IS NOT, which is
// NOT (.. IS ..).
#[test]
fn unknown_operands() {
    for ty in ["DATE", "TIME", "TIMESTAMP"] {
        both(&format!("NULL IS {ty}"), Value::Null);
        both(&format!("NULL IS NOT {ty}"), Value::Null);
        both(&format!("MISSING IS {ty}"), Value::Missing);
        both(&format!("MISSING IS NOT {ty}"), Value::Null);
        let permissive = |q: &str| eval(q, false);
        assert_eq!(
            permissive(&format!("{{'a': 1}}.b IS {ty}")),
            Ok(Value::Missing)
        );
        assert_eq!(
            permissive(&format!("{{'a': 1}}.b IS NOT {ty}")),
            Ok(Value::Null)
        );
    }
}

#[test]
fn literal_with_an_offset_has_a_time_zone() {
    both(
        "TIME '12:30:45+05:00'",
        Value::DateTime(Box::new(DateTime::from_hms_nano_tz(
            12,
            30,
            45,
            0,
            Some(5),
            Some(0),
        ))),
    );
    both(
        "TIME '12:30:45+05:00' = TIME WITH TIME ZONE '12:30:45+05:00'",
        true.into(),
    );
}

#[test]
fn bitwise_and() {
    both("5 & 3", 1.into());
    // An Ion operand is the value it decodes to.
    both("`5` & 3", 1.into());
    both("-1 & 12", 12.into());
    // An unknown operand makes the result unknown, MISSING over NULL; the same cases as the
    // partiql-vm test.
    for (query, expected) in [
        ("NULL & 3", Value::Null),
        ("3 & NULL", Value::Null),
        ("MISSING & 3", Value::Missing),
        ("3 & MISSING", Value::Missing),
        ("NULL & MISSING", Value::Missing),
    ] {
        both(query, expected);
    }
    assert_eq!(eval("'a' & 3", false), Ok(Value::Missing));
    let err = eval("'a' & 3", true).expect_err("'a' & 3");
    assert!(err.contains("expected `("), "{err}");
    // A value that is no number beside NULL or MISSING is a type mismatch too: MISSING, or in
    // strict mode an error.
    for query in ["NULL & 'a'", "MISSING & 'a'", "'a' & NULL"] {
        assert_eq!(eval(query, false), Ok(Value::Missing), "{query}");
        let err = eval(query, true).expect_err(query);
        assert!(err.contains("expected `("), "{query}: {err}");
    }
    // The coercion of other numbers to BIGINT is not implemented: an error, which permissive
    // mode drops, as it drops every evaluation error, giving MISSING.
    for query in [
        "1.5 & 3",
        "3 & 2e0",
        "99999999999999999999 & 1",
        "`1.5` & 3",
    ] {
        let err = eval(query, true).expect_err(query);
        assert!(err.contains("NotYetImplemented"), "{query}: {err}");
        assert_eq!(eval(query, false), Ok(Value::Missing), "{query}");
    }
}

// An Ion value is tested as the value it decodes to.
#[test]
fn ion_operand() {
    both("`2021-02-28T12:30:45Z` IS TIMESTAMP", true.into());
    both("`2021-02-28T12:30:45Z` IS NOT TIMESTAMP", false.into());
    both("`2021-02-28T12:30:45Z` IS DATE", false.into());
    both("`null` IS TIME", Value::Null);
    // A struct, list or several values is no datetime.
    both("`{a: 2021-02-28T}` IS TIMESTAMP", false.into());
    both("`[2021-02-28T]` IS NOT TIMESTAMP", true.into());
    both("`1 2` IS DATE", false.into());
}

// A literal keeps nine digits of its fraction, a written precision or not (it is checked, not
// applied), and digits past the ninth are cut, never rounded up.
#[test]
fn literal_fraction() {
    both(
        "TIME '12:30:45.1234567' = TIME '12:30:45.1234568'",
        false.into(),
    );
    for query in [
        "TIME '12:30:45.1234567895' = TIME '12:30:45.123456789'",
        "TIME (9) '12:30:45.1234567895' = TIME '12:30:45.123456789'",
        "TIME (9) '00:00:00.9999999995' = TIME '00:00:00.999999999'",
    ] {
        both(query, true.into());
    }
}

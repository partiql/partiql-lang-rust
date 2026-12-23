//! `AND`, `OR` and `NOT` on both engines. They follow SQL's three-valued logic, with NULL and
//! MISSING both unknown (the PartiQL specification's section on `WHERE`), in both modes.

use partiql_catalog::catalog::PartiqlCatalog;
use partiql_eval::env::basic::MapBindings;
use partiql_eval::eval::DEFAULT_MAX_GRAPH_BINDINGS;
use partiql_eval::plan::EvaluationMode;
use partiql_value::{list, tuple, List, Value};

mod common;
mod vm_runner;

/// `l`, `r`, `l AND r`, `l OR r`: every pair of a boolean, NULL and MISSING.
const TABLE: [[&str; 4]; 16] = [
    ["TRUE", "TRUE", "TRUE", "TRUE"],
    ["TRUE", "FALSE", "FALSE", "TRUE"],
    ["TRUE", "NULL", "NULL", "TRUE"],
    ["TRUE", "MISSING", "NULL", "TRUE"],
    ["FALSE", "TRUE", "FALSE", "TRUE"],
    ["FALSE", "FALSE", "FALSE", "FALSE"],
    ["FALSE", "NULL", "FALSE", "NULL"],
    ["FALSE", "MISSING", "FALSE", "NULL"],
    ["NULL", "TRUE", "NULL", "TRUE"],
    ["NULL", "FALSE", "FALSE", "NULL"],
    ["NULL", "NULL", "NULL", "NULL"],
    ["NULL", "MISSING", "NULL", "NULL"],
    ["MISSING", "TRUE", "NULL", "TRUE"],
    ["MISSING", "FALSE", "FALSE", "NULL"],
    ["MISSING", "NULL", "NULL", "NULL"],
    ["MISSING", "MISSING", "NULL", "NULL"],
];

fn value(literal: &str) -> Value {
    match literal {
        "TRUE" => Value::Boolean(true),
        "FALSE" => Value::Boolean(false),
        "NULL" => Value::Null,
        "MISSING" => Value::Missing,
        other => panic!("not an operand: {other}"),
    }
}

/// The result of `query` on each engine, partiql-eval's first, with the rows of `g` bound to
/// `g`. An error is `None`.
fn run(query: &str, g: &Value, strict: bool) -> [(&'static str, Option<Value>); 2] {
    let mode = match strict {
        true => EvaluationMode::Strict,
        false => EvaluationMode::Permissive,
    };
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = common::parse(query).expect("parse");
    let logical = common::lower(&catalog, &parsed).expect("lower");
    let plan = common::compile(mode, &catalog, logical).expect("plan");
    let bindings = MapBindings::from(tuple![("g", g.clone())]);
    let eval = common::evaluate(plan, bindings).ok().map(|e| e.result);
    let vm = vm_runner::run_vm(g, strict, DEFAULT_MAX_GRAPH_BINDINGS, query);
    [("partiql-eval", eval), ("partiql-vm", vm.result.ok())]
}

/// Records every way `expr`, with `x` one of its operands, does not give `expected`.
fn check(expr: &str, x: &str, expected: &str, wrong: &mut Vec<String>) {
    // Once with literals, and once with `x` read from a row
    let literal = expr.replace('x', x);
    let of_row = format!("SELECT VALUE ({expr}) FROM g AS x");
    let rows = Value::from(list![value(x)]);
    let row_expected = Value::from(list![value(expected)]);
    for strict in [false, true] {
        for (query, expected) in [(&literal, &value(expected)), (&of_row, &row_expected)] {
            for (engine, result) in run(query, &rows, strict) {
                let result = match result {
                    Some(Value::Bag(b)) => Some(Value::from(List::from(*b))),
                    other => other,
                };
                if result.as_ref() != Some(expected) {
                    wrong.push(format!(
                        "{engine}, strict {strict}: `{query}` with x = {x} gives {result:?}, not {expected:?}"
                    ));
                }
            }
        }
    }
}

#[test]
fn and_or_not_over_true_false_null_and_missing() {
    let mut wrong = vec![];
    for [l, r, and, or] in TABLE {
        for (op, expected) in [("AND", and), ("OR", or)] {
            check(&format!("x {op} {r}"), l, expected, &mut wrong);
            check(&format!("{l} {op} x"), r, expected, &mut wrong);
        }
    }
    for (operand, expected) in [
        ("TRUE", "FALSE"),
        ("FALSE", "TRUE"),
        ("NULL", "NULL"),
        ("MISSING", "NULL"),
    ] {
        check("NOT x", operand, expected, &mut wrong);
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// `query` gives `expected` on both engines, an error when `None`.
#[track_caller]
fn both(query: &str, strict: bool, expected: Option<Value>) {
    for (engine, result) in run(query, &Value::from(list![1]), strict) {
        assert_eq!(result, expected, "{engine}, strict {strict}: `{query}`");
    }
}

/// Fails in strict mode, and is MISSING in permissive mode.
const FAILS: &str = "CAST('a' AS INT) = 1";

#[test]
fn an_operand_that_decides_the_result_skips_the_one_after_it() {
    let (yes, no) = (Value::Boolean(true), Value::Boolean(false));
    for (expr, expected) in [
        (format!("FALSE AND {FAILS}"), &no),
        (format!("TRUE OR {FAILS}"), &yes),
        (format!("(FALSE AND {FAILS}) OR TRUE"), &yes),
        (format!("TRUE AND (TRUE OR {FAILS})"), &yes),
        (format!("FALSE AND ({FAILS} OR {FAILS})"), &no),
        (format!("NOT (FALSE AND {FAILS})"), &yes),
        (format!("FALSE AND {FAILS} AND {FAILS}"), &no),
    ] {
        for strict in [false, true] {
            both(&expr, strict, Some(expected.clone()));
        }
    }
    // The guard of a WHERE: only the row that passes it is cast
    let query = "SELECT VALUE t.b FROM <<{'a': 1, 'b': 'x'}, {'a': 2, 'b': '7'}>> AS t \
                 WHERE t.a = 2 AND CAST(t.b AS INT) = 7";
    both(query, true, Some(partiql_value::bag!["7"].into()));
}

#[test]
fn an_operand_that_does_not_decide_the_result_does_not_hide_an_error() {
    for l in ["TRUE", "NULL", "MISSING"] {
        both(&format!("{l} AND {FAILS}"), true, None);
    }
    for l in ["FALSE", "NULL", "MISSING"] {
        both(&format!("{l} OR {FAILS}"), true, None);
    }
    both(&format!("{FAILS} AND FALSE"), true, None);
    both(&format!("{FAILS} OR TRUE"), true, None);
    // BETWEEN compares with both bounds, whatever the first comparison gives
    both("1 BETWEEN 5 AND 'a'", true, None);
}

#[test]
fn an_unknown_next_to_a_value_that_is_no_boolean_is_missing() {
    for op in ["AND", "OR"] {
        for unknown in ["NULL", "MISSING"] {
            both(&format!("{unknown} {op} 1"), false, Some(Value::Missing));
            both(&format!("1 {op} {unknown}"), false, Some(Value::Missing));
        }
    }
    both("NOT 1", false, Some(Value::Missing));
}

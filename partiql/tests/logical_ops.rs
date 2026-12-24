//! `AND`, `OR` and `NOT` on both engines. They follow SQL's three-valued logic, with NULL and
//! MISSING both unknown (the PartiQL specification's section on `WHERE`), in both modes. An operand
//! that is present and no boolean is a type mismatch (the specification's section on functions):
//! MISSING in permissive mode, an error in strict mode.

use partiql_catalog::catalog::PartiqlCatalog;
use partiql_eval::env::basic::MapBindings;
use partiql_eval::eval::DEFAULT_MAX_GRAPH_BINDINGS;
use partiql_eval::plan::EvaluationMode;
use partiql_value::{list, tuple, Value};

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

/// An operand that is no boolean, NULL or MISSING.
const NOT_BOOLEAN: [&str; 4] = ["1", "'a'", "{}", "`1`"];

/// The bag of one row that a query of one row gives, or the value of a query without rows.
fn only(result: Option<Value>) -> Option<Value> {
    match result {
        Some(Value::Bag(b)) if b.len() == 1 => b.iter().next().cloned(),
        other => other,
    }
}

/// Records every way `query` does not give `expected`, an error when `None`.
fn check(query: &str, strict: bool, expected: Option<&Value>, wrong: &mut Vec<String>) {
    for (engine, result) in run(query, &Value::from(list![1]), strict) {
        let result = only(result);
        if result.as_ref() != expected {
            wrong.push(format!(
                "{engine}, strict {strict}: `{query}` gives {result:?}, not {expected:?}"
            ));
        }
    }
}

/// The result of `l AND r` or `l OR r`, or `None` for an error.
fn expected(op: &str, l: &str, r: &str, strict: bool) -> Option<Value> {
    // An Ion boolean is a boolean
    let (l, r) = (l.trim_matches('`'), r.trim_matches('`'));
    let bare = |v: &str| NOT_BOOLEAN.iter().any(|n| n.trim_matches('`') == v);
    if bare(l) || bare(r) {
        return (!strict).then_some(Value::Missing);
    }
    let row = TABLE
        .iter()
        .find(|row| l.eq_ignore_ascii_case(row[0]) && r.eq_ignore_ascii_case(row[1]))
        .expect("a pair of the table");
    Some(value(if op == "AND" { row[2] } else { row[3] }))
}

#[test]
fn and_or_not_over_every_kind_of_operand() {
    let mut operands = vec!["TRUE", "FALSE", "NULL", "MISSING", "`true`", "`false`"];
    operands.extend(NOT_BOOLEAN);
    let mut wrong = vec![];
    for strict in [false, true] {
        for op in ["AND", "OR"] {
            for l in &operands {
                for r in &operands {
                    // Both literals, then a column on either side, then two columns
                    let expected = expected(op, l, r, strict);
                    for query in [
                        format!("{l} {op} {r}"),
                        format!("SELECT VALUE (x {op} {r}) FROM <<{l}>> AS x"),
                        format!("SELECT VALUE ({l} {op} y) FROM <<{r}>> AS y"),
                        format!("SELECT VALUE (x {op} y) FROM <<{l}>> AS x, <<{r}>> AS y"),
                    ] {
                        check(&query, strict, expected.as_ref(), &mut wrong);
                    }
                }
            }
        }
        for x in &operands {
            let expected = match x.trim_matches('`').to_uppercase().as_str() {
                "TRUE" => Some(value("FALSE")),
                "FALSE" => Some(value("TRUE")),
                "NULL" | "MISSING" => Some(Value::Null),
                _ => (!strict).then_some(Value::Missing),
            };
            for query in [
                format!("NOT {x}"),
                format!("SELECT VALUE (NOT x) FROM <<{x}>> AS x"),
            ] {
                check(&query, strict, expected.as_ref(), &mut wrong);
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The operands above are literals. These come from a table, some of them absent.
#[test]
fn and_or_not_of_the_rows_of_a_table() {
    let g = Value::from(list![true, false, Value::Null, Value::Missing, 1, "a"]);
    let (yes, no, null, missing) = (
        Value::Boolean(true),
        Value::Boolean(false),
        Value::Null,
        Value::Missing,
    );
    for (expr, rows) in [
        ("x AND FALSE", [&no, &no, &no, &no, &missing, &missing]),
        ("FALSE AND x", [&no, &no, &no, &no, &missing, &missing]),
        ("x OR TRUE", [&yes, &yes, &yes, &yes, &missing, &missing]),
        ("TRUE OR x", [&yes, &yes, &yes, &yes, &missing, &missing]),
        ("NOT x", [&no, &yes, &null, &null, &missing, &missing]),
    ] {
        let query = format!("SELECT VALUE ({expr}) FROM g AS x");
        let rows: partiql_value::Bag = rows.into_iter().cloned().collect::<Vec<_>>().into();
        for (engine, result) in run(&query, &g, false) {
            assert_eq!(result, Some(rows.clone().into()), "{engine}: `{query}`");
        }
    }
    for (query, g) in [
        ("SELECT VALUE (x AND FALSE) FROM g AS x", list![true, 1]),
        ("SELECT VALUE (FALSE AND x) FROM g AS x", list![true, 1]),
        ("SELECT VALUE (NOT x) FROM g AS x", list![true, 1]),
        ("SELECT VALUE x FROM g AS x WHERE x OR TRUE", list![true, 1]),
    ] {
        for (engine, result) in run(query, &Value::from(g), true) {
            assert_eq!(result, None, "{engine}: `{query}`");
        }
    }
}

/// WHERE keeps a row only for TRUE, so a mismatch drops the row in permissive mode.
#[test]
fn where_drops_a_row_whose_condition_is_no_boolean() {
    for condition in ["TRUE OR 1", "1 OR TRUE", "NOT 1"] {
        let query = format!("SELECT VALUE x FROM g AS x WHERE {condition}");
        both(&query, false, Some(partiql_value::bag![].into()));
        both(&query, true, None);
    }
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
fn only_an_operand_that_can_be_no_boolean_is_evaluated_after_the_result_is_decided() {
    let (no, missing) = (Value::Boolean(false), Value::Missing);
    // `b` is 1. What can only be a boolean or unknown is skipped, though it holds a mismatch
    for right in [
        "NOT t.b",
        "(t.b AND TRUE)",
        "(t.b OR TRUE)",
        "t.b = 'a'",
        "t.b < 'a'",
        "t.b IN [t.b]",
        "t.b IS NULL",
        "t.b LIKE 'a'",
        "t.b BETWEEN 'a' AND 'b'",
        "CAST(t.b AS BOOL)",
        "EXISTS(SELECT VALUE t.b FROM <<1>> AS q)",
    ] {
        let query = format!("SELECT VALUE (FALSE AND {right}) FROM <<{{'b': 1}}>> AS t");
        for strict in [false, true] {
            both(&query, strict, Some(partiql_value::bag![no.clone()].into()));
        }
    }
    // Anything else is evaluated, and here is a mismatch
    for right in [
        "t.b",
        "t.b + 1",
        "-t.b",
        "'a' || 'b'",
        "CAST(t.b AS STRING)",
        "[t.b]",
        "{'b': t.b}",
        "COALESCE(t.b, TRUE)",
        "(SELECT u.b FROM <<{'b': 1}>> AS u)",
    ] {
        let query = format!("SELECT VALUE (FALSE AND {right}) FROM <<{{'b': 1}}>> AS t");
        both(
            &query,
            false,
            Some(partiql_value::bag![missing.clone()].into()),
        );
        both(&query, true, None);
    }
    // Strict mode reads an absent field even so, which is an error
    let query = "SELECT VALUE (FALSE AND t.c) FROM <<{'b': 1}>> AS t";
    both(query, false, Some(partiql_value::bag![no].into()));
    both(query, true, None);
}

/// Values, and whether each is positive: true, false or, of NULL and MISSING, unknown.
const SIGNS: [(&str, Option<bool>); 4] = [
    ("5", Some(true)),
    ("-5", Some(false)),
    ("NULL", None),
    ("MISSING", None),
];

/// Whether a query keeps its one row, on both engines. An error is `None`.
#[track_caller]
fn keeps(query: &str, strict: bool, expected: Option<bool>) {
    let rows = |kept: bool| match kept {
        true => partiql_value::bag![1],
        false => partiql_value::bag![],
    };
    both(query, strict, expected.map(|kept| rows(kept).into()));
}

#[test]
fn a_filter_of_comparisons_keeps_a_row_only_when_all_are_true() {
    for strict in [false, true] {
        for (x, first) in SIGNS {
            keeps(
                &format!("SELECT VALUE 1 FROM <<{x}>> AS x WHERE x >= 0"),
                strict,
                Some(first == Some(true)),
            );
            for (y, second) in SIGNS {
                let from = format!("FROM <<{x}>> AS x, <<{y}>> AS y");
                let kept = first == Some(true) && second == Some(true);
                for filter in [
                    "x >= 0 AND y >= 0",
                    "0 <= x AND 0 <= y",
                    "x = 5 AND y <> -5",
                ] {
                    let query = format!("SELECT VALUE 1 {from} WHERE {filter}");
                    keeps(&query, strict, Some(kept));
                }
                for (z, third) in SIGNS {
                    let query = format!(
                        "SELECT VALUE 1 {from}, <<{z}>> AS z WHERE x >= 0 AND y >= 0 AND z >= 0"
                    );
                    keeps(&query, strict, Some(kept && third == Some(true)));
                }
            }
        }
    }
}

#[test]
fn a_filter_of_comparisons_reads_the_next_one_unless_one_is_false() {
    for fails in [FAILS, "CAST('a' AS INT) >= 1", "1 < 'a'"] {
        for (x, first) in SIGNS {
            let skipped = first == Some(false);
            let query = format!("SELECT VALUE 1 FROM <<{x}>> AS x WHERE x >= 0 AND {fails}");
            keeps(&query, false, Some(false));
            keeps(&query, true, skipped.then_some(false));
            for (y, second) in SIGNS {
                let skipped = skipped || second == Some(false);
                let query = format!(
                    "SELECT VALUE 1 FROM <<{x}>> AS x, <<{y}>> AS y \
                     WHERE x >= 0 AND y >= 0 AND {fails}"
                );
                keeps(&query, false, Some(false));
                keeps(&query, true, skipped.then_some(false));
            }
        }
        let query = format!("SELECT VALUE 1 FROM <<5>> AS x WHERE {fails} AND x < 0");
        keeps(&query, false, Some(false));
        keeps(&query, true, None);
    }
}

#[test]
fn a_join_condition_of_comparisons_matches_only_when_all_are_true() {
    for strict in [false, true] {
        for (x, first) in SIGNS {
            for (y, second) in SIGNS {
                let from = format!("FROM <<{x}>> AS x");
                let on = format!("JOIN <<{y}>> AS y ON x >= 0 AND y >= 0");
                let matched = first == Some(true) && second == Some(true);
                keeps(
                    &format!("SELECT VALUE 1 {from} {on}"),
                    strict,
                    Some(matched),
                );
                // The left row is kept either way: padded with NULL when nothing matches
                let query = format!("SELECT VALUE y = 5 {from} LEFT {on}");
                let row = if matched {
                    Value::Boolean(true)
                } else {
                    Value::Null
                };
                both(&query, strict, Some(partiql_value::bag![row].into()));
            }
            // An error in the second comparison is raised unless the first is false
            let skipped = first == Some(false);
            let query = format!(
                "SELECT VALUE y FROM <<{x}>> AS x LEFT JOIN <<1>> AS y ON x >= 0 AND {FAILS}"
            );
            let padded = || Some(partiql_value::bag![Value::Null].into());
            both(&query, false, padded());
            both(&query, true, if skipped { padded() } else { None });
        }
    }
}

#[test]
fn a_subquery_in_a_filter_of_comparisons_runs_only_when_its_comparison_is_read() {
    let fails = "(SELECT CAST('a' AS INT) + x AS v FROM <<1>> AS u) = 1";
    let rows = "FROM <<-1, 2, 3>> AS x";
    for strict in [false, true] {
        for (filter, expected) in [
            // One subquery for each comparison, both of the row
            (
                "(SELECT u + x AS v FROM <<1>> AS u) >= 3 AND (SELECT u * x AS v FROM <<2>> AS u) < 6",
                partiql_value::bag![2],
            ),
            // The same subquery, not of the row, in two comparisons
            (
                "x >= (SELECT MAX(u) AS v FROM <<0, 2>> AS u) AND (SELECT MAX(u) AS v FROM <<0, 2>> AS u) = 2",
                partiql_value::bag![2, 3],
            ),
        ] {
            let query = format!("SELECT VALUE x {rows} WHERE {filter}");
            both(&query, strict, Some(expected.into()));
        }
        let query = format!("SELECT VALUE x FROM <<-1, -2>> AS x WHERE x >= 0 AND {fails}");
        both(&query, strict, Some(partiql_value::bag![].into()));
    }
    let query = format!("SELECT VALUE x {rows} WHERE x >= 0 AND {fails}");
    both(&query, false, Some(partiql_value::bag![].into()));
    both(&query, true, None);
}

#[test]
fn integers_compare_exactly_at_their_limits_and_with_decimals_and_doubles() {
    let decimal = |text: &str| Value::from(text.parse::<rust_decimal::Decimal>().expect("decimal"));
    let double = |f: f64| Value::Real(f.into());
    let two_to_63 = 9_223_372_036_854_775_808.0;
    // Smallest first, equal numbers together
    let ordered = [
        vec![decimal("-9223372036854775808.5")],
        vec![Value::Integer(i64::MIN), double(-two_to_63)],
        vec![Value::Integer(i64::MIN + 1)],
        vec![Value::Integer(-1)],
        vec![Value::Integer(0), decimal("0.0"), double(-0.0)],
        vec![decimal("0.5"), double(0.5)],
        vec![Value::Integer(1), decimal("1.0"), double(1.0)],
        vec![Value::Integer(i64::MAX - 1)],
        vec![Value::Integer(i64::MAX)],
        vec![decimal("9223372036854775807.5")],
        vec![double(two_to_63)],
    ];
    let numbers: Vec<_> = (0..)
        .zip(ordered)
        .flat_map(|(rank, equal)| equal.into_iter().map(move |n| (rank, n)))
        .collect();
    let rounds = |n: &Value| matches!(n, Value::Real(f) if f.abs() >= two_to_63);
    let mut wrong = vec![];
    for (i, a) in &numbers {
        for (j, b) in &numbers {
            let row = Value::from(list![tuple![("a", a.clone()), ("b", b.clone())]]);
            for (op, holds) in [
                ("<", i < j),
                ("<=", i <= j),
                (">", i > j),
                (">=", i >= j),
                ("=", i == j),
                ("<>", i != j),
            ] {
                let value = format!("SELECT VALUE t.a {op} t.b FROM g AS t");
                let filter = format!("SELECT VALUE TRUE FROM g AS t WHERE t.a {op} t.b");
                for (query, expected) in [
                    (value, partiql_value::bag![holds]),
                    (
                        filter,
                        std::iter::repeat_n(true, usize::from(holds)).collect(),
                    ),
                ] {
                    for (engine, result) in run(&query, &row, true) {
                        // partiql-eval rounds the integer to a double, so it takes 2^63 for its
                        // neighbours: see `partiql_value::util::coerce_int_to_real`
                        if engine == "partiql-eval" && (rounds(a) || rounds(b)) {
                            continue;
                        }
                        if result != Some(expected.clone().into()) {
                            wrong.push(format!("{engine}: {a:?} {op} {b:?} gives {result:?}"));
                        }
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

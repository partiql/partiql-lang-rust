//! `JSON_VALUE`, `JSON_QUERY` and `JSON_EXISTS` on the legacy engine, from query text to result. The cases port
//! PLK 1.9.0's `partiql-eval/src/test/kotlin/org/partiql/eval/internal/JsonQueryOperatorsTest.kt` and the
//! compile-time cases of `partiql-planner/src/test/kotlin/org/partiql/planner/internal/typer/functions/JsonQueryOperatorsTest.kt`.
//!
//! Not ported:
//! - `jsonValueIsCast`, the `RETURNING` cast against `CAST`, which `partiql-json/tests/cast_golden.rs` covers.
//! - The planner test's result types and hidden-function constants, which are PLK's plan shape. The result types
//!   are checked here by value.
//! - CLOB cases, since PLR has no CLOB, and `BIT` types, which PLR doesn't parse.

use partiql_ast_passes::error::AstTransformError;
use partiql_catalog::catalog::PartiqlCatalog;
use partiql_catalog::context::SystemContext;
use partiql_eval::env::basic::MapBindings;
use partiql_eval::error::{EvaluationError, PlanningError};
use partiql_eval::eval::BasicContext;
use partiql_eval::plan::{EvaluationMode, EvaluatorPlanner};
use partiql_logical::graph::{PathPatternMatch, ValueFilter};
use partiql_logical::{BindingsOp, ExprQuery, JsonExpr, LogicalPlan, ValueExpr};
use partiql_logical_planner::LogicalPlanner;
use partiql_value::{bag, tuple, DateTime, Value};

const PAYLOAD: &str = r#"{"id": 7, "customer": {"name": "Bob", "Tier": "gold"}, "items": [{"sku": "A1", "price": 10.5}, {"sku": "B2", "price": 4}], "note": null}"#;

/// The payload as a string literal.
fn p() -> String {
    format!("'{}'", PAYLOAD.replace('\'', "''"))
}

/// `t` holds no schema, so each value's type is only known at runtime.
fn globals() -> MapBindings<Value> {
    let ion = partiql_eval::test_value::TestValue::from("{id: 7}");
    let mut b = MapBindings::default();
    b.insert(
        "t",
        bag![
            tuple![("v", Value::from(PAYLOAD))],
            tuple![("v", Value::Integer(5))],
            tuple![("v", ion.value)],
        ]
        .into(),
    );
    b
}

/// The outcome of a query: its value, `compile <CODE>` for a lowering error, or `error <CODE>` for evaluation
/// errors.
fn eval_with(
    query: &str,
    strict: bool,
    bindings: MapBindings<Value>,
    steps: Option<u64>,
) -> Result<Value, String> {
    let mode = if strict {
        EvaluationMode::Strict
    } else {
        EvaluationMode::Permissive
    };
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = partiql_parser::Parser::default()
        .parse(query)
        .map_err(|e| format!("parse {e:?}"))?;
    let logical = LogicalPlanner::new(&catalog).lower(&parsed).map_err(|e| {
        let codes: Vec<String> = e
            .errors
            .iter()
            .map(|e| match e {
                AstTransformError::Json { code, .. } => code.name().to_string(),
                AstTransformError::JsonTypeUnexpected { .. } => "TYPE_UNEXPECTED".to_string(),
                other => format!("{other:?}"),
            })
            .collect();
        format!("compile {}", codes.join(","))
    })?;
    let plan = EvaluatorPlanner::new(mode, &catalog)
        .compile(&logical)
        .unwrap_or_else(|e| panic!("{query}: {e:?}"));
    let sys = SystemContext {
        now: DateTime::from_system_now_utc(),
    };
    let mut ctx = BasicContext::new(bindings, sys);
    if let Some(steps) = steps {
        ctx = ctx.with_max_json_steps(steps);
    }
    plan.execute(&ctx).map(|e| e.result).map_err(|e| {
        let codes: Vec<String> = e
            .errors
            .iter()
            .map(|e| match e {
                EvaluationError::Json(e) => match e.to_string() {
                    // The two refusals of a PASSING value have one code
                    text if text.contains("an SQL/JSON item can't hold") => {
                        format!("{} (datetime range)", e.code().name())
                    }
                    _ => e.code().name().to_string(),
                },
                other => format!("{other:?}"),
            })
            .collect();
        format!("error {}", codes.join(","))
    })
}

fn eval(query: &str, strict: bool) -> Result<Value, String> {
    eval_with(query, strict, globals(), None)
}

/// A value as text with its type, as PLK's test `show`s it, so two results are equal only if both match.
fn show(r: Result<Value, String>) -> String {
    match r {
        Err(e) => e,
        Ok(Value::Missing) => "MISSING".into(),
        Ok(Value::Null) => "NULL".into(),
        Ok(Value::String(s)) => *s,
        Ok(Value::Integer(i)) => format!("INTEGER:{i}"),
        Ok(Value::Boolean(b)) => format!("BOOL:{b}"),
        Ok(Value::Json(j)) => format!(
            "JSON:{}",
            partiql_json::write(j.view(), usize::MAX)
                .expect("JSON text")
                .expect("no limit")
        ),
        Ok(v) => format!("{v:?}"),
    }
}

#[track_caller]
fn both(query: &str, expected: &str) {
    for strict in [false, true] {
        assert_eq!(
            show(eval(query, strict)),
            expected,
            "{query} (strict: {strict})"
        );
    }
}

#[test]
fn the_rfc_examples() {
    let p = p();
    for (query, expected) in [
        (format!("JSON_VALUE({p}, 'lax $.customer.name')"), "Bob"),
        (format!("JSON_VALUE(JSON({p}), 'lax $.id')"), "7"),
        (
            format!("JSON_VALUE({p}, 'lax $.id' RETURNING INT)"),
            "INTEGER:7",
        ),
        (
            format!("JSON_VALUE({p}, 'lax $.age' RETURNING INT DEFAULT 0 ON EMPTY)"),
            "INTEGER:0",
        ),
        (
            format!("JSON_QUERY({p}, 'lax $.customer')"),
            r#"{"name":"Bob","Tier":"gold"}"#,
        ),
        (
            format!("JSON_QUERY({p}, 'lax $.id' WITH CONDITIONAL ARRAY WRAPPER)"),
            "[7]",
        ),
        (
            format!("JSON_QUERY(JSON({p}), 'lax $.customer.name' RETURNING STRING OMIT QUOTES)"),
            "Bob",
        ),
        (
            format!("JSON_VALUE(JSON({p}), 'lax $.items[$i].sku' PASSING 1 AS i)"),
            "B2",
        ),
        (format!("JSON_EXISTS({p}, 'lax $.note')"), "BOOL:true"),
        (format!("JSON_EXISTS({p}, 'strict $.age')"), "BOOL:false"),
        // .string() inside a path writes SQL's text; RETURNING STRING writes CAST's.
        (
            "JSON_VALUE('[1e3]', 'lax $[0].string()')".to_string(),
            "1.0E3",
        ),
        ("JSON_VALUE('[1e3]', 'lax $[0]')".to_string(), "1000.0"),
    ] {
        both(&query, expected);
    }
}

#[test]
fn json_query_of_a_json_input_is_a_value_of_type_json() {
    let p = p();
    both(
        &format!("JSON_QUERY(JSON({p}), 'lax $.customer')"),
        r#"JSON:{"name":"Bob","Tier":"gold"}"#,
    );
}

#[test]
fn errors_go_to_on_error_in_both_modes() {
    let p = p();
    for query in [
        "JSON_VALUE('abc', 'lax $.a')".to_string(),
        format!("JSON_VALUE({p}, 'lax $.customer')"),
        format!("JSON_VALUE({p}, 'lax $.items[*].sku')"),
        r#"JSON_VALUE('{"n": 3000000000}', 'lax $.n' RETURNING INT)"#.to_string(),
        // A number too large for DOUBLE PRECISION is invalid text.
        r#"JSON_VALUE('{"n": 1e400}', 'lax $.n')"#.to_string(),
        "JSON_VALUE('{}', 'lax $j' PASSING '[1e400]' FORMAT JSON AS j)".to_string(),
        // PartiQL's CAST has no string to DATE.
        r#"JSON_VALUE('{"d": "2024-01-31"}', 'lax $.d' RETURNING DATE)"#.to_string(),
        format!("JSON_QUERY({p}, 'lax $.items[*].price')"),
        // The text doesn't fit.
        format!("JSON_QUERY({p}, 'lax $.customer' RETURNING VARCHAR(5))"),
    ] {
        both(&query, "NULL");
    }
}

#[test]
fn null_and_missing() {
    for query in [
        "JSON_VALUE(NULL, 'lax $.a')",
        "JSON_VALUE(CAST(NULL AS STRING), 'lax $.a' RETURNING INT)",
        "JSON_QUERY(NULL, 'lax $.a')",
        "JSON_EXISTS(NULL, 'lax $.a')",
        // SQL NULL is SQL/JSON null, which is SQL NULL.
        "JSON_VALUE('{}', 'lax $x' PASSING NULL AS x)",
        "JSON_VALUE('{}', 'lax $.a' DEFAULT NULL ON EMPTY)",
        r#"JSON_VALUE('{"a": null}', 'lax $.a' RETURNING INT)"#,
    ] {
        both(query, "NULL");
    }
    for query in [
        "JSON_VALUE(MISSING, 'lax $.a')",
        "JSON_QUERY(MISSING, 'lax $.a')",
        "JSON_EXISTS(MISSING, 'lax $.a')",
    ] {
        both(query, "MISSING");
    }
    // SQL NULL with FORMAT JSON is the empty sequence.
    both(
        "JSON_EXISTS('{}', 'lax $x' PASSING NULL FORMAT JSON AS x)",
        "BOOL:false",
    );
    // The RFC doesn't say yet what PASSING MISSING gives.
    both(
        "JSON_VALUE('{}', 'lax $x' PASSING MISSING AS x)",
        "error FEATURE_NOT_SUPPORTED",
    );
}

#[test]
fn an_input_of_another_type_at_runtime_is_missing_in_permissive_mode() {
    // An INTEGER and an Ion struct.
    let query = "SELECT VALUE JSON_VALUE(x.v, 'lax $.id') FROM t AS x";
    let Ok(Value::Bag(rows)) = eval(query, false) else {
        panic!("{query}");
    };
    let rows: Vec<String> = rows.iter().map(|v| show(Ok(v.clone()))).collect();
    assert_eq!(rows, ["7", "MISSING", "MISSING"]);
    assert_eq!(show(eval(query, true)), "error TYPE_UNEXPECTED");
    assert_eq!(
        show(eval("JSON_VALUE(`{id: 7}`, 'lax $.id')", false)),
        "MISSING"
    );
    // An Ion string is a string: the text `abc` is invalid, which ON ERROR handles.
    both("JSON_VALUE(`\"abc\"`, 'lax $')", "NULL");
}

#[test]
fn a_default_is_cast_when_the_query_compiles() {
    let p = p();
    both(
        &format!("JSON_VALUE({p}, 'lax $.age' RETURNING INT DEFAULT -1 ON EMPTY)"),
        "INTEGER:-1",
    );
    both(
        &format!("JSON_VALUE({p}, 'lax $.age' RETURNING INT DEFAULT TRUE ON EMPTY)"),
        "INTEGER:1",
    );
    both(
        &format!("JSON_VALUE({p}, 'lax $.customer' DEFAULT DATE '2024-01-31' ON ERROR)"),
        "2024-01-31",
    );
    // A CHAR(n) default is padded.
    both(
        &format!("JSON_VALUE({p}, 'lax $.age' RETURNING CHAR(4) DEFAULT 'ab' ON EMPTY)"),
        "ab  ",
    );
    // A literal that can't be cast fails on every row that uses it, so it is a compile error, even when no row
    // does.
    both(
        &format!("JSON_VALUE({p}, 'lax $.id' RETURNING INT DEFAULT 'x' ON EMPTY)"),
        "compile INVALID_CHAR_VALUE_FOR_CAST",
    );
}

// The planner test's compile errors.
#[test]
fn compile_errors() {
    for (query, code) in [
        // An input of another known type.
        ("JSON_VALUE(1, 'lax $')", "TYPE_UNEXPECTED"),
        ("JSON_QUERY(DATE '2024-01-01', 'lax $')", "TYPE_UNEXPECTED"),
        ("JSON_EXISTS(true, 'lax $')", "TYPE_UNEXPECTED"),
        // A bad path.
        ("JSON_VALUE('{}', 'lax $.')", "INVALID_JSON_PATH"),
        ("JSON_VALUE('{}', 'lax $x')", "INVALID_JSON_PATH"),
        (
            "JSON_VALUE('{}', 'lax $FOO' PASSING 1 AS foo)",
            "INVALID_JSON_PATH",
        ),
        (
            "SELECT JSON_EXISTS(t.x, 'lax $[') FROM <<>> AS t WHERE false",
            "INVALID_JSON_PATH",
        ),
        // A path that is not a literal.
        (
            r#"JSON_VALUE('{"a": 1}', 'lax ' || '$.a')"#,
            "INVALID_JSON_PATH",
        ),
        (
            "SELECT JSON_QUERY(t.doc, t.p) FROM <<>> AS t",
            "INVALID_JSON_PATH",
        ),
        (
            "json_exists('{}', CAST('lax $' AS STRING))",
            "INVALID_JSON_PATH",
        ),
        // Not supported yet.
        (
            "JSON_VALUE('{}', 'lax $' ERROR ON ERROR)",
            "FEATURE_NOT_SUPPORTED",
        ),
        (
            "JSON_VALUE('{}', 'lax $' ERROR ON EMPTY)",
            "FEATURE_NOT_SUPPORTED",
        ),
        (
            "JSON_QUERY('{}', 'lax $' ERROR ON EMPTY)",
            "FEATURE_NOT_SUPPORTED",
        ),
        (
            "JSON_EXISTS('{}', 'lax $' ERROR ON ERROR)",
            "FEATURE_NOT_SUPPORTED",
        ),
        (
            "JSON_VALUE('{}', 'lax $' DEFAULT 1 + 1 ON EMPTY)",
            "FEATURE_NOT_SUPPORTED",
        ),
        (
            "JSON_VALUE('{}', 'lax $' DEFAULT MISSING ON ERROR)",
            "FEATURE_NOT_SUPPORTED",
        ),
        (
            "JSON_QUERY('{}', 'lax $' RETURNING JSON)",
            "FEATURE_NOT_SUPPORTED",
        ),
        (
            "JSON_VALUE('{}', 'lax $' PASSING 1 AS a, 2 AS a)",
            "FEATURE_NOT_SUPPORTED",
        ),
        // A RETURNING type that is not allowed.
        ("JSON_VALUE('{}', 'lax $' RETURNING BAG)", "TYPE_UNEXPECTED"),
        ("JSON_QUERY('{}', 'lax $' RETURNING INT)", "TYPE_UNEXPECTED"),
        (
            "JSON_QUERY(JSON('{}'), 'lax $' OMIT QUOTES)",
            "TYPE_UNEXPECTED",
        ),
        // A DEFAULT that fails its cast.
        (
            "JSON_VALUE('{}', 'lax $' RETURNING INT DEFAULT 'x' ON EMPTY)",
            "INVALID_CHAR_VALUE_FOR_CAST",
        ),
        (
            "JSON_VALUE('{}', 'lax $' RETURNING BOOLEAN DEFAULT 'maybe' ON ERROR)",
            "INVALID_CHAR_VALUE_FOR_CAST",
        ),
        (
            "JSON_VALUE('{}', 'lax $' RETURNING TINYINT DEFAULT 300 ON EMPTY)",
            "NUMERIC_VALUE_OUT_OF_RANGE",
        ),
        (
            "JSON_VALUE('{}', 'lax $' RETURNING DATE DEFAULT '2024-01-01' ON EMPTY)",
            "UNDEFINED_CAST",
        ),
    ] {
        for strict in [false, true] {
            assert_eq!(
                show(eval(query, strict)),
                format!("compile {code}"),
                "{query} (strict: {strict})"
            );
        }
    }
}

// The planner test's queries that compile, run.
#[test]
fn queries_the_planner_accepts() {
    both("JSON_VALUE('{}', 'lax $FOO' PASSING 1 AS \"FOO\")", "1");
    both(
        "JSON_VALUE('{}', 'lax $.a' RETURNING INT DEFAULT -1 ON EMPTY)",
        "INTEGER:-1",
    );
    both("JSON_QUERY('{}', 'lax $' OMIT QUOTES)", "{}");
    both(
        "JSON_QUERY(JSON('{\"a\": \"x\"}'), 'lax $.a' RETURNING STRING OMIT QUOTES)",
        "x",
    );
    both(
        "JSON_EXISTS('{}', 'lax $.a ? (@ == $x)' PASSING 1 AS x)",
        "BOOL:false",
    );
    both("JSON_QUERY('{}', 'lax $.a')", "NULL");
    both(
        "JSON_VALUE(JSON('{\"a\": 1.5}'), 'lax $.a' RETURNING DECIMAL(5, 2))",
        "1.50",
    );
}

#[test]
fn json_query_of_an_input_whose_type_is_not_known_decides_per_row() {
    let mut b = MapBindings::default();
    b.insert(
        "jq",
        bag![
            Value::from(partiql_json::parse(r#"{"a": [1]}"#, false).expect("JSON")),
            Value::from(r#"{"a": [1]}"#),
        ]
        .into(),
    );
    let query = "SELECT VALUE JSON_QUERY(x, 'lax $.a') FROM jq AS x";
    let Ok(Value::Bag(rows)) = eval_with(query, false, b, None) else {
        panic!("{query}");
    };
    let rows: Vec<String> = rows.iter().map(|v| show(Ok(v.clone()))).collect();
    assert_eq!(rows, ["JSON:[1]", "[1]"]);
}

#[test]
fn omit_quotes_on_a_json_input_known_only_at_runtime_is_fatal() {
    let mut b = MapBindings::default();
    b.insert(
        "jq",
        bag![Value::from(
            partiql_json::parse("[1]", false).expect("JSON")
        )]
        .into(),
    );
    let query = "SELECT VALUE JSON_QUERY(x, 'lax $[0]' OMIT QUOTES) FROM jq AS x";
    for strict in [false, true] {
        assert_eq!(
            show(eval_with(query, strict, b.clone(), None)),
            "error FEATURE_NOT_SUPPORTED"
        );
    }
}

#[test]
fn the_work_budget_is_per_call_and_fatal_in_both_modes() {
    let query =
        "SELECT VALUE JSON_EXISTS(x, 'lax $[*] ? (@ > 0)') FROM <<'[1,2,3]', '[1,2,3]'>> AS x";
    for strict in [false, true] {
        // Each call gets the whole budget, so many rows don't add up.
        assert!(eval_with(query, strict, MapBindings::default(), Some(1_000)).is_ok());
        assert_eq!(
            show(eval_with(query, strict, MapBindings::default(), Some(2))),
            "error JSON_LIMIT_EXCEEDED",
            "strict: {strict}"
        );
    }
}

#[test]
fn a_fatal_error_is_reported_once() {
    let query =
        "SELECT VALUE JSON_VALUE('{}', 'lax $x' PASSING MISSING AS x) FROM <<1, 2, 3, 4>> AS r";
    for strict in [false, true] {
        assert_eq!(show(eval(query, strict)), "error FEATURE_NOT_SUPPORTED");
    }
}

// An SQL/JSON item keeps an offset in minutes, so one with seconds would lose them. Neither an SQL literal nor Ion can
// write such an offset, so only a host can bind one.
#[test]
fn a_passing_offset_with_seconds_is_not_supported() {
    let time = time::Time::from_hms(1, 2, 3).expect("a time");
    let date = time::Date::from_calendar_date(2024, time::Month::January, 27).expect("a date");
    for (seconds, expected) in [
        (3_600, "1"),
        (3_601, "error FEATURE_NOT_SUPPORTED (datetime range)"),
        (-1, "error FEATURE_NOT_SUPPORTED (datetime range)"),
    ] {
        let offset = time::UtcOffset::from_whole_seconds(seconds).expect("an offset");
        for value in [
            DateTime::TimeWithTz(time, offset),
            DateTime::TimestampWithTz(date.with_time(time).assume_offset(offset)),
        ] {
            for strict in [false, true] {
                let mut b = MapBindings::default();
                b.insert("d", Value::from(value.clone()));
                let query = "JSON_VALUE('1', 'lax $' PASSING d AS d)";
                assert_eq!(
                    show(eval_with(query, strict, b, None)),
                    expected,
                    "{value:?}"
                );
            }
        }
    }
}

#[test]
fn a_passing_argument_is_evaluated_on_a_null_input() {
    // PLK evaluates every argument before the operator runs, so a failing argument fails in strict mode.
    let query = "JSON_VALUE(NULL, 'lax $x' PASSING 'a' + 1 AS x)";
    let strict = show(eval(query, true));
    assert!(
        strict.starts_with("error ") && !strict.contains("compile"),
        "{strict}"
    );
    assert_ne!(strict, "error ", "the argument's own error is recorded");
    assert_eq!(show(eval(query, false)), "NULL");
}

// `FROM` over a value of type JSON that is not an array: one row in permissive mode, TYPE_UNEXPECTED in strict
// mode, as in PLK (`JsonFromTest.kt:121-142`). Iterating an array is not built yet.
#[test]
fn from_over_a_json_value_that_is_not_an_array() {
    let query = r#"SELECT VALUE JSON_VALUE(x, 'lax $.a') FROM JSON('{"a": 1}') AS x"#;
    let Ok(Value::Bag(rows)) = eval(query, false) else {
        panic!("{query}");
    };
    assert_eq!(
        rows.iter().map(|v| show(Ok(v.clone()))).collect::<Vec<_>>(),
        ["1"]
    );
    assert_eq!(show(eval(query, true)), "error TYPE_UNEXPECTED");
}

// `FROM` iterates an SQL/JSON array in both modes, one row per element of type JSON.
#[test]
fn from_over_a_json_array_is_one_row_per_element() {
    let query = "SELECT VALUE x FROM JSON('[1, 2]') AS x";
    for strict in [false, true] {
        let Ok(Value::Bag(rows)) = eval(query, strict) else {
            panic!("{query} (strict: {strict})");
        };
        let mut rows: Vec<String> = rows.iter().map(|v| show(Ok(v.clone()))).collect();
        rows.sort();
        assert_eq!(rows, ["JSON:1", "JSON:2"], "strict: {strict}");
    }
}

/// `query` lowered to a plan, with `edit` applied to its one expression.
fn edited_plan(query: &str, edit: impl Fn(&mut ValueExpr)) -> LogicalPlan<BindingsOp> {
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = partiql_parser::Parser::default()
        .parse(query)
        .expect("parse");
    let mut logical = LogicalPlanner::new(&catalog).lower(&parsed).expect("lower");
    let ids: Vec<_> = logical.operators_by_id().map(|(id, _)| id).collect();
    let mut changed = false;
    for id in ids {
        if let Some(BindingsOp::ExprQuery(ExprQuery { expr, .. })) = logical.operator_as_mut(id) {
            edit(expr);
            changed = true;
        }
    }
    assert!(changed, "{query} is one expression");
    logical
}

// A plan that doesn't come from the logical planner, such as a deserialized one, is checked again when it
// compiles: here the PASSING name no longer matches the path's variable. The plan is wrong and not this crate,
// so the error is not an `IllegalState`.
#[test]
fn an_invalid_plan_node_is_refused_when_it_compiles() {
    let query = "JSON_VALUE('{}', 'lax $x' PASSING 1 AS x)";
    let renamed = edited_plan(query, |expr| match expr {
        ValueExpr::Json(JsonExpr::Value(v)) => v.api.passing[0].name = "y".to_string(),
        other => panic!("{other:?}"),
    });
    let in_a_graph_where = edited_plan(
        "(g MATCH (n WHERE JSON_EXISTS('{}', 'lax $x' PASSING 1 AS x)))",
        |expr| {
            let ValueExpr::GraphMatch(m) = expr else {
                panic!("{expr:?}");
            };
            let PathPatternMatch::Node(node) = &mut m.pattern else {
                panic!("{:?}", m.pattern);
            };
            match &mut node.spec.filter {
                ValueFilter::Filter(exprs) => match exprs.as_mut_slice() {
                    [ValueExpr::Json(JsonExpr::Exists(e))] => {
                        e.api.passing[0].name = "y".to_string();
                    }
                    other => panic!("{other:?}"),
                },
                other => panic!("{other:?}"),
            }
        },
    );
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    for plan in [renamed, in_a_graph_where] {
        for mode in [EvaluationMode::Permissive, EvaluationMode::Strict] {
            let Err(err) = EvaluatorPlanner::new(mode, &catalog).compile(&plan) else {
                panic!("an invalid plan is refused");
            };
            let [PlanningError::InvalidPlan(why)] = err.errors.as_slice() else {
                panic!("{err:?}");
            };
            assert!(why.contains("INVALID_JSON_PATH"), "{why}");
        }
    }
}

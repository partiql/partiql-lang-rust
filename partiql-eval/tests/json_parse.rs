//! `JSON(text [FORMAT JSON] [WITH | WITHOUT UNIQUE [KEYS]])` on the legacy engine, from query text to result. The
//! cases port PLK 1.9.0's `partiql-eval/src/test/kotlin/org/partiql/eval/internal/JsonParseTest.kt`, except the
//! CLOB cases, because PLR has no CLOB.

use partiql_catalog::catalog::PartiqlCatalog;
use partiql_catalog::context::SystemContext;
use partiql_eval::env::basic::MapBindings;
use partiql_eval::error::EvaluationError;
use partiql_eval::eval::BasicContext;
use partiql_eval::plan::{EvaluationMode, EvaluatorPlanner};
use partiql_logical_planner::LogicalPlanner;
use partiql_value::json::{JsonBuilder, JsonScalar};
use partiql_value::{DateTime, Value};

/// The result of `query` in strict or permissive mode, or the codes of its evaluation errors.
fn eval(query: &str, strict: bool) -> Result<Value, Vec<String>> {
    run(query, strict).map_err(|errors| {
        errors
            .iter()
            .map(|e| match e {
                EvaluationError::Json(e) => e.code().name().to_string(),
                other => format!("{other:?}"),
            })
            .collect()
    })
}

/// The result of `query` in strict or permissive mode, or its evaluation errors.
fn run(query: &str, strict: bool) -> Result<Value, Vec<EvaluationError>> {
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
        .unwrap_or_else(|e| panic!("{query}: {e:?}"));
    let plan = EvaluatorPlanner::new(mode, &catalog)
        .compile(&logical)
        .unwrap_or_else(|e| panic!("{query}: {e:?}"));
    let sys = SystemContext {
        now: DateTime::from_system_now_utc(),
    };
    let ctx = BasicContext::new(MapBindings::default(), sys);
    plan.execute(&ctx).map(|e| e.result).map_err(|e| e.errors)
}

/// `text` parsed as a value of type JSON.
fn json(text: &str, unique_keys: bool) -> Value {
    Value::from(partiql_json::parse(text, unique_keys).expect("JSON text"))
}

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

/// `query` is MISSING in permissive mode, and fails with `code` in strict mode.
#[track_caller]
fn missing_or(query: &str, code: &str) {
    assert_eq!(eval(query, false), Ok(Value::Missing), "{query}");
    assert_eq!(eval(query, true), Err(vec![code.to_string()]), "{query}");
}

/// `query` fails with `code` in both modes.
#[track_caller]
fn fails_in_both(query: &str, code: &str) {
    for strict in [false, true] {
        assert_eq!(
            eval(query, strict),
            Err(vec![code.to_string()]),
            "{query} (strict: {strict})"
        );
    }
}

#[test]
fn parses_an_object_in_both_modes() {
    let text = r#"{"id": 7, "tags": ["a", "b"], "note": null}"#;
    both(&format!("JSON('{text}')"), json(text, false));
    both(&format!("JSON('{text}' FORMAT JSON)"), json(text, false));
}

// The expected value is built without the parser under test. Equality counts repeated keys, and the members are
// checked too, as PLK's test does.
#[test]
fn keeps_repeated_keys_by_default() {
    let mut b = JsonBuilder::new();
    b.begin_object().expect("object");
    for v in [1, 2] {
        b.key("a").expect("key");
        b.int(v).expect("value");
    }
    b.end().expect("end");
    let expected = Value::from(b.finish().expect("finish"));
    let text = r#"{"a": 1, "a": 2}"#;
    for query in [
        format!("JSON('{text}')"),
        format!("JSON('{text}' WITHOUT UNIQUE KEYS)"),
    ] {
        both(&query, expected.clone());
        for strict in [false, true] {
            let Ok(Value::Json(item)) = eval(&query, strict) else {
                panic!("{query} must give a value of type JSON (strict: {strict})");
            };
            let members: Vec<_> = item.members().collect();
            let members: Vec<_> = members.iter().map(|(k, v)| (*k, v.scalar())).collect();
            assert_eq!(
                members,
                [
                    ("a", Some(JsonScalar::Int(1))),
                    ("a", Some(JsonScalar::Int(2)))
                ],
                "{query} (strict: {strict})"
            );
        }
    }
}

#[test]
fn invalid_text_is_missing_in_permissive_mode_and_an_error_in_strict_mode() {
    for query in ["JSON('abc')", "JSON('[1,]')", "JSON('1 2')", "JSON('')"] {
        missing_or(query, "INVALID_JSON_TEXT");
    }
}

#[test]
fn a_repeated_key_with_unique_keys_is_missing_in_permissive_mode_and_json_duplicate_key_in_strict_mode(
) {
    missing_or(
        r#"JSON('{"a": 1, "a": 2}' WITH UNIQUE KEYS)"#,
        "JSON_DUPLICATE_KEY",
    );
    missing_or(
        r#"JSON('[{"a": {"b": 1, "b": 2}}]' WITH UNIQUE)"#,
        "JSON_DUPLICATE_KEY",
    );
}

// CHAR(3) pads '1' to '1  ', and the trailing spaces are JSON whitespace.
#[test]
fn a_padded_char_parses() {
    both("JSON(CAST('1' AS CHAR(3)))", json("1", false));
}

#[test]
fn a_number_too_large_is_missing_in_permissive_mode_and_an_error_in_strict_mode() {
    missing_or("JSON('1e400')", "NUMERIC_VALUE_OUT_OF_RANGE");
}

#[test]
fn a_limit_is_an_error_in_both_modes() {
    // 300 is deeper than the parser's depth limit, 255.
    let query = format!("JSON('{}{}')", "[".repeat(300), "]".repeat(300));
    fails_in_both(&query, "JSON_LIMIT_EXCEEDED");
}

// The RFC doesn't specify a lone surrogate yet, so it is FEATURE_NOT_SUPPORTED. A PartiQL string has no escapes, so
// the JSON text holds the escape `\uD800`.
#[test]
fn a_lone_surrogate_is_not_supported_in_both_modes() {
    fails_in_both(r#"JSON('"\uD800"')"#, "FEATURE_NOT_SUPPORTED");
}

#[test]
fn null_is_null_and_missing_is_missing() {
    both("JSON(NULL)", Value::Null);
    both("JSON(NULL WITH UNIQUE KEYS)", Value::Null);
    both("JSON(MISSING)", Value::Missing);
    both("JSON('null') IS NULL", false.into());
}

// The string row parses. The integer row is MISSING in permissive mode, and FUNCTION_TYPE_MISMATCH in strict mode.
#[test]
fn a_value_whose_type_is_known_only_at_runtime_is_checked_per_row() {
    let query =
        r#"SELECT VALUE JSON(r.v) IS MISSING FROM <<{'v': '{"a": [1, 2]}'}, {'v': 7}>> AS r"#;
    assert_eq!(
        eval(query, false),
        Ok(Value::from(partiql_value::bag![false, true]))
    );
    assert_eq!(
        eval(query, true),
        Err(vec!["FUNCTION_TYPE_MISMATCH".to_string()])
    );
}

// An Ion value is lowered first, as PLK lowers the arguments of a dynamic call.
#[test]
fn an_ion_string_parses_and_another_ion_value_does_not() {
    both(r#"JSON(`"[1, true]"`)"#, json("[1, true]", false));
    missing_or("JSON(`7`)", "FUNCTION_TYPE_MISMATCH");
    both("JSON(`null`)", Value::Null);
}

// An Ion decimal out of range fails to lower, so it is FUNCTION_TYPE_MISMATCH like any other value that isn't a
// string. The message names the Ion value's type, VARIANT, since it never became a DECIMAL.
#[test]
fn an_ion_value_that_fails_to_lower_is_function_type_mismatch() {
    let query = "JSON(`1d100000`)";
    missing_or(query, "FUNCTION_TYPE_MISMATCH");
    let errors = run(query, true).expect_err(query);
    assert_eq!(
        errors.iter().map(ToString::to_string).collect::<Vec<_>>(),
        ["Function reference JSON(VARIANT) cannot resolve to one of: JSON(CHAR), JSON(VARCHAR), JSON(CLOB), JSON(STRING)."]
    );
}

// After a fatal error, the other rows are not parsed, so the query reports one error.
#[test]
fn rows_after_a_fatal_error_are_skipped() {
    let deep = format!("{}{}", "[".repeat(300), "]".repeat(300));
    let query = format!(
        "SELECT VALUE JSON(r.v) FROM <<{{'v': '{deep}'}}, {{'v': '\"\\uD800\"'}}, {{'v': '{deep}'}}>> AS r"
    );
    fails_in_both(&query, "JSON_LIMIT_EXCEEDED");
}

// In strict mode, the first error stops the query, so the other rows are not parsed either.
#[test]
fn rows_after_an_error_in_strict_mode_are_skipped() {
    let query = "SELECT VALUE JSON(r.v) FROM <<{'v': 'abc'}, {'v': '[1,]'}, {'v': '1 2'}>> AS r";
    assert_eq!(
        eval(query, true),
        Err(vec!["INVALID_JSON_TEXT".to_string()])
    );
}

// The legacy engine doesn't run `JSON_VALUE`, `JSON_QUERY` or `JSON_EXISTS` yet: compiling the plan reports it, in
// both modes.
#[test]
fn the_query_operators_are_not_yet_implemented() {
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    for q in [
        "JSON_VALUE('{}', 'lax $.a')",
        "JSON_QUERY('{}', 'lax $.a' WITH WRAPPER)",
        "JSON_EXISTS('{}', 'lax $.a')",
    ] {
        let parsed = partiql_parser::Parser::default().parse(q).expect("parse");
        let logical = LogicalPlanner::new(&catalog)
            .lower(&parsed)
            .unwrap_or_else(|e| panic!("{q}: {e:?}"));
        for mode in [EvaluationMode::Permissive, EvaluationMode::Strict] {
            let err = EvaluatorPlanner::new(mode, &catalog)
                .compile(&logical)
                .err()
                .unwrap_or_else(|| panic!("{q}: compiled"));
            let text = format!("{err:?}");
            assert!(
                text.contains("JSON_VALUE, JSON_QUERY and JSON_EXISTS"),
                "{q}: {text}"
            );
        }
    }
}

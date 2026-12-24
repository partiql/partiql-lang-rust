//! Path steps that find no value (#874). In Permissive mode such a step is `MISSING`. In Strict
//! mode it is an error, as the specification's type checking mode requires for path navigation
//! on wrongly typed data, and as partiql-lang-kotlin does.

use crate::common::{eval_query, TestError};
use partiql_eval::plan::EvaluationMode;
use partiql_value::Value;

mod common;

/// The value of `query` in Permissive mode.
#[track_caller]
fn permissive(query: &str) -> Value {
    match eval_query(query, EvaluationMode::Permissive) {
        Ok(evaluated) => evaluated.result,
        Err(err) => panic!("`{query}` failed in Permissive mode: {err:?}"),
    }
}

/// The value of `query` in Strict mode.
#[track_caller]
fn strict(query: &str) -> Value {
    match eval_query(query, EvaluationMode::Strict) {
        Ok(evaluated) => evaluated.result,
        Err(err) => panic!("`{query}` failed in Strict mode: {err:?}"),
    }
}

/// The value of the PartiQL literal `expected`.
#[track_caller]
fn literal(expected: &str) -> Value {
    permissive(expected)
}

/// Asserts that `query` fails in Strict mode with the error of a path step that finds no value.
#[track_caller]
fn assert_strict_path_error(query: &str, message: &str) {
    match eval_query(query, EvaluationMode::Strict) {
        Ok(evaluated) => panic!(
            "`{query}` succeeded in Strict mode with {}; expected `{message}`",
            evaluated.result
        ),
        Err(TestError::Eval(err)) => {
            let errors: Vec<String> = err.errors.iter().map(ToString::to_string).collect();
            assert!(
                errors.iter().any(|e| e == message),
                "`{query}` failed with {errors:?}; expected `{message}`"
            );
        }
        Err(err) => panic!("`{query}` failed before evaluation: {err:?}; expected `{message}`"),
    }
}

#[test]
fn a_missing_key() {
    for query in ["{'a': 1, 'b': 2}.c", "{'a': 1, 'b': 2}['c']"] {
        assert_eq!(permissive(query), Value::Missing, "{query}");
    }
    assert_strict_path_error(
        "{'a': 1, 'b': 2}.c",
        "Illegal State: path step `.c` found no value in a value of type `STRUCT`",
    );
    assert_strict_path_error(
        "{'a': 1, 'b': 2}['c']",
        "Illegal State: path step `.\"c\"` found no value in a value of type `STRUCT`",
    );
    // A FROM variable's attribute, in a row that lacks it.
    let query = "SELECT t.a, t.b FROM << {'a': 1, 'b': 2}, {'a': 3} >> AS t";
    assert_eq!(
        permissive(query),
        literal("<< {'a': 1, 'b': 2}, {'a': 3} >>")
    );
    assert_strict_path_error(
        query,
        "Illegal State: path step `.b` found no value in a value of type `STRUCT`",
    );
    // A present key reads the same in both modes, and so does a NULL attribute.
    for query in ["{'a': 1}.a", "{'a': NULL}.a", "{'a': {'b': [1, 2]}}.a.b[1]"] {
        assert_eq!(permissive(query), strict(query), "{query}");
    }
}

#[test]
fn an_index_out_of_range() {
    for (query, step) in [
        ("[1, 2, 3][3]", "[3]"),
        ("[][0]", "[0]"),
        ("[1, 2, 3][-1]", "[-1]"),
        ("SELECT VALUE [1, 2][t.i] FROM << {'i': 2} >> AS t", "[2]"),
    ] {
        let expected = if query.starts_with("SELECT") {
            literal("<< MISSING >>")
        } else {
            Value::Missing
        };
        assert_eq!(permissive(query), expected, "{query}");
        assert_strict_path_error(
            query,
            &format!("Illegal State: path step `{step}` found no value in a value of type `LIST`"),
        );
    }
    assert_eq!(strict("[1, 2, 3][2]"), Value::Integer(3));
}

#[test]
fn a_base_that_is_not_a_tuple_or_an_array() {
    for (query, base) in [
        ("SELECT VALUE t.b FROM << 5 >> AS t", "INT"),
        ("'abc'.b", "STRING"),
        ("(MISSING).b", "MISSING"),
        ("[1, 2].b", "LIST"),
        ("{'a': 1}[0]", "STRUCT"),
        ("5[0]", "INT"),
    ] {
        let step = if query.ends_with("[0]") { "[0]" } else { ".b" };
        let expected = if query.starts_with("SELECT") {
            literal("<< MISSING >>")
        } else {
            Value::Missing
        };
        assert_eq!(permissive(query), expected, "{query}");
        assert_strict_path_error(
            query,
            &format!(
                "Illegal State: path step `{step}` found no value in a value of type `{base}`"
            ),
        );
    }
}

#[test]
fn a_step_on_null_is_missing_in_both_modes() {
    // A NULL base, as an outer join pads a variable with, gives MISSING with no error.
    for query in ["(NULL).b", "(NULL)[0]"] {
        assert_eq!(permissive(query), Value::Missing, "{query}");
        assert_eq!(strict(query), Value::Missing, "{query}");
    }
    let query = "SELECT VALUE r.x FROM << {'a': 1} >> AS l LEFT JOIN << {'a': 2, 'x': 9} >> AS r ON l.a = r.a";
    assert_eq!(permissive(query), strict(query));
}

#[test]
fn is_missing_does_not_hide_a_strict_error() {
    // The step is an error before IS MISSING sees its value, as in partiql-lang-kotlin.
    let query = "SELECT t.a FROM << {'a': 1}, {'b': 2} >> AS t WHERE t.b IS MISSING";
    assert_eq!(permissive(query), literal("<< {'a': 1} >>"));
    assert_strict_path_error(
        query,
        "Illegal State: path step `.b` found no value in a value of type `STRUCT`",
    );
    assert_strict_path_error(
        "{'a': 1}.b IS MISSING",
        "Illegal State: path step `.b` found no value in a value of type `STRUCT`",
    );
}

#[test]
fn an_unqualified_name_is_still_looked_up() {
    // Name resolution tries each candidate binding of an unqualified name. A candidate that is
    // not there is skipped, with no error, so Strict mode finds the one that is.
    let query = "SELECT a, x FROM << {'a': 1} >> AS t, << {'x': 2} >> AS u";
    assert_eq!(permissive(query), strict(query));
    assert_eq!(strict(query), literal("<< {'a': 1, 'x': 2} >>"));
    // When no candidate has a value, the name is MISSING in both modes, with no error, where
    // the qualified `t.b` is a Strict error. The lookup cannot tell a name that nothing binds
    // from a variable bound to MISSING, which is not an error.
    let query = "SELECT b FROM << {'a': 1} >> AS t";
    assert_eq!(permissive(query), literal("<< {} >>"));
    assert_eq!(strict(query), literal("<< {} >>"));
    let query = "SELECT VALUE [v] FROM << MISSING >> AS v";
    assert_eq!(permissive(query), strict(query));
}

/// The messages of the errors `query` fails with in Strict mode.
#[track_caller]
fn strict_errors(query: &str) -> Vec<String> {
    match eval_query(query, EvaluationMode::Strict) {
        Ok(evaluated) => panic!(
            "`{query}` succeeded in Strict mode with {}",
            evaluated.result
        ),
        Err(TestError::Eval(err)) => err.errors.iter().map(ToString::to_string).collect(),
        Err(err) => panic!("`{query}` failed before evaluation: {err:?}"),
    }
}

#[test]
fn a_step_that_fails_on_every_row_records_one_error() {
    let rows = (0..100)
        .map(|i| format!("{{'a': {i}}}"))
        .collect::<Vec<_>>()
        .join(", ");
    let query = format!("SELECT t.b FROM << {rows} >> AS t");
    assert_eq!(
        strict_errors(&query),
        ["Illegal State: path step `.b` found no value in a value of type `STRUCT`"]
    );
}

#[test]
fn a_computed_key_or_index_in_the_error() {
    let message = |step: &str, base: &str| {
        format!("Illegal State: path step `{step}` found no value in a value of type `{base}`")
    };
    let key = |k: &str| format!("SELECT VALUE {{'a': 1}}[t.k] FROM << {{'k': '{k}'}} >> AS t");
    let k = |n: usize| "k".repeat(n);
    let cases = [
        // A short key shows whole, as a string literal.
        (key("c"), message("['c']", "STRUCT")),
        (key("it''s"), message("['it''s']", "STRUCT")),
        // The message keeps 32 characters: a 30-character key fits with its quotes, and a
        // longer one is cut.
        (key(&k(30)), message(&format!("['{}']", k(30)), "STRUCT")),
        (key(&k(31)), message(&format!("['{}...]", k(31)), "STRUCT")),
        (
            key(&k(10_000)),
            message(&format!("['{}...]", k(31)), "STRUCT"),
        ),
        // An escape is never split by the cut. Here `''` would take characters 32 and 33.
        (
            key(&format!("{}''", k(30))),
            message(&format!("['{}...]", k(30)), "STRUCT"),
        ),
        // An escape that ends at character 32 fits whole.
        (
            key(&format!("{}''", k(29))),
            message(&format!("['{}''...]", k(29)), "STRUCT"),
        ),
        // A tuple or list index shows only its type.
        (
            format!(
                "SELECT VALUE [1][t.k] FROM << {{'k': {{'s': '{}'}}}} >> AS t",
                k(10_000)
            ),
            message("[<STRUCT>]", "LIST"),
        ),
        (
            "SELECT VALUE [1][t.k] FROM << {'k': [1, 2]} >> AS t".to_string(),
            message("[<LIST>]", "LIST"),
        ),
    ];
    for (query, expected) in &cases {
        assert_eq!(strict_errors(query), [expected.clone()], "{query}");
    }
}

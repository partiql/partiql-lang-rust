use crate::common::{eval_query_with_catalog, TestError};
use assert_matches::assert_matches;
use partiql_catalog::catalog::PartiqlCatalog;
use partiql_catalog::extension::Extension;
use partiql_eval::eval::Evaluated;
use partiql_eval::plan::EvaluationMode;
use partiql_extension_value_functions::PartiqlValueFnExtension;

mod common;

#[track_caller]
#[inline]
pub fn eval(statement: &str, mode: EvaluationMode) -> Result<Evaluated, TestError<'_>> {
    let mut catalog = PartiqlCatalog::default();
    let ext = PartiqlValueFnExtension::default();
    ext.load(&mut catalog)?;
    let catalog = catalog.to_shared_catalog();

    eval_query_with_catalog(statement, &catalog, mode)
}

#[test]
fn select_star_unpivot() {
    let query = "SELECT * FROM UNPIVOT {'amzn': 840.05, 'tdc': 31.06} AS price AT sym";

    let res = eval(query, EvaluationMode::Permissive);
    assert_matches!(res, Ok(_));
    let res = res.unwrap().result;
    insta::assert_debug_snapshot!(res);
}

// As in SQL, `''` inside a string literal is one `'`:
// https://github.com/partiql/partiql-lang-rust/issues/679 and
// https://github.com/partiql/partiql-lang-rust/issues/731
#[test]
fn string_literal_doubled_quote() {
    use partiql_value::{bag, tuple, Value};
    for (query, expected) in [
        ("SELECT VALUE 'it''s' FROM <<1>>", bag![Value::from("it's")]),
        (
            "SELECT VALUE 'a''b''c' FROM <<1>>",
            bag![Value::from("a'b'c")],
        ),
        (
            "SELECT VALUE {'it''s': 1} FROM <<1>>",
            bag![tuple![("it's", 1)]],
        ),
    ] {
        // the parser gives the value, so both modes agree
        for mode in [EvaluationMode::Strict, EvaluationMode::Permissive] {
            let label = format!("{query} ({mode:?})");
            let res = eval(query, mode).expect(&label).result;
            assert_eq!(res, Value::from(expected.clone()), "{label}");
        }
    }
}

// A path step and a LIKE escape written with `''` name the key or character with one `'`.
// (No evaluator lowers EXCLUDE yet; an EXCLUDE step is covered by the typed planner's
// `exclude_removes_fields_from_the_bindings` in partiql-irgen/tests/typing.rs and by the
// parser's `string_doubled_quote`.)
#[test]
fn string_step_and_escape_doubled_quote() {
    use partiql_value::{bag, Value};
    for (query, expected) in [
        (
            "SELECT VALUE x.'it''s' FROM <<{'it''s': 1}>> AS x",
            Value::from(bag![1]),
        ),
        (
            "SELECT VALUE x.\"it's\" FROM <<{'it''s': 1}>> AS x",
            Value::from(bag![1]),
        ),
        (
            "SELECT VALUE 'a%' LIKE 'a''%' ESCAPE '''' FROM <<1>>",
            Value::from(bag![true]),
        ),
        (
            "SELECT VALUE 'ab' LIKE 'a''%' ESCAPE '''' FROM <<1>>",
            Value::from(bag![false]),
        ),
    ] {
        for mode in [EvaluationMode::Strict, EvaluationMode::Permissive] {
            let label = format!("{query} ({mode:?})");
            let res = eval(query, mode).expect(&label).result;
            assert_eq!(res, expected, "{label}");
        }
    }
}

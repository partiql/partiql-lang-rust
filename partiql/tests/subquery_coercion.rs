use crate::common::{eval_query, TestError};
use crate::vm_runner::{error_of_run, run_vm};
use assert_matches::assert_matches;
use partiql_eval::plan::EvaluationMode;
use partiql_value::{bag, tuple, Value};

mod common;
mod vm_runner;

#[track_caller]
fn eval(q: &str) -> Value {
    eval_query(q, EvaluationMode::Permissive)
        .expect("eval")
        .result
}

/// Coercion of a SELECT subquery into a scalar (PartiQL spec §9.1): an SQL-style `SELECT`
/// (projection list / `*`) appearing in a scalar-expecting position coerces to the single
/// contained value. A singleton result with one attribute yields that attribute's value.
#[test]
fn sql_select_subquery_coerces_to_scalar() {
    assert_matches!(
        eval("1 + (SELECT v.n FROM [{'n': 41}] AS v)"),
        Value::Integer(42)
    );
}

/// Checks that `query` gives the value of `expected` on both engines and in both modes.
#[track_caller]
fn check(query: &str, expected: &str) {
    let expected = eval(expected);
    for (strict, mode) in [
        (false, EvaluationMode::Permissive),
        (true, EvaluationMode::Strict),
    ] {
        let value = eval_query(query, mode).expect("evaluates").result;
        assert_eq!(value, expected, "partiql-eval, strict: {strict}, `{query}`");
        let value = run_vm(&Value::Missing, strict, usize::MAX, query)
            .result
            .expect("runs");
        assert_eq!(value, expected, "partiql-vm, strict: {strict}, `{query}`");
    }
}

/// A subquery without rows coerces to `NULL`, wherever a subquery is coerced.
#[test]
fn empty_coerces_to_null() {
    let none = "(SELECT v.n FROM [{'n': 41}] AS v WHERE v.n > 100)";
    let row = "FROM [{'x': 1}] AS t";
    for (query, expected) in [
        (format!("SELECT {none} AS s {row}"), "<<{'s': NULL}>>"),
        (
            format!("SELECT (SELECT * FROM <<>>) AS s {row}"),
            "<<{'s': NULL}>>",
        ),
        (
            format!("SELECT (SELECT * FROM <<>> ORDER BY true) AS s {row}"),
            "<<{'s': NULL}>>",
        ),
        (format!("SELECT 1 = {none} AS e {row}"), "<<{'e': NULL}>>"),
        (format!("1 + {none}"), "NULL"),
        (format!("{none} < 1"), "NULL"),
        (format!("CAST({none} AS INT)"), "NULL"),
        (format!("{none} IN [1, 2]"), "NULL"),
        (format!("{none} IN []"), "FALSE"),
        (format!("SELECT t.x {row} WHERE t.x = {none}"), "<<>>"),
        (
            format!("SELECT t.x {row} WHERE (t.x = {none}) IS NOT MISSING"),
            "<<{'x': 1}>>",
        ),
        // the row's own values reach the subquery
        (
            "SELECT t.x, (SELECT v.n FROM [{'n': 1}] AS v WHERE v.n = t.x) AS s
             FROM [{'x': 1}, {'x': 2}] AS t"
                .to_string(),
            "<<{'x': 1, 's': 1}, {'x': 2, 's': NULL}>>",
        ),
    ] {
        check(&query, expected);
    }
}

/// `one` is a query of one row with one column, `none` has no rows, `two` has two rows, and `wide` has two
/// columns.
const ONE: &str = "(SELECT v.n FROM <<{'n': 7}>> AS v)";
const NONE: &str = "(SELECT v.n FROM <<>> AS v)";
const TWO: &str = "(SELECT v.n FROM <<{'n': 1}, {'n': 2}>> AS v)";
const WIDE: &str = "(SELECT v.n, v.m FROM <<{'n': 7, 'm': 8}>> AS v)";

/// The result of `query` on partiql-eval: `{:?}` of the value, or `error` if it fails as it runs.
#[track_caller]
fn printed(query: &str, mode: EvaluationMode) -> String {
    match eval_query(query, mode) {
        Ok(evaluated) => format!("{:?}", evaluated.result),
        Err(TestError::Eval(_)) => "error".to_string(),
        Err(err) => panic!("{query}: {err}"),
    }
}

/// The result of `query` on both engines, which must be the same: `{:?}` of the value, as `==` does not tell
/// NULL from MISSING, or `error`.
#[track_caller]
fn run(query: &str, strict: bool) -> String {
    let mode = match strict {
        true => EvaluationMode::Strict,
        false => EvaluationMode::Permissive,
    };
    let eval = printed(query, mode);
    let vm = run_vm(&Value::Missing, strict, usize::MAX, query);
    let vm = vm
        .result
        .map_or_else(|_| error_of_run(strict, query), |v| format!("{v:?}"));
    assert_eq!(
        eval, vm,
        "the engines disagree, strict: {strict}, `{query}`"
    );
    eval
}

/// Everywhere but in FROM, on the right of `IN` and in `EXISTS`, a subquery is its single value. Each case has
/// what partiql-lang-kotlin 1.9.0 gives for `ONE`, `NONE` and `TWO`. `TWO` is an error in strict mode.
///
/// `WIDE` is as `TWO` is. partiql-lang-kotlin refuses it in both modes, from its columns; the specification has a
/// row of several attributes coerce to MISSING (section 9.1).
#[test]
fn a_subquery_is_a_scalar() {
    for (context, one, none, two) in [
        ("ABS({})", "7", "NULL", "MISSING"),
        ("COALESCE({}, 5)", "7", "5", "5"),
        ("NULLIF({}, 7)", "NULL", "NULL", "MISSING"),
        ("[{}]", "[7]", "[NULL]", "[MISSING]"),
        ("<<{}>>", "<<7>>", "<<NULL>>", "<<MISSING>>"),
        ("{'x': {}}", "{ 'x': 7 }", "{ 'x': NULL }", "{}"),
        ("CASE WHEN true THEN {} ELSE 0 END", "7", "NULL", "MISSING"),
        ("CASE {} WHEN 7 THEN 1 ELSE 0 END", "1", "0", "0"),
        ("{} IS NULL", "false", "true", "true"),
        ("{} IS MISSING", "false", "false", "true"),
        ("{} IS NOT NULL", "true", "false", "false"),
        ("-{}", "-7", "NULL", "MISSING"),
        ("CAST({} AS STRING)", "'7'", "NULL", "MISSING"),
        (
            "SELECT VALUE {} FROM <<1>> AS t",
            "<<7>>",
            "<<NULL>>",
            "<<MISSING>>",
        ),
        (
            "SELECT VALUE q FROM (SELECT SUM({}) AS s FROM <<1, 2>> AS t) AS q",
            "<<{ 's': 14 }>>",
            "<<{ 's': NULL }>>",
            "<<{ 's': NULL }>>",
        ),
        (
            "SELECT VALUE k FROM <<1>> AS t GROUP BY {} AS k",
            "<<7>>",
            "<<NULL>>",
            "<<NULL>>",
        ),
    ] {
        let query = |subquery| context.replace("{}", subquery);
        for (subquery, permissive, strict) in [
            (ONE, one, one),
            (NONE, none, none),
            (TWO, two, "error"),
            (WIDE, two, "error"),
        ] {
            let query = query(subquery);
            assert_eq!(run(&query, false), permissive, "permissive, `{query}`");
            assert_eq!(run(&query, true), strict, "strict, `{query}`");
        }
    }
}

/// The value is the operand of a path step and of a function that takes a collection. The results are those of
/// partiql-lang-kotlin 1.9.0.
#[test]
fn a_scalar_subquery_may_be_a_collection_or_a_struct() {
    let list = "(SELECT v.n FROM <<{'n': [7, 8]}>> AS v)";
    let tuple = "(SELECT v.n FROM <<{'n': {'b': 7}}>> AS v)";
    for (query, permissive, strict) in [
        (format!("CARDINALITY({list})"), "2", "2"),
        (format!("COLL_SUM({list})"), "15", "15"),
        (format!("{list}[0]"), "7", "7"),
        (format!("{tuple}.b"), "7", "7"),
        (format!("{tuple}.b + 0"), "7", "7"),
        (format!("{tuple}.n"), "MISSING", "error"),
        // A column that is MISSING leaves a row without a value
        (
            "[(SELECT MISSING AS k FROM <<1>> AS v)]".to_string(),
            "[MISSING]",
            "error",
        ),
        (
            "CARDINALITY(SELECT VALUE v FROM <<7>> AS v)".to_string(),
            "1",
            "1",
        ),
    ] {
        assert_eq!(run(&query, false), permissive, "permissive, `{query}`");
        assert_eq!(run(&query, true), strict, "strict, `{query}`");
    }
}

#[test]
fn a_subquery_stays_a_collection_where_one_is_expected() {
    for (query, expected) in [
        (format!("EXISTS({NONE})"), "false"),
        (format!("EXISTS({TWO})"), "true"),
        (format!("EXISTS({WIDE})"), "true"),
        (format!("7 IN {ONE}"), "true"),
        (format!("7 IN {NONE}"), "false"),
        (format!("7 IN {TWO}"), "false"),
        (format!("SELECT VALUE x.n FROM {ONE} AS x"), "<<7>>"),
        (ONE.to_string(), "<<{ 'n': 7 }>>"),
        ("[(SELECT VALUE v FROM <<>> AS v)]".to_string(), "[<<>>]"),
        // As in partiql-lang-kotlin, only a `SELECT` is coerced
        (
            "[(SELECT 1 AS a FROM <<1>> AS t OUTER UNION ALL SELECT 2 AS a FROM <<1>> AS t)]"
                .to_string(),
            "[<<{ 'a': 1 }, { 'a': 2 }>>]",
        ),
    ] {
        assert_eq!(run(&query, false), expected, "permissive, `{query}`");
        assert_eq!(run(&query, true), expected, "strict, `{query}`");
    }
}

/// `ON`, and the value and the name of `PIVOT`. The results are those of partiql-lang-kotlin 1.9.0.
#[test]
fn a_subquery_is_a_scalar_in_on_and_pivot() {
    let join = |kind: &str, matches: bool| {
        format!(
            "SELECT VALUE [x, y] FROM <<1>> AS x {kind} JOIN <<2>> AS y
             ON (SELECT v.a FROM <<{{'a': {matches}}}>> AS v)"
        )
    };
    for (query, expected) in [
        (join("", true), "<<[1, 2]>>"),
        (join("LEFT", false), "<<[1, NULL]>>"),
    ] {
        for strict in [false, true] {
            assert_eq!(run(&query, strict), expected, "strict: {strict}, `{query}`");
        }
    }
    // TODO: partiql-vm has no PIVOT.
    let name = "(SELECT v.a FROM <<{'a': 'k'}>> AS v)";
    for (query, expected) in [
        (format!("PIVOT {ONE} AT 'k' FROM <<1>> AS u"), "{ 'k': 7 }"),
        (format!("PIVOT 1 AT {name} FROM <<1>> AS u"), "{ 'k': 1 }"),
    ] {
        for mode in [EvaluationMode::Permissive, EvaluationMode::Strict] {
            assert_eq!(printed(&query, mode), expected, "`{query}`");
        }
    }
}

/// `SELECT VALUE` explicitly constructs a collection and is NOT coerced, even in a
/// scalar-adjacent position — it remains a bag (here counted by CARDINALITY).
#[test]
fn select_value_is_not_coerced() {
    assert_matches!(
        eval("CARDINALITY(SELECT VALUE v.n FROM [{'n': 1}, {'n': 2}] AS v)"),
        Value::Integer(2)
    );
}

/// `coll_to_scalar` is an internal definitional builtin (injected by the coercion above),
/// not a user-callable function — calling it by name must not resolve.
#[test]
fn coll_to_scalar_is_not_user_callable() {
    let r = eval_query("coll_to_scalar(<<{'n': 1}>>)", EvaluationMode::Permissive);
    assert_matches!(r, Err(_));
}

/// A subquery in a projection-list item IS a single-value context; it coerces to the scalar.
#[test]
fn projection_item_subquery_coerces_to_scalar() {
    assert_eq!(
        eval("SELECT (SELECT v.n FROM [{'n': 7}] AS v) AS s FROM [0] AS t"),
        Value::from(bag![tuple![("s", 7i64)]])
    );
}

/// A subquery as a comparison operand (here in `WHERE`) IS a single-value context; it coerces.
#[test]
fn comparison_operand_subquery_coerces_to_scalar() {
    assert_eq!(
        eval("SELECT VALUE t.x FROM [{'x': 7}] AS t WHERE t.x = (SELECT v.n FROM [{'n': 7}] AS v)"),
        Value::from(bag![7i64])
    );
}

/// `EXISTS` and `CARDINALITY` of what is no collection. The results are those of partiql-lang-kotlin 1.9.0.
// TODO: partiql-vm gives MISSING for the first in strict mode too, and FALSE for `EXISTS` of a scalar.
#[test]
fn some_functions_take_a_collection() {
    let cardinality = format!("CARDINALITY({ONE})");
    for (query, permissive, strict) in [
        (cardinality.as_str(), "MISSING", "error"),
        ("EXISTS(1)", "MISSING", "error"),
        ("EXISTS('a')", "MISSING", "error"),
        ("NOT EXISTS(1)", "NULL", "error"),
        ("EXISTS(NULL)", "NULL", "NULL"),
        ("EXISTS([])", "false", "false"),
        ("EXISTS([NULL])", "true", "true"),
        ("EXISTS({'a': 1})", "true", "true"),
    ] {
        for (mode, expected) in [
            (EvaluationMode::Permissive, permissive),
            (EvaluationMode::Strict, strict),
        ] {
            assert_eq!(printed(query, mode), expected, "`{query}`");
        }
    }
}
